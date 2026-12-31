use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use rena_world_spi::{
    branch_schema_graph_iri, AuxFormula, BoundaryKind, BoundedStockSpec, ClockSpec,
    CrossingDirection, DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate, LookupTable,
    MechanismBundle, SpiError, StepReceiptMeta, ThresholdRule, WorldDelta, WorldStore,
    MECH_FLOW_TEMPLATE, MECH_NS, MECH_RATE_EXPRESSION, MECH_SCHEMA_VERSION, WORLD_MECHANISMS_JSON,
};
use rena_world_store_rdf::{plain_literal, RdfWorldStore};
use std::collections::BTreeMap;
use std::sync::Arc;
use tempfile::tempdir;

const SEED_TTL: &[u8] = br#"
@prefix ex: <urn:rena:sv2:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Tank1 a ex:Tank ; ex:mass "10.0"^^xsd:double .
"#;

fn valid_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "schema-v2-shacl-test".into(),
        dimensions: DimensionsSpec {
            base: vec!["unit_x".into(), "day".into()],
            conversions: Vec::new(),
            property_units: BTreeMap::from([("mass".into(), "unit_x".into())]),
        },
        clock: ClockSpec::default(),
        lookup_tables: vec![LookupTable {
            id: "decay_curve".into(),
            points: vec![(0.0, 0.1), (10.0, 1.0)],
            input_unit: None,
            output_unit: None,
        }],
        flow_templates: vec![FlowTemplate {
            id: "Drain".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Tank".into(),
                var: Some("t".into()),
                ..FlowMatch::default()
            },
            rate_expression: "lookup(decay_curve, t.mass) * 1.0[unit_x/day]".into(),
            rate_unit: "unit_x/day".into(),
            outflow: Some(FlowEndpoint {
                target: "t".into(),
                stock: "mass".into(),
            }),
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "Low".into(),
            match_type: "ex:Tank".into(),
            condition: "t.mass <= 1.0[unit_x]".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "ex:LowMass".into(),
            graph_effects: Vec::new(),
        }],
        stock_boundaries: vec![BoundedStockSpec {
            entity_type: "ex:Tank".into(),
            stock: "mass".into(),
            min: Some(0.0),
            max: Some(100.0),
            kind: BoundaryKind::DepletionOrSaturation,
        }],
        ..MechanismBundle::default()
    }
}

#[test]
fn builtin_mech_shacl_rejects_illegal_bundles_fail_closed_zero_dirty_writes() {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds.clone());
    let world = "w-shacl-mech";
    let branch = "main";
    let base_head = store
        .init_branch_from_turtle(world, branch, SEED_TTL, Some(valid_bundle()))
        .unwrap();
    let schema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let base_schema_count = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&schema_gn, None, None, None)
        .count();

    let mut no_endpoint = valid_bundle();
    no_endpoint.flow_templates[0].outflow = None;
    no_endpoint.flow_templates[0].inflow = None;

    let mut empty_stock = valid_bundle();
    empty_stock.flow_templates[0].outflow = Some(FlowEndpoint {
        target: "t".into(),
        stock: "   ".into(),
    });

    let mut empty_rate = valid_bundle();
    empty_rate.flow_templates[0].rate_expression = "".into();

    let mut non_finite_bound = valid_bundle();
    non_finite_bound.stock_boundaries[0].max = Some(f64::NAN);

    let mut inverted_bound = valid_bundle();
    inverted_bound.stock_boundaries[0].min = Some(50.0);
    inverted_bound.stock_boundaries[0].max = Some(10.0);

    let mut non_finite_threshold = valid_bundle();
    non_finite_threshold.threshold_rules[0].condition = "t.mass <= NaN".into();

    let mut dangling_lookup = valid_bundle();
    dangling_lookup.aux_formulas.push(AuxFormula {
        id: "broken_aux".into(),
        match_type: Some("ex:Tank".into()),
        var: Some("t".into()),
        bindings: BTreeMap::new(),
        expression: "lookup(missing_tbl, t.mass)".into(),
        unit: Some("1".into()),
        equation_spec: None,
    });

    for (label, bad_bundle) in [
        ("no_endpoint", no_endpoint),
        ("empty_stock", empty_stock),
        ("empty_rate", empty_rate),
        ("non_finite_bound", non_finite_bound),
        ("inverted_bound", inverted_bound),
        ("non_finite_threshold", non_finite_threshold),
        ("dangling_lookup", dangling_lookup),
    ] {
        // 1. Rejected on branch init
        let init_err = store
            .init_branch_from_turtle(
                format!("{world}-bad-{label}"),
                branch,
                SEED_TTL,
                Some(bad_bundle.clone()),
            )
            .unwrap_err();
        let is_expected = match label {
            "non_finite_bound" => {
                matches!(
                    init_err,
                    SpiError::NonFiniteNumber(_) | SpiError::AdmissionDenied(_)
                )
            }
            "inverted_bound" => {
                matches!(
                    init_err,
                    SpiError::InvalidDimension(_) | SpiError::AdmissionDenied(_)
                )
            }
            _ => matches!(init_err, SpiError::AdmissionDenied(_)),
        };
        assert!(
            is_expected,
            "{label} init expected strict SHACL/validation rejection, got {init_err:?}"
        );

        // 2. Rejected on commit_cas before begin_write with ZERO dirty writes
        let delta = WorldDelta {
            world_id: world.into(),
            branch_id: branch.into(),
            updated_mechanisms: Some(bad_bundle),
            ..WorldDelta::default()
        };
        let meta = StepReceiptMeta {
            operation_id: format!("op-{label}"),
            actor: None,
            cause: "test".into(),
        };
        let err = store.commit_cas(&base_head, &delta, &meta).unwrap_err();
        let is_expected_commit = match label {
            "non_finite_bound" => {
                matches!(
                    err,
                    SpiError::NonFiniteNumber(_) | SpiError::AdmissionDenied(_)
                )
            }
            "inverted_bound" => {
                matches!(
                    err,
                    SpiError::InvalidDimension(_) | SpiError::AdmissionDenied(_)
                )
            }
            _ => matches!(err, SpiError::AdmissionDenied(_)),
        };
        assert!(
            is_expected_commit,
            "{label} commit expected strict SHACL/validation rejection, got {err:?}"
        );
        assert_eq!(
            store
                .snapshot(&world.into(), &branch.into())
                .unwrap()
                .head_digest(),
            &base_head,
            "{label} dirty head write detected"
        );
        let cur_schema_count = ds
            .default_graph()
            .unwrap()
            .quads_in_graph(&schema_gn, None, None, None)
            .count();
        assert_eq!(
            cur_schema_count, base_schema_count,
            "{label} dirty schema quads"
        );
    }
}

#[test]
fn custom_schema_shacl_shape_on_mech_classes_rejects_violating_writes() {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds);
    let world = "w-custom-mech-shacl";
    let custom_shapes = format!(
        r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix mech: <{MECH_NS}> .

mech:CustomFlowUnitShape a sh:NodeShape ;
    sh:targetClass mech:FlowTemplate ;
    sh:property [
        sh:path mech:rateUnit ;
        sh:pattern "^[a-z_]+/[a-z_]+$" ;
    ] .
"#
    );
    store
        .set_schema_turtle(world, custom_shapes.as_bytes())
        .unwrap();

    let mut bad = valid_bundle();
    bad.flow_templates[0].rate_unit = "INVALID-UNIT".into();
    let err = store
        .init_branch_from_turtle(world, "main", SEED_TTL, Some(bad))
        .unwrap_err();
    assert!(matches!(err, SpiError::AdmissionDenied(_)), "got {err:?}");

    store
        .init_branch_from_turtle(world, "main", SEED_TTL, Some(valid_bundle()))
        .unwrap();
}

#[test]
fn legacy_v1_single_anchor_readable_and_migrates_to_v2_with_zero_head_drift() {
    let ds = Arc::new(MemoryDataset::new(1));
    let store = RdfWorldStore::new(ds.clone());
    let world = "w-v1-mig";
    let branch = "main";
    let head0 = store
        .init_branch_from_turtle(world, branch, SEED_TTL, Some(valid_bundle()))
        .unwrap();

    // Downgrade branch schema graph in-place to simulate legacy v1 single-anchor store
    // (removing all mech:* projection quads while preserving the single JSON anchor + custom note).
    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let existing: Vec<Quad> = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&bschema_gn, None, None, None)
        .collect();
    let custom_q = Quad {
        g: Some(bschema_gn.clone()),
        s: Term::NamedNode(NamedNode::new("urn:rena:sv2:CustomNote")),
        p: NamedNode::new("urn:rena:sv2:note"),
        o: Term::Literal(plain_literal("keep-me")),
    };
    let mut tx = ds.begin_write().unwrap();
    for q in existing {
        if q.p.0 != WORLD_MECHANISMS_JSON {
            let _ = tx.remove(&q);
        }
    }
    tx.insert(&custom_q).unwrap();
    tx.commit().unwrap();

    // Readable cleanly in v1 state, and lacks mech:* projection before migration.
    let v1_snap = store.snapshot(&world.into(), &branch.into()).unwrap();
    assert_eq!(v1_snap.head_digest(), &head0);
    assert!(v1_snap.mechanisms().is_some());
    assert!(ds
        .default_graph()
        .unwrap()
        .quads_in_graph(
            &bschema_gn,
            None,
            Some(&NamedNode::new(MECH_SCHEMA_VERSION)),
            None
        )
        .next()
        .is_none());

    // Migrate v1 -> v2 with ZERO head_digest drift and custom triple preservation.
    let migrated = store.migrate_branch_schema_v1_to_v2(world, branch).unwrap();
    assert!(migrated);
    let second = store.migrate_branch_schema_v1_to_v2(world, branch).unwrap();
    assert!(!second);

    let v2_snap = store.snapshot(&world.into(), &branch.into()).unwrap();
    assert_eq!(
        v2_snap.head_digest(),
        &head0,
        "v1->v2 must preserve head_digest"
    );
    assert!(ds
        .default_graph()
        .unwrap()
        .quads_in_graph(
            &bschema_gn,
            Some(&Term::NamedNode(NamedNode::new("urn:rena:sv2:CustomNote"))),
            None,
            None
        )
        .next()
        .is_some());

    let rows = store
        .query_select(&format!(
            "SELECT ?flow ?rate WHERE {{ \
                GRAPH <{}> {{ \
                    ?flow a <{MECH_FLOW_TEMPLATE}> ; <{MECH_RATE_EXPRESSION}> ?rate . \
                }} \
            }}",
            branch_schema_graph_iri(world, branch)
        ))
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn schema_v2_mech_triples_sparql_queryable_disk_cold_reopen_and_mem_parity() {
    let dir = tempdir().unwrap();
    let world = "w-disk-sv2";
    let branch = "main";
    let mem_ds = Arc::new(MemoryDataset::new(1));
    let mem_store = RdfWorldStore::new(mem_ds);
    let mem_head = mem_store
        .init_branch_from_turtle(world, branch, SEED_TTL, Some(valid_bundle()))
        .unwrap();

    let disk_head = {
        let ds = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
        let store = RdfWorldStore::new(ds);
        store
            .init_branch_from_turtle(world, branch, SEED_TTL, Some(valid_bundle()))
            .unwrap()
    };
    assert_eq!(
        mem_head, disk_head,
        "MemDataset vs DiskDataset head_digest parity failed"
    );

    let reopened_ds = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    let reopened = RdfWorldStore::new(reopened_ds);
    let rows = reopened
        .query_select(&format!(
            "SELECT ?ver ?flow ?rate WHERE {{ \
                GRAPH <{}> {{ \
                    ?b <{MECH_SCHEMA_VERSION}> ?ver ; \
                       <{MECH_NS}hasFlow> ?flow . \
                    ?flow <{MECH_RATE_EXPRESSION}> ?rate . \
                }} \
            }}",
            branch_schema_graph_iri(world, branch)
        ))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(matches!(
        rows[0].get("ver"),
        Some(Term::Literal(l)) if l.lexical == "2"
    ));
}
