use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use rena_world_spi::{
    branch_meta_graph_iri, branch_schema_graph_iri, events_graph_iri, format_cas_conflict,
    is_legacy_v1_head_digest, state_graph_iri, ActionParamSpec, ActionSchema, ClockSpec,
    CommittedEvent, CrossingDirection, DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate,
    GraphEffect, MechanismBundle, NumericDomainSpec, SpiError, StepReceiptMeta, ThresholdRule,
    UnitConversion, WorldDelta, WorldStore, MECHANISM_ANCHOR_FORMAT_V1, PROV_ACTIVITY, PROV_ENTITY,
    PROV_USED, PROV_WAS_DERIVED_FROM, PROV_WAS_GENERATED_BY, PROV_WAS_REVISION_OF,
    WORLD_ACTIVITY_KIND, WORLD_CAUSE_REF, WORLD_HEAD_DIGEST, WORLD_MECHANISMS_JSON, WORLD_OP_ID,
    WORLD_SCHEMA_DIGEST,
};
use rena_world_store_rdf::RdfWorldStore;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

const SAMPLE_TTL: &[u8] = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix gd: <urn:rena:benchmark:guandu:> .

gd:Depot1 a gd:GrainDepot ;
    gd:grain "3000.0"^^xsd:double ;
    gd:alarm "0.0"^^xsd:double .

gd:Route1 a gd:SupplyRoute ;
    gd:status gd:Open .
"#;

fn build_bundle(benchmark_id: &str, neg_zero: bool) -> MechanismBundle {
    let mut property_units = BTreeMap::new();
    // Insert out of alphabetical order to verify BTreeMap canonical ordering.
    property_units.insert("gd:grain".to_string(), "grain".to_string());
    property_units.insert("gd:alarm".to_string(), "flag".to_string());

    let scalar_val = if neg_zero { -0.0_f64 } else { 0.0_f64 };

    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: benchmark_id.into(),
        dimensions: DimensionsSpec {
            base: vec!["grain".into(), "day".into(), "flag".into()],
            conversions: vec![UnitConversion {
                from: "kg".into(),
                to: "grain".into(),
                factor: 2.0,
            }],
            property_units,
        },
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![FlowTemplate {
            id: format!("inflow_{benchmark_id}"),
            description: "supply inflow".into(),
            match_spec: FlowMatch {
                entity_type: "gd:SupplyRoute".into(),
                var: Some("r".into()),
                required_status: Some("gd:Open".into()),
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "100.0".into(),
            rate_unit: "grain/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "gd:Depot1".into(),
                stock: "gd:grain".into(),
            }),
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "alarm_low".into(),
            match_type: "gd:GrainDepot".into(),
            condition: "self.grain <= 100.0".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "gd:LowGrain".into(),
            graph_effects: vec![GraphEffect::SetScalar {
                target: "gd:Depot1".into(),
                stock: "gd:alarm".into(),
                value: scalar_val,
            }],
        }],
        action_schemas: vec![ActionSchema {
            id: "DispatchGrain".into(),
            parameters: vec![ActionParamSpec::new("amount", "double")
                .with_unit("grain")
                .with_domain(NumericDomainSpec {
                    values: vec![scalar_val, 50.0, 100.0],
                    min: None,
                    max: None,
                    step: None,
                })],
            preconditions: vec![],
            effects: vec![],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    }
}

fn canonical_sha256(bundle: &MechanismBundle) -> [u8; 32] {
    let bytes = bundle
        .canonical_anchor_json_bytes()
        .expect("canonical json");
    Sha256::digest(&bytes).into()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn count_file_named(root: &Path, file_name: &str) -> usize {
    let mut hits = 0;
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                hits += count_file_named(&p, file_name);
            } else if p.file_name().and_then(|s| s.to_str()) == Some(file_name) {
                hits += 1;
            }
        }
    }
    hits
}

fn status_triple(obj_iri: &str) -> (Term, NamedNode, Term) {
    (
        Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Route1")),
        NamedNode::new("urn:rena:benchmark:guandu:status"),
        Term::NamedNode(NamedNode::new(obj_iri)),
    )
}

#[test]
fn r3_anchor_v1_roundtrip_cold_restart_and_tamper_fail_closed() {
    // 1. Canonicalization normalizes -0.0 -> 0.0, wraps "rena-mechanism-bundle/1", and rejects NaN/Inf.
    let b_neg = build_bundle("v1", true);
    let b_pos = build_bundle("v1", false);
    let canon_neg = b_neg.canonical_anchor_json_bytes().unwrap();
    let canon_pos = b_pos.canonical_anchor_json_bytes().unwrap();
    assert_eq!(canon_neg, canon_pos);
    let canon_str = std::str::from_utf8(&canon_neg).unwrap();
    assert!(!canon_str.contains("-0.0"));
    let parsed: serde_json::Value = serde_json::from_slice(&canon_neg).unwrap();
    assert_eq!(parsed["format"], MECHANISM_ANCHOR_FORMAT_V1);

    let mut bad_clock = b_pos.clone();
    bad_clock.clock.integration_dt = f64::NAN;
    assert!(matches!(
        bad_clock.validate_finite(),
        Err(SpiError::NonFiniteNumber(_))
    ));

    let mut bad_conv = b_pos.clone();
    bad_conv.dimensions.conversions[0].factor = f64::INFINITY;
    assert!(matches!(
        bad_conv.validate_finite(),
        Err(SpiError::NonFiniteNumber(_))
    ));

    let mut bad_eff = b_pos.clone();
    bad_eff.threshold_rules[0].graph_effects[0] = GraphEffect::SetScalar {
        target: "gd:Depot1".into(),
        stock: "gd:alarm".into(),
        value: f64::NAN,
    };
    assert!(matches!(
        bad_eff.validate_finite(),
        Err(SpiError::NonFiniteNumber(_))
    ));

    let mut bad_domain = b_pos.clone();
    bad_domain.action_schemas[0].parameters[0]
        .domain
        .as_mut()
        .unwrap()
        .values[0] = f64::INFINITY;
    assert!(matches!(
        bad_domain.validate_finite(),
        Err(SpiError::NonFiniteNumber(_))
    ));

    // 2. Single-quad anchor + world:schemaDigest in :meta, branch isolation, zero space.json, cold restart.
    let tmp = tempfile::tempdir().unwrap();
    let db_dir = tmp.path().join("world_db");
    let b2 = build_bundle("v2", false);
    let expected_b1_hex = sha256_hex(&canonical_sha256(&b_pos));
    let expected_b2_hex = sha256_hex(&canonical_sha256(&b2));
    assert_ne!(expected_b1_hex, expected_b2_hex);

    let main_head;
    let whatif_head;
    {
        let disk = Arc::new(DiskDataset::open(&db_dir, 11).unwrap());
        let store = RdfWorldStore::new(disk.clone());
        main_head = store
            .init_branch_from_turtle("w", "main", SAMPLE_TTL, Some(b_pos.clone()))
            .unwrap();
        assert!(store
            .commit_cas(
                &main_head,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "main".into(),
                    updated_mechanisms: Some(bad_eff),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-nan".into(),
                    actor: None,
                    cause: "reject-nan".into(),
                },
            )
            .is_err());

        let fork_head = store
            .fork_branch(&"w".into(), &"main".into(), &"whatif".into())
            .unwrap();
        let rec = store
            .commit_cas(
                &fork_head,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "whatif".into(),
                    updated_mechanisms: Some(b2.clone()),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-mech-v2".into(),
                    actor: None,
                    cause: "upgrade-whatif".into(),
                },
            )
            .unwrap();
        whatif_head = rec.new_head;

        let g = disk.default_graph().unwrap();
        let schema_gn = NamedNode::new(branch_schema_graph_iri("w", "whatif"));
        let schema_quads: Vec<Quad> = g.quads_in_graph(&schema_gn, None, None, None).collect();
        let anchor_quads: Vec<&Quad> = schema_quads
            .iter()
            .filter(|q| q.p.0 == WORLD_MECHANISMS_JSON)
            .collect();
        assert_eq!(anchor_quads.len(), 1);
        assert!(schema_quads
            .iter()
            .any(|q| q.p.0 == rena_world_spi::MECH_SCHEMA_VERSION));
        match &anchor_quads[0].o {
            Term::Literal(l) => {
                let anchor_val: serde_json::Value = serde_json::from_str(&l.lexical).unwrap();
                assert_eq!(anchor_val["format"], MECHANISM_ANCHOR_FORMAT_V1);
                assert_eq!(anchor_val["bundle"]["benchmark_id"], "v2");
            }
            other => panic!("expected literal anchor, got {other:?}"),
        }

        let main_meta = store.branch_metadata("w", "main").unwrap();
        let whatif_meta = store.branch_metadata("w", "whatif").unwrap();
        assert_eq!(
            main_meta.schema_digest.as_deref(),
            Some(expected_b1_hex.as_str())
        );
        assert_eq!(
            whatif_meta.schema_digest.as_deref(),
            Some(expected_b2_hex.as_str())
        );
        assert_eq!(count_file_named(tmp.path(), "space.json"), 0);
        disk.checkpoint().unwrap();
    }

    let reopened = Arc::new(DiskDataset::open(&db_dir, 11).unwrap());
    let reopened_store = RdfWorldStore::new(reopened);
    let snap_main = reopened_store
        .snapshot(&"w".into(), &"main".into())
        .unwrap();
    let snap_whatif = reopened_store
        .snapshot(&"w".into(), &"whatif".into())
        .unwrap();
    assert_eq!(snap_main.head_digest(), &main_head);
    assert_eq!(snap_whatif.head_digest(), &whatif_head);
    assert_eq!(
        snap_main.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v1")
    );
    assert_eq!(
        snap_whatif.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v2")
    );

    // 3. Legacy 0.10.1 raw JSON decodes cleanly; tamper / unknown format / malformed schemaDigest fail closed.
    let mem_leg = Arc::new(MemoryDataset::new(1));
    let leg_store = RdfWorldStore::new(mem_leg.clone());
    leg_store
        .init_branch_from_turtle("leg", "main", SAMPLE_TTL, None)
        .unwrap();
    let raw_json = serde_json::to_string(&b_pos).unwrap();
    {
        let mut tx = mem_leg.begin_write().unwrap();
        let gn = NamedNode::new(branch_schema_graph_iri("leg", "main"));
        tx.create_graph(&gn).unwrap();
        tx.insert(&Quad {
            g: Some(gn),
            s: Term::NamedNode(NamedNode::new("urn:rena:world:leg:branch:main:mechanisms")),
            p: NamedNode::new(WORLD_MECHANISMS_JSON),
            o: Term::Literal(Literal {
                lexical: raw_json,
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#string")),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let leg_snap = leg_store.snapshot(&"leg".into(), &"main".into()).unwrap();
    assert_eq!(
        leg_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v1")
    );

    let mem_tamper = Arc::new(MemoryDataset::new(1));
    let tamp_store = RdfWorldStore::new(mem_tamper.clone());
    tamp_store
        .init_branch_from_turtle("tamp", "main", SAMPLE_TTL, Some(b_pos.clone()))
        .unwrap();
    {
        let g = mem_tamper.default_graph().unwrap();
        let gn = NamedNode::new(branch_schema_graph_iri("tamp", "main"));
        let existing: Vec<Quad> = g.quads_in_graph(&gn, None, None, None).collect();
        drop(g);
        let mut tx = mem_tamper.begin_write().unwrap();
        for q in existing {
            let _ = tx.remove(&q);
        }
        tx.insert(&Quad {
            g: Some(gn),
            s: Term::NamedNode(NamedNode::new("urn:rena:world:tamp:branch:main:mechanisms")),
            p: NamedNode::new(WORLD_MECHANISMS_JSON),
            o: Term::Literal(Literal {
                lexical: String::from_utf8(b2.canonical_anchor_json_bytes().unwrap()).unwrap(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#string")),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    // Verify on cold cache miss / reopen so SchemaLruCache does not shadow tampered storage bytes.
    let cold_tamp_store = RdfWorldStore::new(mem_tamper.clone());
    assert!(matches!(
        cold_tamp_store.snapshot(&"tamp".into(), &"main".into()),
        Err(SpiError::Storage(_))
    ));

    let unknown_fmt = serde_json::json!({
        "format": "unknown/99",
        "bundle": b_pos
    })
    .to_string();
    assert!(MechanismBundle::from_anchor_or_raw_json(&unknown_fmt).is_err());

    let mem_bad_meta = Arc::new(MemoryDataset::new(1));
    let bad_meta_store = RdfWorldStore::new(mem_bad_meta.clone());
    bad_meta_store
        .init_branch_from_turtle("badmeta", "main", SAMPLE_TTL, Some(b_pos))
        .unwrap();
    {
        let g = mem_bad_meta.default_graph().unwrap();
        let meta_gn = NamedNode::new(branch_meta_graph_iri("badmeta", "main"));
        let existing: Vec<Quad> = g.quads_in_graph(&meta_gn, None, None, None).collect();
        drop(g);
        let mut tx = mem_bad_meta.begin_write().unwrap();
        let mut meta_subj = None;
        for q in existing {
            if q.p.0 == WORLD_SCHEMA_DIGEST {
                meta_subj = Some(q.s.clone());
                let _ = tx.remove(&q);
            }
        }
        tx.insert(&Quad {
            g: Some(meta_gn),
            s: meta_subj.expect("existing world:schemaDigest subject"),
            p: NamedNode::new(WORLD_SCHEMA_DIGEST),
            o: Term::Literal(Literal {
                lexical: "not-a-hex-digest".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#string")),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    assert!(matches!(
        bad_meta_store.snapshot(&"badmeta".into(), &"main".into()),
        Err(SpiError::Storage(_))
    ));
}

#[test]
fn v2_head_digest_determinism_o1_arc_reuse_and_lru_eviction() {
    let b1 = build_bundle("v1", false);
    let b2 = build_bundle("v2", false);
    let b3 = build_bundle("v3", false);
    let d1 = canonical_sha256(&b1);
    let d2 = canonical_sha256(&b2);
    let d3 = canonical_sha256(&b3);

    let store = RdfWorldStore::with_schema_cache_capacity(Arc::new(MemoryDataset::new(1)), 2);
    let tmp = tempfile::tempdir().unwrap();
    let disk_store = RdfWorldStore::new(Arc::new(
        DiskDataset::open(&tmp.path().join("db"), 3).unwrap(),
    ));

    let h1 = store
        .init_branch_from_turtle("w", "main", SAMPLE_TTL, Some(b1.clone()))
        .unwrap();
    let h1_disk = disk_store
        .init_branch_from_turtle("w", "main", SAMPLE_TTL, Some(b1.clone()))
        .unwrap();
    assert!(h1.starts_with("v2:"));
    assert_eq!(h1.len(), 67);
    assert_eq!(h1, h1_disk);

    // Legacy v1 -> v2 CAS conflict formatting helper check
    let legacy_v1 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert!(is_legacy_v1_head_digest(legacy_v1));
    let conflict_msg = format_cas_conflict(legacy_v1, &h1);
    assert!(conflict_msg.contains("Stale legacy v1 head_digest"));
    assert!(conflict_msg.contains("v2:"));

    // O(1) Arc reuse across repeated snapshot() and fork_scratch()
    let snap_a = store.snapshot(&"w".into(), &"main".into()).unwrap();
    let snap_b = store.snapshot(&"w".into(), &"main".into()).unwrap();
    let scratch = store.fork_scratch(snap_a.as_ref()).unwrap();
    assert!(Arc::ptr_eq(
        &snap_a.mechanisms_arc().unwrap(),
        &snap_b.mechanisms_arc().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &snap_a.mechanisms_arc().unwrap(),
        &scratch.view().mechanisms_arc().unwrap()
    ));
    assert_eq!(scratch.view().schema_digest(), Some(d1));

    // Fork pin_b1 to stay on d1 while main rotates through d2 -> d3 -> LRU evicts d1.
    store
        .fork_branch(&"w".into(), &"main".into(), &"pin_b1".into())
        .unwrap();
    let r2 = store
        .commit_cas(
            &h1,
            &WorldDelta {
                world_id: "w".into(),
                branch_id: "main".into(),
                updated_mechanisms: Some(b2),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-b2".into(),
                actor: None,
                cause: "upgrade-b2".into(),
            },
        )
        .unwrap();
    assert_ne!(r2.new_head, h1);
    assert!(r2.new_head.starts_with("v2:"));

    let r3 = store
        .commit_cas(
            &r2.new_head,
            &WorldDelta {
                world_id: "w".into(),
                branch_id: "main".into(),
                updated_mechanisms: Some(b3),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-b3".into(),
                actor: None,
                cause: "upgrade-b3".into(),
            },
        )
        .unwrap();
    assert_ne!(r3.new_head, r2.new_head);
    assert_eq!(store.schema_cache_len().unwrap(), 2);
    assert!(!store.schema_cache_contains(&d1).unwrap());
    assert!(store.schema_cache_contains(&d2).unwrap());
    assert!(store.schema_cache_contains(&d3).unwrap());

    // Reading pin_b1 cleanly decodes d1 from :schema and repopulates cache while staying bounded <= 2.
    let snap_pin = store.snapshot(&"w".into(), &"pin_b1".into()).unwrap();
    assert_eq!(snap_pin.schema_digest(), Some(d1));
    assert_eq!(
        snap_pin.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v1")
    );
    assert_eq!(store.schema_cache_len().unwrap(), 2);
    assert!(store.schema_cache_contains(&d1).unwrap());
}

#[test]
fn tear_free_single_mvcc_snapshot_and_concurrent_interleaving() {
    let tmp = tempfile::tempdir().unwrap();
    let disk = Arc::new(DiskDataset::open(&tmp.path().join("mvcc_db"), 9).unwrap());
    let store = Arc::new(RdfWorldStore::with_schema_cache_capacity(disk.clone(), 2));

    let b1 = build_bundle("v1", false);
    let b2 = build_bundle("v2", false);
    let b3 = build_bundle("v3", false);
    let b4 = build_bundle("v4", false);
    let d1 = canonical_sha256(&b1);
    let d4 = canonical_sha256(&b4);

    let h1 = store
        .init_branch_from_turtle("w", "main", SAMPLE_TTL, Some(b1))
        .unwrap();
    // Hold an MVCC read graph at v1 while writers advance to v4 and evict d1 from LRU cache.
    let g1 = disk.default_graph().unwrap();

    let mut cur_head = h1.clone();
    for (idx, b) in [b2, b3, b4].into_iter().enumerate() {
        let rec = store
            .commit_cas(
                &cur_head,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "main".into(),
                    updated_mechanisms: Some(b),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: format!("op-mvcc-{idx}"),
                    actor: None,
                    cause: "advance-schema".into(),
                },
            )
            .unwrap();
        cur_head = rec.new_head;
    }
    assert!(!store.schema_cache_contains(&d1).unwrap());

    let snap_from_g1 = store.load_snapshot_on_graph(&g1, "w", "main").unwrap();
    assert_eq!(snap_from_g1.head_digest, h1);
    assert_eq!(snap_from_g1.schema_digest, Some(d1));
    assert_eq!(
        snap_from_g1
            .mechanisms
            .as_ref()
            .map(|m| m.benchmark_id.as_str()),
        Some("v1")
    );
    drop(g1);

    let live_snap = store.snapshot(&"w".into(), &"main".into()).unwrap();
    assert_eq!(live_snap.head_digest(), &cur_head);
    assert_eq!(live_snap.schema_digest(), Some(d4));
    assert_eq!(
        live_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v4")
    );

    // Concurrent readers + competing CAS writers: zero deadlocks, tear-free consistency.
    let mut bundle_by_digest = BTreeMap::new();
    for tag in ["c0", "c1", "c2", "c3"] {
        let b = build_bundle(tag, false);
        bundle_by_digest.insert(canonical_sha256(&b), tag.to_string());
    }
    bundle_by_digest.insert(d4, "v4".to_string());
    let expected_tags = Arc::new(bundle_by_digest);

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for _r in 0..4 {
        let st = Arc::clone(&store);
        let tags = Arc::clone(&expected_tags);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..24 {
                let s = st.snapshot(&"w".into(), &"main".into()).unwrap();
                assert!(s.head_digest().starts_with("v2:"));
                let sd = s.schema_digest().unwrap();
                let tag = s.mechanisms().unwrap().benchmark_id.as_str();
                assert_eq!(tags.get(&sd).map(String::as_str), Some(tag));
                let scr = st.fork_scratch(s.as_ref()).unwrap();
                assert_eq!(scr.view().schema_digest(), Some(sd));
            }
        }));
    }
    for w in 0..2 {
        let st = Arc::clone(&store);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for iter in 0..10 {
                let s = st.snapshot(&"w".into(), &"main".into()).unwrap();
                let next_tag = format!("c{}", (w * 2 + iter) % 4);
                let delta = WorldDelta {
                    world_id: "w".into(),
                    branch_id: "main".into(),
                    new_time: Some(s.current_time() + 1.0),
                    updated_mechanisms: Some(build_bundle(&next_tag, false)),
                    ..WorldDelta::default()
                };
                match st.commit_cas(
                    s.head_digest(),
                    &delta,
                    &StepReceiptMeta {
                        operation_id: format!("conc-w{w}-i{iter}"),
                        actor: None,
                        cause: "concurrent-test".into(),
                    },
                ) {
                    Ok(rec) => assert!(rec.new_head.starts_with("v2:")),
                    Err(SpiError::CasConflict { .. }) => {}
                    Err(other) => panic!("unexpected concurrent writer error: {other:?}"),
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(store.schema_cache_len().unwrap() <= 2);
}

#[test]
fn provo_full_lineage_init_step_fork_mutate_cold_reopen_sparql() {
    let tmp = tempfile::tempdir().unwrap();
    let db_dir = tmp.path().join("provo_db");
    let b1 = build_bundle("v1", false);
    let expected_schema_hex = sha256_hex(&canonical_sha256(&b1));

    let main_step2_snap_iri;
    let whatif_mut_head;
    {
        let disk = Arc::new(DiskDataset::open(&db_dir, 13).unwrap());
        let store = RdfWorldStore::new(disk.clone());
        let h0 = store
            .init_branch_from_turtle("w", "main", SAMPLE_TTL, Some(b1))
            .unwrap();

        let step1 = store
            .commit_cas(
                &h0,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "main".into(),
                    new_time: Some(1.0),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-step-1".into(),
                    actor: Some("gd:Xu".into()),
                    cause: "continuous_advance".into(),
                },
            )
            .unwrap();
        let (s_del, p_del, o_del) = status_triple("urn:rena:benchmark:guandu:Open");
        let (s_ins, p_ins, o_ins) = status_triple("urn:rena:benchmark:guandu:Guarded");
        let _step2 = store
            .commit_cas(
                &step1.new_head,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "main".into(),
                    new_time: Some(2.0),
                    quad_deletes: vec![Quad::triple(s_del, p_del, o_del)],
                    quad_inserts: vec![Quad::triple(s_ins, p_ins, o_ins)],
                    events: vec![CommittedEvent {
                        event_id: "ev-raid".into(),
                        kind: "gd:Raid".into(),
                        time: 2.0,
                        target_entity: "gd:Route1".into(),
                        cause_ref: Some("action:Raid".into()),
                        summary: "guarded".into(),
                        head_digest: String::new(),
                        ..CommittedEvent::default()
                    }],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-step-2".into(),
                    actor: Some("gd:Xu".into()),
                    cause: "action:Raid".into(),
                },
            )
            .unwrap();

        main_step2_snap_iri = store
            .branch_metadata("w", "main")
            .unwrap()
            .head_snapshot_iri
            .expect("head_snapshot_iri on main after step2");

        let h_fork = store
            .fork_branch(&"w".into(), &"main".into(), &"whatif".into())
            .unwrap();
        let (ms_del, mp_del, mo_del) = status_triple("urn:rena:benchmark:guandu:Guarded");
        let (ms_ins, mp_ins, mo_ins) = status_triple("urn:rena:benchmark:guandu:Blocked");
        let mut_rec = store
            .commit_cas(
                &h_fork,
                &WorldDelta {
                    world_id: "w".into(),
                    branch_id: "whatif".into(),
                    quad_deletes: vec![Quad::triple(ms_del, mp_del, mo_del)],
                    quad_inserts: vec![Quad::triple(ms_ins, mp_ins, mo_ins)],
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-mut-1".into(),
                    actor: None,
                    cause: "patch:override".into(),
                },
            )
            .unwrap();
        whatif_mut_head = mut_rec.new_head;

        // Zero physical quads in child :state graph (CoW 0-copy) & zero PROV-O pollution in snap.events()
        let g = disk.default_graph().unwrap();
        let child_state_cnt = g
            .quads_in_graph(
                &NamedNode::new(state_graph_iri("w", "whatif")),
                None,
                None,
                None,
            )
            .count();
        assert_eq!(child_state_cnt, 0);

        let snap_main = store.snapshot(&"w".into(), &"main".into()).unwrap();
        let snap_whatif = store.snapshot(&"w".into(), &"whatif".into()).unwrap();
        assert_eq!(snap_main.events().len(), 1);
        assert_eq!(snap_main.events()[0].event_id, "ev-raid");
        assert_eq!(snap_whatif.events().len(), 1);
        assert_eq!(snap_whatif.head_digest(), &whatif_mut_head);

        let st_rows = store
            .query_select_in_branch(
                "w",
                "whatif",
                "PREFIX gd: <urn:rena:benchmark:guandu:>
                 SELECT ?st WHERE { GRAPH <urn:rena:world:w:branch:whatif:state> { gd:Route1 gd:status ?st } }",
            )
            .unwrap();
        assert_eq!(st_rows.len(), 1);
        assert_eq!(
            st_rows[0].get("st"),
            Some(&Term::NamedNode(NamedNode::new(
                "urn:rena:benchmark:guandu:Blocked"
            )))
        );
        disk.checkpoint().unwrap();
    }

    // Cold reopen and verify complete PROV-O lineage via standard SPARQL across main:events & whatif:events
    let reopened = Arc::new(DiskDataset::open(&db_dir, 13).unwrap());
    let store = RdfWorldStore::new(reopened);

    let q_main_acts = format!(
        "SELECT ?snap ?kind ?op ?cause ?sd WHERE {{
           GRAPH <{}> {{
             ?snap a <{PROV_ENTITY}> ;
                   <{PROV_WAS_GENERATED_BY}> ?act ;
                   <{WORLD_SCHEMA_DIGEST}> ?sd .
             ?act a <{PROV_ACTIVITY}> ;
                  <{WORLD_ACTIVITY_KIND}> ?kind .
             OPTIONAL {{ ?act <{WORLD_OP_ID}> ?op }}
             OPTIONAL {{ ?act <{WORLD_CAUSE_REF}> ?cause }}
           }}
         }}",
        events_graph_iri("w", "main")
    );
    let main_rows = store.query_select(&q_main_acts).unwrap();
    assert_eq!(main_rows.len(), 3);
    let kinds: Vec<String> = main_rows
        .iter()
        .filter_map(|r| match r.get("kind") {
            Some(Term::Literal(l)) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds.iter().filter(|k| *k == "init").count(), 1);
    assert_eq!(kinds.iter().filter(|k| *k == "step").count(), 2);
    assert!(main_rows.iter().all(|r| match r.get("sd") {
        Some(Term::Literal(l)) => l.lexical == expected_schema_hex,
        _ => false,
    }));

    let q_main_revs = format!(
        "SELECT ?snap ?prev ?act WHERE {{
           GRAPH <{}> {{
             ?snap <{PROV_WAS_REVISION_OF}> ?prev ;
                   <{PROV_WAS_DERIVED_FROM}> ?prev ;
                   <{PROV_WAS_GENERATED_BY}> ?act .
             ?act <{WORLD_USED_PRED}> ?prev .
           }}
         }}",
        events_graph_iri("w", "main"),
        WORLD_USED_PRED = PROV_USED
    );
    assert_eq!(store.query_select(&q_main_revs).unwrap().len(), 2);

    let q_whatif_fork = format!(
        "SELECT ?fork_snap ?parent WHERE {{
           GRAPH <{}> {{
             ?fork_snap <{PROV_WAS_DERIVED_FROM}> ?parent ;
                        <{PROV_WAS_GENERATED_BY}> ?act .
             ?act <{WORLD_ACTIVITY_KIND}> \"fork\" ;
                  <{PROV_USED}> ?parent .
           }}
         }}",
        events_graph_iri("w", "whatif")
    );
    let fork_rows = store.query_select(&q_whatif_fork).unwrap();
    assert_eq!(fork_rows.len(), 1);
    assert_eq!(
        fork_rows[0].get("parent"),
        Some(&Term::NamedNode(NamedNode::new(&main_step2_snap_iri)))
    );

    let q_whatif_mut = format!(
        "SELECT ?snap ?prev WHERE {{
           GRAPH <{}> {{
             ?snap <{PROV_WAS_REVISION_OF}> ?prev ;
                   <{PROV_WAS_DERIVED_FROM}> ?prev ;
                   <{WORLD_HEAD_DIGEST}> \"{whatif_mut_head}\" ;
                   <{PROV_WAS_GENERATED_BY}> ?act .
             ?act <{WORLD_ACTIVITY_KIND}> \"mutate\" ;
                  <{WORLD_OP_ID}> \"op-mut-1\" ;
                  <{WORLD_CAUSE_REF}> \"patch:override\" .
           }}
         }}",
        events_graph_iri("w", "whatif")
    );
    assert_eq!(store.query_select(&q_whatif_mut).unwrap().len(), 1);
}
