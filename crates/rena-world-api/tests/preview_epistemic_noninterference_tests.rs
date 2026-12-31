use rena_world_api::spi::{
    ActionParamSpec, ActionSchema, ClockSpec, CrossingDirection, EventVisibility, FlowEndpoint,
    FlowMatch, FlowTemplate, GroundedAction, IntegrationBudget, MechanismBundle,
    ObservabilityLevel, ObservabilityRule, ThresholdRule,
};
use rena_world_api::WorldEngine;
use std::collections::BTreeMap;

fn run_preview_for_secret_level(secret_initial: f64, viewer: &str) -> Vec<u8> {
    let engine = WorldEngine::open_memory();
    let ttl = format!(
        r#"
@prefix ex:  <https://example.org/test#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

ex:actorA a ex:Agent ;
    ex:publicScore "10.0"^^xsd:double ;
    ex:secretMeter "0.0"^^xsd:double .
ex:actorB a ex:Agent ;
    ex:publicScore "5.0"^^xsd:double ;
    ex:secretMeter "{secret_initial}"^^xsd:double .
"#
    );
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "preview-noninterference".into(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.1,
            horizon_days: 5.0,
        },
        observability: vec![ObservabilityRule {
            target_class: Some("ex:Agent".into()),
            predicate: "ex:secretMeter".into(),
            level: ObservabilityLevel::Private,
        }],
        flow_templates: vec![FlowTemplate {
            id: "secret_growth".into(),
            description: "private meter growth".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Agent".into(),
                var: Some("e".into()),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "0.2".into(),
            rate_unit: "1".into(),
            inflow: Some(FlowEndpoint {
                target: "e".into(),
                stock: "secretMeter".into(),
            }),
            outflow: None,
            equation_spec: None,
        }],
        threshold_rules: vec![ThresholdRule {
            id: "secret_alarm".into(),
            match_type: "ex:Agent".into(),
            condition: "self.secretMeter >= 0.95".into(),
            direction: CrossingDirection::UpInclusive,
            emit_event: "ex:SecretThresholdCrossed".into(),
            graph_effects: Vec::new(),
        }],
        action_schemas: vec![ActionSchema {
            id: "wait_noop".into(),
            parameters: vec![ActionParamSpec::new("actor", "ex:Agent").with_actor(true)],
            preconditions: Vec::new(),
            effects: Vec::new(),
            visibility: EventVisibility::PublicByExposure,
        }],
        ..MechanismBundle::default()
    };

    let w = "w-preview-ni".to_string();
    let b = "main".to_string();
    engine
        .init_branch_from_turtle(&w, &b, ttl.as_bytes(), Some(bundle))
        .expect("create world");
    let grounded = vec![GroundedAction {
        schema_id: "wait_noop".into(),
        args: BTreeMap::from([(
            "actor".into(),
            rena_world_api::spi::ActionArgValue::Symbol(viewer.into()),
        )]),
    }];
    let previews = engine
        .preview_actions_for(
            &w,
            &b,
            &viewer.to_string(),
            &grounded,
            1.0,
            &IntegrationBudget::default(),
        )
        .expect("preview actions");
    serde_json::to_vec(&previews).unwrap()
}

#[test]
fn preview_actions_for_enforces_epistemic_noninterference_on_private_stocks_and_thresholds() {
    // 角色 B 既有公开属性（ex:publicScore），又有私密存量（ex:secretMeter）。
    // B 初值 0.1（不触发）与 0.9（触发私有阈值）下，A 看到的 preview_actions_for 必须字节级 100% 恒等！
    let a_low = run_preview_for_secret_level(0.1, "ex:actorA");
    let a_high = run_preview_for_secret_level(0.9, "ex:actorA");
    assert_eq!(
        a_low, a_high,
        "actorA preview_actions_for leaked actorB private stock/threshold!"
    );
    let a_str = String::from_utf8(a_high).unwrap();
    assert!(
        !a_str.contains("actorB"),
        "actorA must not see actorB's private secretMeter delta: {a_str}"
    );
    assert!(
        !a_str.contains("SecretThresholdCrossed"),
        "actorA must not see actorB's private threshold event: {a_str}"
    );

    // 角色 B 本人有权观测自身私密存量变化与阈值触发
    let b_high = String::from_utf8(run_preview_for_secret_level(0.9, "ex:actorB")).unwrap();
    assert!(
        b_high.contains("actorB"),
        "actorB should see own secretMeter: {b_high}"
    );
    assert!(
        b_high.contains("SecretThresholdCrossed"),
        "actorB should see own SecretThresholdCrossed: {b_high}"
    );
}
