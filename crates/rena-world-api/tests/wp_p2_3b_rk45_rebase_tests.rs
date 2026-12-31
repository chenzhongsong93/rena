use rena_world_api::spi::{
    ActionArgValue, ActionInvocation, AnchorSpec, BoundaryKind, BoundedStockSpec,
    CalibrationSource, CanonizeOptions, CanonizeStrategy, DelayMagnitude, DelaySpec, EquationSpec,
    FlowEndpoint, FlowMatch, FlowTemplate, IntegrationBudget, IntegratorKind, MechanismBundle,
    MechanismPatch, ObservabilityLevel, ObservabilityRule, Polarity, QualitativeDriver, SpiError,
    ThresholdRule, WorldView,
};
use rena_world_api::{PatchProbeConfig, WorldEngine};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn exp_decay_bundle() -> MechanismBundle {
    serde_json::from_value(json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "wp-p2-3b-rebase-v1",
        "dimensions": {
            "base": ["water", "day"],
            "conversions": []
        },
        "clock": { "time_unit": "day", "integration_dt": 0.5, "horizon_days": 5.0 },
        "flow_templates": [
            {
                "id": "FastNonlinearOutflow",
                "description": "Nonlinear outflow sensitive to RK4 vs RK45 step size",
                "match": { "entity_type": "ex:Reservoir" },
                "rate_expression": "(0.8[1/day] * res.level + 2.0[water/day] * pow(res.level / 100.0[water] + 1.0, 2.0))",
                "rate_unit": "water/day",
                "outflow": { "target": "res", "stock": "ex:level" }
            }
        ],
        "threshold_rules": [],
        "action_schemas": [
            {
                "id": "TagStatus",
                "parameters": [
                    { "name": "actor", "type": "ex:Operator" },
                    { "name": "gate", "type": "ex:Gate" }
                ],
                "preconditions": [],
                "effects": [
                    { "op": "set_property", "target": "gate", "predicate": "ex:status", "value": "ex:Tagged" }
                ]
            }
        ]
    }))
    .unwrap()
}

fn seed_ttl() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:reb:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice rdf:type ex:Operator .
ex:pool rdf:type ex:Reservoir ; ex:level "100.0"^^xsd:double .
ex:gate1 rdf:type ex:Gate ; ex:status ex:Idle .
"#
}

fn read_level(view: &dyn WorldView) -> f64 {
    view.object_values("urn:test:reb:pool", "urn:test:reb:level")
        .into_iter()
        .find_map(|t| match t {
            rena_rdf::term::Term::Literal(l) => l.lexical.parse::<f64>().ok(),
            _ => None,
        })
        .expect("pool level literal")
}

#[test]
fn cross_integrator_canonize_forces_resimulated_and_emits_stock_diff_diagnostics() {
    let bundle = exp_decay_bundle();
    let engine = WorldEngine::open_rdf_memory();
    let world = "w-reb-cross".to_string();
    let main_b = "main".to_string();
    let feat_ff = "feat_ff".to_string();
    let feat_rk45 = "feat_rk45".to_string();
    let feat_ref = "feat_ref".to_string();

    engine
        .init_branch_from_turtle(&world, &main_b, seed_ttl(), Some(bundle))
        .unwrap();
    engine.fork_branch(&world, &main_b, &feat_ff).unwrap();
    engine.fork_branch(&world, &main_b, &feat_rk45).unwrap();
    engine.fork_branch(&world, &main_b, &feat_ref).unwrap();

    let coarse_rk4 = IntegrationBudget {
        dt: 0.5,
        integrator: IntegratorKind::Rk4,
        ..IntegrationBudget::default()
    };
    let tight_rk45 = IntegrationBudget {
        dt: 0.1,
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-8),
        atol: Some(1e-10),
        min_dt: Some(1e-7),
        max_dt: Some(0.25),
        ..IntegrationBudget::default()
    };

    engine
        .advance_time(&world, &feat_ff, 2.0, &coarse_rk4, "adv-ff")
        .unwrap();
    engine
        .advance_time(&world, &feat_rk45, 2.0, &coarse_rk4, "adv-cross")
        .unwrap();
    engine
        .advance_time(&world, &feat_ref, 2.0, &tight_rk45, "adv-ref")
        .unwrap();
    let expected_rk45_level = read_level(engine.snapshot(&world, &feat_ref).unwrap().as_ref());

    // 1. Cross-integrator canonize on non-diverged base must NOT fast-forward old RK4 snapshot;
    // it forces Resimulated + sets integrator_resimulated=true + reports stock diff diagnostics.
    let cross_receipt = engine
        .canonize_branch(
            &world,
            &feat_rk45,
            &main_b,
            &CanonizeOptions {
                operation_id: "cross-merge".into(),
                target_integrator: Some(IntegratorKind::Rk45),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(cross_receipt.strategy, CanonizeStrategy::Resimulated);
    assert!(cross_receipt.integrator_resimulated);
    assert!(
        cross_receipt
            .diagnostics
            .iter()
            .any(|d| d.contains("integrator_resimulated")),
        "missing integrator summary in diagnostics: {:?}",
        cross_receipt.diagnostics
    );
    assert!(
        cross_receipt
            .diagnostics
            .iter()
            .any(|d| d.contains("integrator_stock_diff") && d.contains("level")),
        "missing stock diff diagnostic: {:?}",
        cross_receipt.diagnostics
    );

    let main_level = read_level(engine.snapshot(&world, &main_b).unwrap().as_ref());
    let feat_level = read_level(engine.snapshot(&world, &feat_rk45).unwrap().as_ref());
    assert!(
        (main_level - feat_level).abs() > 1e-6,
        "resimulated RK45 level {main_level} should differ from coarse RK4 {feat_level}"
    );
    assert!(
        (main_level - expected_rk45_level).abs() < 1e-4,
        "resimulated RK45 level {main_level} drifted from reference RK45 {expected_rk45_level}"
    );

    // 2. Diverged same-integrator rebase keeps integrator_resimulated=false & empty diagnostics.
    let div_b = "div_same".to_string();
    let h_now = engine
        .snapshot(&world, &main_b)
        .unwrap()
        .head_digest()
        .clone();
    engine
        .init_branch_from_turtle(&world, &div_b, seed_ttl(), Some(exp_decay_bundle()))
        .unwrap();
    let same_target = "same_main".to_string();
    engine.fork_branch(&world, &div_b, &same_target).unwrap();
    engine
        .fork_branch(&world, &div_b, &"same_feat".into())
        .unwrap();
    engine
        .step_action(
            &world,
            &same_target,
            &ActionInvocation {
                schema_id: "TagStatus".into(),
                actor: "urn:test:reb:alice".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("urn:test:reb:alice".into()),
                    ),
                    (
                        "gate".into(),
                        ActionArgValue::Symbol("urn:test:reb:gate1".into()),
                    ),
                ]),
            },
            &exp_decay_bundle().action_schemas,
            "tag-main",
        )
        .unwrap();
    engine
        .advance_time(&world, &"same_feat".into(), 1.0, &coarse_rk4, "adv-same")
        .unwrap();
    let same_receipt = engine
        .canonize_branch(
            &world,
            &"same_feat".into(),
            &same_target,
            &CanonizeOptions {
                operation_id: "same-merge".into(),
                target_integrator: Some(IntegratorKind::Rk4),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(same_receipt.strategy, CanonizeStrategy::Resimulated);
    assert!(!same_receipt.integrator_resimulated);
    assert!(same_receipt.diagnostics.is_empty());

    // 3. Same-integrator non-diverged branch preserves FastForward & clean flags.
    let ff_base = "ff_base".to_string();
    engine
        .init_branch_from_turtle(&world, &ff_base, seed_ttl(), Some(exp_decay_bundle()))
        .unwrap();
    engine
        .fork_branch(&world, &ff_base, &"ff_child".into())
        .unwrap();
    engine
        .advance_time(&world, &"ff_child".into(), 1.0, &coarse_rk4, "adv-ff2")
        .unwrap();
    let ff_receipt = engine
        .canonize_branch(
            &world,
            &"ff_child".into(),
            &ff_base,
            &CanonizeOptions {
                operation_id: "ff-same".into(),
                target_integrator: None,
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(ff_receipt.strategy, CanonizeStrategy::FastForward);
    assert!(!ff_receipt.integrator_resimulated);
    assert!(ff_receipt.diagnostics.is_empty());
    let _ = h_now;
}

#[test]
fn t03_schema_inferred_sparql_leverage_and_calibrated_patch_gate_e2e() {
    let mut bundle = exp_decay_bundle();
    bundle.dimensions.property_units = BTreeMap::from([("level".into(), "water".into())]);
    bundle.delay_chains = vec![DelaySpec {
        id: "inflow_delay".into(),
        order: 3,
        match_type: Some("ex:Reservoir".into()),
        var: Some("res".into()),
        bindings: BTreeMap::new(),
        input_expression: "1.0[water]".into(),
        delay_time_expression: "2.0[day]".into(),
        initial_output_expression: None,
        unit: None,
    }];
    bundle.flow_templates = vec![FlowTemplate {
        id: "QualPump".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Reservoir".into(),
            var: Some("res".into()),
            ..FlowMatch::default()
        },
        rate_expression: "0.2[1/day] * res.level".into(),
        rate_unit: "water/day".into(),
        inflow: Some(FlowEndpoint {
            target: "res".into(),
            stock: "level".into(),
        }),
        equation_spec: Some(EquationSpec::Qualitative {
            drivers: vec![QualitativeDriver {
                target: "res.level".into(),
                polarity: Polarity::Pos,
                confidence: None,
                revealed_at: None,
            }],
            delay_mag: DelayMagnitude::MinorDelay,
            non_monotonic: false,
        }),
        ..FlowTemplate::default()
    }];
    bundle.stock_boundaries = vec![BoundedStockSpec {
        entity_type: "ex:Reservoir".into(),
        stock: "level".into(),
        min: Some(0.0),
        max: None,
        kind: BoundaryKind::DepletionOrSaturation,
    }];
    bundle.observability = vec![ObservabilityRule {
        target_class: Some("ex:Reservoir".into()),
        predicate: "ex:level".into(),
        level: ObservabilityLevel::Public,
    }];
    bundle.threshold_rules = vec![ThresholdRule {
        id: "OverflowGoal".into(),
        match_type: "ex:Reservoir".into(),
        condition: "res.level >= 500.0[water]".into(),
        direction: rena_world_api::spi::CrossingDirection::UpInclusive,
        emit_event: "ex:Overflow".into(),
        graph_effects: Vec::new(),
    }];
    bundle.anchors = vec![AnchorSpec {
        id: "SafetyAnchor".into(),
        kind: "question".into(),
        summary: "Keep reservoir level bounded".into(),
        focus_entities: Vec::new(),
        target_stock: Some("level".into()),
        activation_condition: None,
        weight: Some(1.0),
    }];

    let engine = WorldEngine::open_rdf_memory();
    let world = "w-lev-e2e".to_string();
    let main_b = "main".to_string();
    engine
        .init_branch_from_turtle(&world, &main_b, seed_ttl(), Some(bundle.clone()))
        .unwrap();

    let rows = engine
        .query_sparql(&format!(
            "SELECT ?lvl ?rank WHERE {{ \
                GRAPH <urn:rena:world:{world}:branch:{main_b}:schema_inferred> {{ \
                    ?lvl a <https://rena.dev/st#LeverageLevel> ; \
                         <https://rena.dev/st#leverageRank> ?rank . \
                }} \
            }}"
        ))
        .unwrap();
    let ranks: BTreeSet<String> = rows
        .iter()
        .filter_map(|r| match r.get("rank") {
            Some(rena_rdf::term::Term::Literal(l)) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ranks.len(),
        8,
        "expected all 8 Meadows ranks via SPARQL, got {ranks:?}"
    );

    // Flipping Pos -> definite Neg via upgrade MUST fail validate_patch & promote_patch cleanly!
    let mut bad_flow = bundle.flow_templates[0].clone();
    bad_flow.rate_expression = "10.0[water/day] - 0.1[1/day] * res.level".into();
    bad_flow.equation_spec = Some(EquationSpec::Calibrated {
        expr: bad_flow.rate_expression.clone(),
        calibration: CalibrationSource::Measured,
        provenance: Some("test".into()),
        sensitivity_band: None,
    });
    let bad_patch = MechanismPatch {
        patch_id: "flip-sign".into(),
        upgraded_flows: vec![bad_flow],
        ..MechanismPatch::default()
    };
    let rep = engine
        .validate_patch(&world, &main_b, &bad_patch, &PatchProbeConfig::default())
        .unwrap();
    assert!(!rep.accepted);
    assert!(
        rep.diagnostics
            .iter()
            .any(|d| d.contains("CALIBRATED_SIGN_FLIP")),
        "expected CALIBRATED_SIGN_FLIP diagnostic, got {:?}",
        rep.diagnostics
    );
    let err = engine
        .promote_patch(
            &world,
            &main_b,
            &bad_patch,
            &PatchProbeConfig::default(),
            "op-flip",
            None,
        )
        .unwrap_err();
    assert!(matches!(err, SpiError::AdmissionDenied(_)), "got {err:?}");

    // Matching sign upgrade passes & preserves causal head integrity.
    let mut good_flow = bundle.flow_templates[0].clone();
    good_flow.rate_expression = "0.25[1/day] * res.level".into();
    good_flow.equation_spec = Some(EquationSpec::Calibrated {
        expr: good_flow.rate_expression.clone(),
        calibration: CalibrationSource::Measured,
        provenance: Some("test-ok".into()),
        sensitivity_band: None,
    });
    let good_patch = MechanismPatch {
        patch_id: "ok-upgrade".into(),
        upgraded_flows: vec![good_flow],
        ..MechanismPatch::default()
    };
    let (ok_rep, _rec) = engine
        .promote_patch(
            &world,
            &main_b,
            &good_patch,
            &PatchProbeConfig::default(),
            "op-ok",
            None,
        )
        .unwrap();
    assert!(
        ok_rep.accepted,
        "unexpected diagnostics: {:?}",
        ok_rep.diagnostics
    );
}

#[test]
fn mem_and_rdf_engines_preserve_schema_v2_head_digest_and_bundle_parity() {
    let mem = WorldEngine::open_memory();
    let rdf = WorldEngine::open_rdf_memory();
    let world = "w-mem-rdf-parity".to_string();
    let branch = "main".to_string();
    let bundle = exp_decay_bundle();

    let h_mem = mem
        .init_branch_from_turtle(&world, &branch, seed_ttl(), Some(bundle.clone()))
        .unwrap();
    let h_rdf = rdf
        .init_branch_from_turtle(&world, &branch, seed_ttl(), Some(bundle))
        .unwrap();
    assert_eq!(
        h_mem, h_rdf,
        "Mem vs RDF schema v2 init head_digest drifted"
    );

    // Migrating already-v2 RDF branch is a no-op with 0 head_digest drift; Mem returns Ok(false).
    assert!(!rdf.migrate_branch_schema_v1_to_v2(&world, &branch).unwrap());
    assert!(!mem.migrate_branch_schema_v1_to_v2(&world, &branch).unwrap());

    let b_mem = IntegrationBudget {
        dt: 0.25,
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-7),
        atol: Some(1e-9),
        min_dt: Some(1e-6),
        max_dt: Some(0.5),
        ..IntegrationBudget::default()
    };
    let r_mem = mem
        .advance_time(&world, &branch, 1.5, &b_mem, "adv-parity")
        .unwrap();
    let r_rdf = rdf
        .advance_time(&world, &branch, 1.5, &b_mem, "adv-parity")
        .unwrap();
    assert_eq!(
        r_mem.final_head, r_rdf.final_head,
        "Mem vs RDF RK45 advance_time head_digest drifted"
    );
}
