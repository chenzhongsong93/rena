use rena_action::ActionRegistry;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use rena_world_spi::{
    branch_schema_graph_iri, ActionParamSpec, ActionSchema, ClockSpec, EventVisibility,
    GraphEffect, MechanismBundle, NumericDomainSpec, StepReceiptMeta, WorldDelta, WorldStore,
    MECH_HAS_ACTION,
};
use rena_world_store_rdf::{
    decode_action_schemas_from_rdf_action_types, project_action_schemas_as_rdf_action_types,
    RdfWorldStore,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::tempdir;

const SEED_TTL: &[u8] = br#"
@prefix ex: <urn:rena:p32:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:DepotA a ex:Depot ; ex:grain "100.0"^^xsd:double ; ex:alert "0.0"^^xsd:double .
ex:Guard1 a ex:Actor .
"#;

fn rich_action_schemas() -> Vec<ActionSchema> {
    vec![
        ActionSchema {
            id: "EscortConvoy".into(),
            parameters: vec![
                ActionParamSpec::new("actor", "ex:Actor").with_actor(true),
                ActionParamSpec::new("depot", "ex:Depot"),
                ActionParamSpec::new("delta", "double")
                    .with_unit("ton")
                    .with_domain(NumericDomainSpec {
                        values: vec![10.0, 20.0],
                        min: Some(0.0),
                        max: Some(50.0),
                        step: Some(5.0),
                    }),
            ],
            preconditions: vec!["depot.grain >= 10.0".into(), "actor.ready == ex:Yes".into()],
            effects: vec![
                GraphEffect::SetProperty {
                    target: "depot".into(),
                    predicate: "ex:convoyStatus".into(),
                    value: "ex:Escorted".into(),
                },
                GraphEffect::SetScalar {
                    target: "depot".into(),
                    stock: "ex:alert".into(),
                    value: 1.0,
                },
                GraphEffect::SetRoutesFromStatus {
                    from: "ex:DepotA".into(),
                    value: "ex:Open".into(),
                },
                GraphEffect::JumpStock {
                    target: "depot".into(),
                    stock: "ex:grain".into(),
                    delta: None,
                    delta_param: Some("delta".into()),
                    delta_factor: Some(-1.0),
                },
                GraphEffect::RecordReport {
                    holder: "actor".into(),
                    claim: "ex:ConvoySafe".into(),
                    truth: "True".into(),
                    source: "ex:Scout".into(),
                },
            ],
            visibility: EventVisibility::Witnesses(BTreeSet::from(["ex:Guard1".into()])),
        },
        ActionSchema {
            id: "CovertSignal".into(),
            parameters: vec![ActionParamSpec::new("actor", "ex:Actor")],
            preconditions: vec![],
            effects: vec![GraphEffect::JumpStock {
                target: "ex:DepotA".into(),
                stock: "ex:alert".into(),
                delta: Some(2.0),
                delta_param: None,
                delta_factor: None,
            }],
            visibility: EventVisibility::Covert,
        },
        ActionSchema {
            id: "PublicBell".into(),
            parameters: vec![],
            preconditions: vec!["ex:DepotA.grain > 0.0".into()],
            effects: vec![],
            visibility: EventVisibility::PublicByExposure,
        },
    ]
}

fn bundle_with_actions(actions: Vec<ActionSchema>) -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p3-2-dual-path".into(),
        clock: ClockSpec::default(),
        action_schemas: actions,
        ..MechanismBundle::default()
    }
}

#[test]
fn rdf_action_type_single_source_dual_path_roundtrip_cold_restart_and_shacl_preservation() {
    let schemas = rich_action_schemas();
    let projected =
        project_action_schemas_as_rdf_action_types("w-dual", "main", &schemas, None, None)
            .expect("project schemas to RDF ActionType");
    let reg = ActionRegistry::from_quads(&projected).expect("parse via rena_action ActionRegistry");
    assert_eq!(reg.action_types().len(), schemas.len());

    let decoded = decode_action_schemas_from_rdf_action_types(&projected)
        .expect("decode schemas from RDF ActionType");
    assert_eq!(decoded, schemas);

    let tmp = tempdir().unwrap();
    let db_dir = tmp.path().join("dual_path_db");
    let head1;
    let schema_gn = NamedNode::new(branch_schema_graph_iri("w-dual", "main"));
    let custom_shape_iri = NamedNode::new("urn:rena:custom:UserActionShape");

    {
        let disk = Arc::new(DiskDataset::open(&db_dir, 4).unwrap());
        let store = RdfWorldStore::new(disk.clone());
        head1 = store
            .init_branch_from_turtle(
                "w-dual",
                "main",
                SEED_TTL,
                Some(bundle_with_actions(schemas.clone())),
            )
            .unwrap();

        // Verify :schema graph contains real rena:ActionType + simulationFacet + parameterShape quads.
        let g = disk.default_graph().unwrap();
        let schema_quads: Vec<Quad> = g.quads_in_graph(&schema_gn, None, None, None).collect();
        assert!(schema_quads.iter().any(|q| q.p.0 == MECH_HAS_ACTION));
        let rena_at = rena_action::vocab::rena(rena_action::vocab::T_ACTION_TYPE);
        assert_eq!(
            schema_quads
                .iter()
                .filter(|q| q.o == Term::NamedNode(rena_at.clone()))
                .count(),
            schemas.len()
        );
        let decoded_from_store = decode_action_schemas_from_rdf_action_types(&schema_quads)
            .expect("decode stored :schema quads");
        assert_eq!(decoded_from_store, schemas);

        // Inject a custom SHACL shape in :schema and re-project mechanisms: custom shape must survive!
        let custom_ttl = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix mech: <https://rena.dev/mech#> .
<urn:rena:custom:UserActionShape> a sh:NodeShape ;
    sh:targetClass mech:ActionSchema ;
    sh:property [ sh:path mech:id ; sh:minCount 1 ] .
"#;
        {
            let mut tx = disk.begin_write().unwrap();
            for item in TurtleParser.parse(custom_ttl.as_bytes()) {
                let mut q = item.unwrap();
                q.g = Some(schema_gn.clone());
                tx.insert(&q).unwrap();
            }
            tx.commit().unwrap();
        }

        let reduced = vec![schemas[0].clone()];
        let receipt = store
            .commit_cas(
                &head1,
                &WorldDelta {
                    world_id: "w-dual".into(),
                    branch_id: "main".into(),
                    updated_mechanisms: Some(bundle_with_actions(reduced.clone())),
                    ..WorldDelta::default()
                },
                &StepReceiptMeta {
                    operation_id: "op-replace-actions".into(),
                    actor: None,
                    cause: "shrink-actions".into(),
                },
            )
            .unwrap();
        assert_ne!(receipt.new_head, head1);
        disk.checkpoint().unwrap();
    }

    // Reopen cold and confirm old removed actions are gone, new ones round-trip, and custom shape survives!
    let reopened = Arc::new(DiskDataset::open(&db_dir, 4).unwrap());
    let g = reopened.default_graph().unwrap();
    let schema_quads: Vec<Quad> = g.quads_in_graph(&schema_gn, None, None, None).collect();
    assert!(
        schema_quads
            .iter()
            .any(|q| q.s == Term::NamedNode(custom_shape_iri.clone())),
        "custom SHACL shape in :schema must NOT be deleted on mechanism reprojection"
    );
    let reg_after = ActionRegistry::from_quads(&schema_quads).unwrap();
    assert_eq!(reg_after.action_types().len(), 1);
    let decoded_after = decode_action_schemas_from_rdf_action_types(&schema_quads).unwrap();
    assert_eq!(decoded_after, vec![schemas[0].clone()]);

    let mem = Arc::new(MemoryDataset::new(1));
    let _mem_store = RdfWorldStore::new(mem);
}
