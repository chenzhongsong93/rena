use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::term::NamedNode;
use rena_storage::{Dataset, Graph, MemoryDataset};
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_kernel::WorldKernel;
use rena_world_spi::{
    branch_schema_graph_iri, ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema,
    ClockSpec, EventVisibility, GraphEffect, MechanismBundle, NumericDomainSpec, WorldStore,
};
use rena_world_store_rdf::{decode_action_schemas_from_rdf_action_types, RdfWorldStore};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const PARITY_TTL: &[u8] = br#"
@prefix ex: <urn:rena:parity:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:loc1 a ex:Location .
ex:alice a ex:Actor ; ex:atLocation ex:loc1 .
ex:bob a ex:Actor ; ex:atLocation ex:loc1 .
ex:depot a ex:Depot ; ex:grain "100.0"^^xsd:double ; ex:status ex:Normal .
"#;

fn parity_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p3-2-action-kernel-parity".into(),
        clock: ClockSpec::default(),
        action_schemas: vec![ActionSchema {
            id: "SupplyGrain".into(),
            parameters: vec![
                ActionParamSpec::new("actor", "ex:Actor"),
                ActionParamSpec::new("depot", "ex:Depot"),
                ActionParamSpec::new("delta", "double")
                    .with_unit("ton")
                    .with_domain(NumericDomainSpec {
                        values: vec![15.0, 30.0],
                        min: None,
                        max: None,
                        step: None,
                    }),
            ],
            preconditions: vec!["depot.grain >= 15.0".into()],
            effects: vec![
                GraphEffect::SetProperty {
                    target: "depot".into(),
                    predicate: "ex:status".into(),
                    value: "ex:Supplied".into(),
                },
                GraphEffect::JumpStock {
                    target: "depot".into(),
                    stock: "ex:grain".into(),
                    delta: None,
                    delta_param: Some("delta".into()),
                    delta_factor: Some(1.0),
                },
            ],
            visibility: EventVisibility::Witnesses(BTreeSet::from(["ex:bob".into()])),
        }],
        ..MechanismBundle::default()
    }
}

#[test]
fn world_kernel_execution_with_rdf_decoded_action_schemas_matches_original_bundle_byte_for_byte() {
    let w = "w-parity".to_string();
    let b = "main".to_string();
    let bundle = parity_bundle();
    let original_schemas = bundle.action_schemas.clone();

    let ds_orig = Arc::new(MemoryDataset::new(1));
    let store_orig = Arc::new(RdfWorldStore::new(ds_orig.clone()));
    store_orig
        .init_branch_from_turtle(&w, &b, PARITY_TTL, Some(bundle.clone()))
        .unwrap();

    let schema_gn = NamedNode::new(branch_schema_graph_iri(&w, &b));
    let schema_quads: Vec<_> = ds_orig
        .default_graph()
        .unwrap()
        .quads_in_graph(&schema_gn, None, None, None)
        .collect();
    let rdf_decoded_schemas = decode_action_schemas_from_rdf_action_types(&schema_quads)
        .expect("decode RDF ActionType back to ActionSchema");
    assert_eq!(rdf_decoded_schemas, original_schemas);

    let ds_rdf = Arc::new(MemoryDataset::new(1));
    let store_rdf = Arc::new(RdfWorldStore::new(ds_rdf.clone()));
    store_rdf
        .init_branch_from_turtle(&w, &b, PARITY_TTL, Some(bundle))
        .unwrap();

    let kernel_orig = WorldKernel::new(
        store_orig.clone(),
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    );
    let kernel_rdf = WorldKernel::new(
        store_rdf.clone(),
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    );

    let grounded_orig = kernel_orig
        .ground_actions_for(&w, &b, &"ex:alice".into(), &original_schemas)
        .unwrap();
    let grounded_rdf = kernel_rdf
        .ground_actions_for(&w, &b, &"ex:alice".into(), &rdf_decoded_schemas)
        .unwrap();
    assert_eq!(grounded_orig, grounded_rdf);

    let inv = ActionInvocation {
        schema_id: "SupplyGrain".into(),
        actor: "ex:alice".into(),
        args: BTreeMap::from([
            ("actor".into(), ActionArgValue::Symbol("ex:alice".into())),
            ("depot".into(), ActionArgValue::Symbol("ex:depot".into())),
            ("delta".into(), ActionArgValue::Number(30.0)),
        ]),
    };

    let receipt_orig = kernel_orig
        .apply_action_step(&w, &b, &inv, &original_schemas, "op-parity-1")
        .unwrap();
    let receipt_rdf = kernel_rdf
        .apply_action_step(&w, &b, &inv, &rdf_decoded_schemas, "op-parity-1")
        .unwrap();
    let snap_orig = store_orig.snapshot(&w, &b).unwrap();
    let snap_rdf = store_rdf.snapshot(&w, &b).unwrap();
    assert_eq!(receipt_orig.new_head, receipt_rdf.new_head);
    assert_eq!(snap_orig.head_digest(), snap_rdf.head_digest());
    assert_eq!(
        snap_orig.object_values("urn:rena:parity:depot", "urn:rena:parity:status"),
        snap_rdf.object_values("urn:rena:parity:depot", "urn:rena:parity:status"),
    );
    assert_eq!(
        snap_orig.object_values("urn:rena:parity:depot", "urn:rena:parity:grain"),
        snap_rdf.object_values("urn:rena:parity:depot", "urn:rena:parity:grain"),
    );
    assert_eq!(
        kernel_orig.snapshot(&w, &b).unwrap().head_digest(),
        kernel_rdf.snapshot(&w, &b).unwrap().head_digest()
    );
    assert_eq!(
        kernel_orig.snapshot(&w, &b).unwrap().head_digest(),
        kernel_rdf.snapshot(&w, &b).unwrap().head_digest()
    );
    assert_eq!(
        kernel_orig
            .project_actor_view(&w, &b, &"ex:bob".into())
            .unwrap(),
        kernel_rdf
            .project_actor_view(&w, &b, &"ex:bob".into())
            .unwrap()
    );
}
