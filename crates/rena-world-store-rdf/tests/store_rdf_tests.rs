use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{DiskDataset, MemoryDataset};
use rena_world_spi::{
    cognition_graph_iri, events_graph_iri, state_graph_iri, ClockSpec, CommittedEvent,
    DimensionsSpec, MechanismBundle, SpiError, StepReceiptMeta, WorldDelta, WorldStore,
};
use rena_world_store_rdf::RdfWorldStore;
use std::sync::Arc;

const SAMPLE_TTL: &[u8] = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix gd: <urn:rena:benchmark:guandu:> .
@prefix cog: <urn:rena:cognition:> .

gd:Route1 a gd:SupplyRoute ;
    gd:status gd:Open ;
    gd:capacity "3000.0"^^xsd:double .

gd:Claim1 a cog:Claim ;
    cog:about gd:Depot1 ;
    cog:worldTruth "T" .

gd:EpXu a cog:Assertion ;
    cog:holder gd:Xu ;
    cog:kind "Knowledge" ;
    cog:claim gd:Claim1 ;
    cog:truth "T" .
"#;

#[test]
fn memory_and_disk_rdf_stores_persist_fork_and_serve_native_sparql() {
    let mem_store = RdfWorldStore::new(Arc::new(MemoryDataset::new(1)));
    let h0 = mem_store
        .init_branch_from_turtle("guandu", "main", SAMPLE_TTL, None)
        .unwrap();

    // Fork parallel branch and commit route status update + committed event.
    let alt_head = mem_store
        .fork_branch(&"guandu".into(), &"main".into(), &"alt".into())
        .unwrap();
    let delta = WorldDelta {
        world_id: "guandu".into(),
        branch_id: "alt".into(),
        new_time: Some(2.0),
        quad_deletes: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Route1")),
            NamedNode::new("urn:rena:benchmark:guandu:status"),
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Open")),
        )],
        quad_inserts: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Route1")),
            NamedNode::new("urn:rena:benchmark:guandu:status"),
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Blocked")),
        )],
        cognition_adds: vec![],
        threshold_updates: Default::default(),
        events: vec![CommittedEvent {
            event_id: "ev-1".into(),
            kind: "gd:FaminePanic".into(),
            time: 9.0,
            target_entity: "gd:Route1".into(),
            cause_ref: Some("test".into()),
            summary: "route cut".into(),
            head_digest: String::new(),
            ..CommittedEvent::default()
        }],
        ..WorldDelta::default()
    };
    let receipt = mem_store
        .commit_cas(
            &alt_head,
            &delta,
            &StepReceiptMeta {
                operation_id: "op-1".into(),
                actor: None,
                cause: "test".into(),
            },
        )
        .unwrap();
    assert_ne!(receipt.new_head, alt_head);

    // Native SPARQL must see Blocked in alt state and Open in main state.
    let q_alt = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         SELECT ?st WHERE {{ GRAPH <{}> {{ gd:Route1 gd:status ?st }} }}",
        state_graph_iri("guandu", "alt")
    );
    let rows_alt = mem_store.query_select(&q_alt).unwrap();
    assert_eq!(rows_alt.len(), 1);
    assert_eq!(
        rows_alt[0].get("st"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Blocked"
        )))
    );

    let q_main = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         SELECT ?st WHERE {{ GRAPH <{}> {{ gd:Route1 gd:status ?st }} }}",
        state_graph_iri("guandu", "main")
    );
    let rows_main = mem_store.query_select(&q_main).unwrap();
    assert_eq!(
        rows_main[0].get("st"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Open"
        )))
    );

    // Verify stale CAS rejection and disk persistence across DiskDataset reopen.
    assert!(matches!(
        mem_store.commit_cas(
            &alt_head,
            &delta,
            &StepReceiptMeta {
                operation_id: "stale".into(),
                actor: None,
                cause: "stale".into(),
            }
        ),
        Err(SpiError::CasConflict { .. })
    ));
    assert_eq!(
        mem_store
            .snapshot(&"guandu".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &h0
    );

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("world_db");
    let expected_head;
    {
        let disk = Arc::new(DiskDataset::open(&db_path, 7).unwrap());
        let disk_store = RdfWorldStore::new(disk.clone());
        let h_disk = disk_store
            .init_branch_from_turtle("guandu", "main", SAMPLE_TTL, None)
            .unwrap();
        let rec = disk_store
            .commit_cas(
                &h_disk,
                &WorldDelta {
                    world_id: "guandu".into(),
                    branch_id: "main".into(),
                    ..delta.clone()
                },
                &StepReceiptMeta {
                    operation_id: "disk-op".into(),
                    actor: None,
                    cause: "disk".into(),
                },
            )
            .unwrap();
        expected_head = rec.new_head;
        disk.checkpoint().unwrap();
    }

    // Reopen fresh DiskDataset and verify state, events, cognition, and head digest match bit-for-bit.
    let reopened = Arc::new(DiskDataset::open(&db_path, 7).unwrap());
    let reopened_store = RdfWorldStore::new(reopened);
    let snap = reopened_store
        .snapshot(&"guandu".into(), &"main".into())
        .unwrap();
    assert_eq!(snap.head_digest(), &expected_head);
    assert_eq!(snap.current_time(), 2.0);
    assert_eq!(snap.events().len(), 1);
    assert_eq!(snap.cognition_for(&"gd:Xu".into()).len(), 1);

    let q_events = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         PREFIX w: <urn:rena:world-vocab:>
         SELECT ?kind ?t ?hd WHERE {{
           GRAPH <{}> {{
             ?ev w:eventKind ?kind ;
                 w:eventTime ?t ;
                 w:headDigest ?hd .
           }}
         }}",
        events_graph_iri("guandu", "main")
    );
    let ev_rows = reopened_store.query_select(&q_events).unwrap();
    assert_eq!(ev_rows.len(), 1);

    let q_cog = format!(
        "PREFIX cog: <urn:rena:cognition:>
         SELECT ?t WHERE {{ GRAPH <{}> {{ ?a cog:truth ?t }} }}",
        cognition_graph_iri("guandu", "main", "urn:rena:benchmark:guandu:Xu")
    );
    assert_eq!(reopened_store.query_select(&q_cog).unwrap().len(), 1);
}

fn minimal_mechanism_bundle(benchmark_id: &str) -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: benchmark_id.into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..MechanismBundle::default()
    }
}

#[test]
fn red_repro_r3_branch_mechanism_mutation_must_not_pollute_main_branch() {
    let store = RdfWorldStore::new(Arc::new(MemoryDataset::new(1)));
    let v1 = minimal_mechanism_bundle("bundle-v1");
    store
        .init_branch_from_turtle("w_r3", "main", SAMPLE_TTL, Some(v1))
        .unwrap();

    let whatif_head = store
        .fork_branch(&"w_r3".into(), &"main".into(), &"whatif".into())
        .unwrap();
    let v2 = minimal_mechanism_bundle("bundle-v2-mutated-on-whatif");
    let delta = WorldDelta {
        world_id: "w_r3".into(),
        branch_id: "whatif".into(),
        updated_mechanisms: Some(v2),
        ..WorldDelta::default()
    };
    store
        .commit_cas(
            &whatif_head,
            &delta,
            &StepReceiptMeta {
                operation_id: "op-r3-whatif".into(),
                actor: None,
                cause: "tier2-whatif".into(),
            },
        )
        .unwrap();

    let main_snap = store.snapshot(&"w_r3".into(), &"main".into()).unwrap();
    let main_id = main_snap
        .mechanisms()
        .map(|m| m.benchmark_id.as_str())
        .unwrap_or("<missing>");
    assert_eq!(
        main_id, "bundle-v1",
        "RED(#90): whatif branch mechanism mutation polluted main branch"
    );
    let whatif_snap = store.snapshot(&"w_r3".into(), &"whatif".into()).unwrap();
    assert_eq!(
        whatif_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("bundle-v2-mutated-on-whatif")
    );
}

#[test]
fn red_repro_head_digest_must_change_when_only_mechanisms_change() {
    let store = RdfWorldStore::new(Arc::new(MemoryDataset::new(1)));
    let v1 = minimal_mechanism_bundle("bundle-v1");
    let h0 = store
        .init_branch_from_turtle("w_head", "main", SAMPLE_TTL, Some(v1))
        .unwrap();

    let v2 = minimal_mechanism_bundle("bundle-v2-schema-changed");
    let delta = WorldDelta {
        world_id: "w_head".into(),
        branch_id: "main".into(),
        updated_mechanisms: Some(v2),
        ..WorldDelta::default()
    };
    let receipt = store
        .commit_cas(
            &h0,
            &delta,
            &StepReceiptMeta {
                operation_id: "op-head-mech".into(),
                actor: None,
                cause: "tier2-schema-change".into(),
            },
        )
        .unwrap();

    assert_ne!(
        receipt.new_head, h0,
        "RED(#90): head_digest remained identical after updated_mechanisms changed schema"
    );
}

#[test]
fn branch_mechanisms_persist_and_isolate_across_disk_dataset_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rdf_mech_disk");
    let main_head_expected;
    let whatif_head_expected;
    {
        let ds = Arc::new(DiskDataset::open(&db_path, 1).unwrap());
        let store = RdfWorldStore::new(ds);
        let v1 = minimal_mechanism_bundle("disk-main-v1");
        main_head_expected = store
            .init_branch_from_turtle("w_disk", "main", SAMPLE_TTL, Some(v1))
            .unwrap();
        let h_fork = store
            .fork_branch(&"w_disk".into(), &"main".into(), &"whatif".into())
            .unwrap();
        let v2 = minimal_mechanism_bundle("disk-whatif-v2");
        let receipt = store
            .commit_cas(
                &h_fork,
                &WorldDelta {
                    world_id: "w_disk".into(),
                    branch_id: "whatif".into(),
                    updated_mechanisms: Some(v2),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-disk-whatif".into(),
                    actor: None,
                    cause: "tier2-disk".into(),
                },
            )
            .unwrap();
        whatif_head_expected = receipt.new_head;
    }

    let reopened = Arc::new(DiskDataset::open(&db_path, 1).unwrap());
    let reopened_store = RdfWorldStore::new(reopened);
    let main_snap = reopened_store
        .snapshot(&"w_disk".into(), &"main".into())
        .unwrap();
    let whatif_snap = reopened_store
        .snapshot(&"w_disk".into(), &"whatif".into())
        .unwrap();

    assert_eq!(main_snap.head_digest(), &main_head_expected);
    assert_eq!(whatif_snap.head_digest(), &whatif_head_expected);
    assert_ne!(main_snap.head_digest(), whatif_snap.head_digest());
    assert_eq!(
        main_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("disk-main-v1")
    );
    assert_eq!(
        whatif_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("disk-whatif-v2")
    );
}

#[test]
fn cow_zero_copy_fork_default_graph_overlay_provo_and_safe_gc() {
    use rena_storage::{Dataset, Graph, WriteTx};
    use rena_world_spi::{branch_adds_graph_iri, branch_meta_graph_iri, PROV_WAS_DERIVED_FROM};

    let ds = Arc::new(MemoryDataset::new(1));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:StaticNode")),
            NamedNode::new("urn:rena:benchmark:guandu:role"),
            Term::Literal(rena_world_store_rdf::plain_literal("DefaultGraphBase")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let store = RdfWorldStore::new(ds.clone());
    let main_head = store
        .init_branch_with_meta(
            "ds_world",
            "main",
            SAMPLE_TTL,
            None,
            "urn:rena:benchmark:guandu:",
            "gd",
            true,
        )
        .unwrap();

    // Default graph triple is inherited even though main's state was seeded from SAMPLE_TTL.
    let main_snap = store.snapshot(&"ds_world".into(), &"main".into()).unwrap();
    assert!(!main_snap
        .object_values("gd:StaticNode", "gd:role")
        .is_empty());
    assert!(
        main_snap.events().is_empty(),
        "PROV-O must not pollute CommittedEvent"
    );

    // Zero-copy fork: main -> b1 -> b2
    let b1_head = store
        .fork_branch(&"ds_world".into(), &"main".into(), &"b1".into())
        .unwrap();
    let g = ds.default_graph().unwrap();
    let b1_state_gn = NamedNode::new(state_graph_iri("ds_world", "b1"));
    assert_eq!(
        g.quads_in_graph(&b1_state_gn, None, None, None).count(),
        0,
        "fork_branch must NOT physically copy parent state triples to child :state"
    );
    drop(g);

    // Mutate BOTH frozen parent `main` and child `b1` independently via CoW (:adds / :deletes).
    store
        .commit_cas(
            &main_head,
            &WorldDelta {
                world_id: "ds_world".into(),
                branch_id: "main".into(),
                quad_inserts: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:MainOnly")),
                    NamedNode::new("urn:rena:benchmark:guandu:tag"),
                    Term::Literal(rena_world_store_rdf::plain_literal("parent_edit")),
                )],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-main".into(),
                actor: None,
                cause: "parent-mutate".into(),
            },
        )
        .unwrap();

    store
        .commit_cas(
            &b1_head,
            &WorldDelta {
                world_id: "ds_world".into(),
                branch_id: "b1".into(),
                quad_deletes: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Route1")),
                    NamedNode::new("urn:rena:benchmark:guandu:status"),
                    Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Open")),
                )],
                quad_inserts: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Route1")),
                    NamedNode::new("urn:rena:benchmark:guandu:status"),
                    Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Collapsed")),
                )],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-b1".into(),
                actor: None,
                cause: "child-mutate".into(),
            },
        )
        .unwrap();

    // Chained fork b1 -> b2 inherits b1's CoW adds/deletes cleanly.
    store
        .fork_branch(&"ds_world".into(), &"b1".into(), &"b2".into())
        .unwrap();

    // Bare default-graph SPARQL inside b2 sees Collapsed (not parent's MainOnly), and parent sees Open + MainOnly.
    let b2_rows = store
        .query_select_in_branch(
            "ds_world",
            "b2",
            "PREFIX gd: <urn:rena:benchmark:guandu:> SELECT ?st WHERE { gd:Route1 gd:status ?st }",
        )
        .unwrap();
    assert_eq!(
        b2_rows[0].get("st"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Collapsed"
        )))
    );
    let main_rows = store
        .query_select_in_branch(
            "ds_world",
            "main",
            "PREFIX gd: <urn:rena:benchmark:guandu:> SELECT ?t WHERE { gd:MainOnly gd:tag ?t }",
        )
        .unwrap();
    assert_eq!(main_rows.len(), 1);
    assert!(store
        .snapshot(&"ds_world".into(), &"b2".into())
        .unwrap()
        .object_values("gd:MainOnly", "gd:tag")
        .is_empty());

    // PROV-O lineage queryable in events graph (fork snapshot + child-mutate commit_cas snapshot).
    let prov_q = format!(
        "PREFIX prov: <http://www.w3.org/ns/prov#>
         SELECT ?snap ?parent WHERE {{ GRAPH <{}> {{ ?snap <{PROV_WAS_DERIVED_FROM}> ?parent }} }}",
        events_graph_iri("ds_world", "b1")
    );
    assert_eq!(store.query_select(&prov_q).unwrap().len(), 2);

    // Delete parent `main`: shared frozen main:state must survive while b1/b2 still reference it!
    store.delete_branch("ds_world", "main").unwrap();
    let b2_after = store.snapshot(&"ds_world".into(), &"b2".into()).unwrap();
    assert!(!b2_after
        .object_values("gd:StaticNode", "gd:role")
        .is_empty());
    let g2 = ds.default_graph().unwrap();
    assert!(g2.graph_nonempty(&NamedNode::new(state_graph_iri("ds_world", "main"))) == Some(true));
    assert!(
        g2.graph_nonempty(&NamedNode::new(branch_meta_graph_iri("ds_world", "main"))) != Some(true)
    );
    assert!(
        g2.graph_nonempty(&NamedNode::new(branch_adds_graph_iri("ds_world", "b1"))) == Some(true)
    );
    drop(g2);

    // Delete remaining children -> frozen shared main:state is now garbage-collected too.
    store.delete_branch("ds_world", "b1").unwrap();
    store.delete_branch("ds_world", "b2").unwrap();
    let g3 = ds.default_graph().unwrap();
    assert!(g3.graph_nonempty(&NamedNode::new(state_graph_iri("ds_world", "main"))) != Some(true));
}

#[test]
fn nested_rdf12_triple_term_roundtrips_across_disk_reopen_without_debug_flattening() {
    use rena_rdf::term::{BaseDir, Literal};
    use rena_rdf::triple_term::TripleTerm;
    use rena_world_spi::{FactTripleTerm, FactValue};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rdf12_triple_term_db");
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/alice")),
        NamedNode::new("https://example.org/knows"),
        Term::Literal(Literal {
            lexical: "hello".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: Some(BaseDir::Ltr),
        }),
    );
    let outer = TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/bob")),
        NamedNode::new("https://example.org/believes"),
        Term::Triple(Arc::new(inner)),
    );
    let reifies_pred = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let reifier = Term::NamedNode(NamedNode::new("https://example.org/r1"));

    {
        let disk = Arc::new(DiskDataset::open(&db_path, 9).unwrap());
        let store = RdfWorldStore::new(disk.clone());
        let h0 = store
            .init_branch_from_turtle("w12", "main", SAMPLE_TTL, None)
            .unwrap();
        let delta = WorldDelta {
            world_id: "w12".into(),
            branch_id: "main".into(),
            quad_inserts: vec![Quad::triple(
                reifier.clone(),
                reifies_pred.clone(),
                Term::Triple(Arc::new(outer.clone())),
            )],
            ..WorldDelta::default()
        };
        store
            .commit_cas(
                &h0,
                &delta,
                &StepReceiptMeta {
                    operation_id: "op-rdf12".into(),
                    actor: None,
                    cause: "t007-nested-triple-term".into(),
                },
            )
            .unwrap();
        disk.checkpoint().unwrap();
    }

    let reopened = Arc::new(DiskDataset::open(&db_path, 9).unwrap());
    let store = RdfWorldStore::new(reopened);
    let snap = store.snapshot(&"w12".into(), &"main".into()).unwrap();
    let quads = snap.state_quads();
    let found = quads
        .iter()
        .find(|q| q.s == reifier && q.p == reifies_pred)
        .expect("reifier quad must survive DiskDataset cold reopen");
    assert_eq!(found.o, Term::Triple(Arc::new(outer.clone())));

    let fv = FactValue::from_term(&found.o);
    match &fv {
        FactValue::Triple { triple_term } => {
            let FactTripleTerm { s, p, o } = triple_term.as_ref();
            assert_eq!(
                s.as_ref(),
                &FactValue::Iri("https://example.org/bob".into())
            );
            assert_eq!(p, "https://example.org/believes");
            assert!(
                matches!(o.as_ref(), FactValue::Triple { .. }),
                "nested TripleTerm must not flatten into Literal/Debug string: {o:?}"
            );
        }
        other => panic!("expected FactValue::Triple, got {other:?}"),
    }
    assert_eq!(fv.to_term(), Term::Triple(Arc::new(outer)));
}
