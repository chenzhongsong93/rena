use rena_storage::MemoryDataset;
use rena_world_api::spi::{
    ClockSpec, DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate, MechanismBundle,
    PerspectiveSpec,
};
use rena_world_api::{normalize_caller_key, WorldContextRequest, WorldEngine, WorldStageRequest};
use std::collections::BTreeSet;
use std::sync::Arc;

fn bundle_with_orphan_stock() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "shadow-probe".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "orphan_fill".into(),
            description: "Writes isolated stock without downstream consumer".into(),
            match_spec: FlowMatch {
                entity_type: "Tank".into(),
                ..Default::default()
            },
            active_when: None,
            rate_expression: "1.0".into(),
            rate_unit: "1/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "self".into(),
                stock: "orphanLevel".into(),
            }),
            equation_spec: None,
        }],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..Default::default()
    }
}

#[test]
fn focus_policy_shadow_records_orphan_warnings_per_caller_without_blocking() {
    let ds = Arc::new(MemoryDataset::new(1));
    let engine = WorldEngine::from_dataset(ds);
    let ttl = br#"
@prefix ex: <urn:test:shadow:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:tank1 rdf:type ex:Tank ; ex:orphanLevel "10.0"^^xsd:double .
ex:alice rdf:type ex:Actor ; ex:observes ex:tank1 .
"#;
    engine
        .init_branch_from_turtle("shadow", "main", ttl, Some(bundle_with_orphan_stock()))
        .unwrap();

    let caller_a = normalize_caller_key(Some("acme"), Some("alice"));
    let caller_b = normalize_caller_key(Some("beta"), Some("bob"));

    // Context succeeds cleanly in P1 (Shadow only), while incrementing caller_a orphan counters.
    let (ctx, shadow_a) = engine
        .world_context(
            "shadow",
            "main",
            &WorldContextRequest {
                perspective: PerspectiveSpec::Omniscient,
                seeds: vec!["urn:test:shadow:alice".into()],
                damping: None,
                max_nodes: Some(20),
                predicates: None,
                ..WorldContextRequest::default()
            },
            Some(&caller_a),
            &[],
            None,
        )
        .unwrap();
    assert!(!ctx.nodes.is_empty());
    assert!(shadow_a.shadow_only);
    assert_eq!(shadow_a.caller_key, "acme:alice");
    assert_eq!(shadow_a.checks, 1);
    assert!(shadow_a.orphan_stock_warnings >= 1);
    assert_eq!(shadow_a.would_block, 1);

    // Stage also succeeds without Shadow hard-blocking in P1 and isolates counters per caller.
    let (stage, shadow_b) = engine
        .world_stage(
            "shadow",
            "main",
            &WorldStageRequest {
                perspective: PerspectiveSpec::Omniscient,
                revealed_claims: vec![],
                turtle: Some(
                    "@prefix ex: <urn:test:shadow:> .\nex:alice ex:noted ex:tank1 .\n".into(),
                ),
                aliases: Default::default(),
                scoped_aliases: vec![],
                expected_head: None,
                operation_id: Some("op-stage-shadow".into()),
                partial_admit: false,
                extra_roots: vec![],
            },
            Some(&caller_b),
        )
        .unwrap();
    assert!(stage.admitted);
    assert_eq!(shadow_b.checks, 1);
    assert_eq!(engine.focus_shadow_metrics(&caller_a).checks, 1);
    assert_eq!(engine.focus_shadow_metrics(&caller_b).checks, 1);
}

#[test]
fn strict_stage_shacl_error_is_oracle_sanitized_for_actor() {
    let setup_world = |secret_node: &str, secret_val: &str| {
        let ds = Arc::new(MemoryDataset::new(1));
        let engine = WorldEngine::from_dataset(ds);
        let ttl = format!(
            "@prefix ex: <urn:test:oracle:> .\n\
             @prefix cog: <urn:rena:cognition:> .\n\
             @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
             ex:alice rdf:type ex:Actor ; ex:location ex:hall .\n\
             ex:{secret_node} cog:visibility \"private\" ; ex:code \"{secret_val}\" .\n"
        );
        engine
            .init_branch_from_turtle("oracle", "main", ttl.as_bytes(), None)
            .unwrap();
        let shacl = br#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:test:oracle:> .
ex:OrderShape a sh:NodeShape ;
  sh:targetClass ex:Order ;
  sh:property [ sh:path ex:qty ; sh:datatype xsd:integer ; sh:minCount 1 ] .
"#;
        engine.set_schema_turtle("oracle", shacl).unwrap();
        engine
    };

    let eng_a = setup_world("hidden_a", "111");
    let eng_b = setup_world("hidden_b", "999");

    // Actor submits bad turtle referencing a secret token present only in World A.
    let req = WorldStageRequest {
        perspective: PerspectiveSpec::Actor {
            actor: "urn:test:oracle:alice".into(),
        },
        revealed_claims: vec![],
        turtle: Some(
            "@prefix ex: <urn:test:oracle:> .\n\
             @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
             ex:order1 rdf:type ex:Order ; ex:qty \"bad\" .\n"
                .into(),
        ),
        aliases: Default::default(),
        scoped_aliases: vec![],
        expected_head: None,
        operation_id: Some("strict-err".into()),
        partial_admit: false,
        extra_roots: Vec::new(),
    };
    let (out_a, _) = eng_a.world_stage("oracle", "main", &req, None).unwrap();
    let (out_b, _) = eng_b.world_stage("oracle", "main", &req, None).unwrap();
    assert!(!out_a.admitted);
    assert!(!out_b.admitted);
    assert_eq!(
        serde_json::to_vec(&out_a.diagnostics).unwrap(),
        serde_json::to_vec(&out_b.diagnostics).unwrap()
    );

    // Reader online stage rejected cleanly.
    let (out_r, _) = eng_a
        .world_stage(
            "oracle",
            "main",
            &WorldStageRequest {
                perspective: PerspectiveSpec::Reader {
                    reveal_cursor: 0,
                    revealed_events: BTreeSet::new(),
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert!(!out_r.admitted);
    assert_ne!(
        out_r.head,
        eng_a
            .snapshot(&"oracle".to_string(), &"main".to_string())
            .unwrap()
            .head_digest()
            .clone()
    );
    assert_eq!(
        out_r.diagnostics[0].rule_id,
        "DEC-009.READER_WRITE_FORBIDDEN"
    );
}
