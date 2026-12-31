use rena_dynamics_ode::expr::{eval_expr_with_margin, infer_and_check_dimensions, parse_expr};
use rena_dynamics_ode::threshold::{advance_threshold_state, safe_side};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    ActorId, BranchId, ClockSpec, CognitionAssertion, CommittedEvent, ContinuousSnapshot,
    CrossingDirection, DimensionRegistry, DimensionVector, DimensionsSpec, DynamicsKernel,
    FlowEndpoint, FlowMatch, FlowTemplate, HeadDigest, IntegrationBudget, MechanismBundle,
    PrefixMap, SpiError, StockKey, ThresholdRule, ThresholdState, WorldId, WorldView, RDF_TYPE,
    XSD_DOUBLE,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

struct TestView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for TestView {
    fn world_id(&self) -> &WorldId {
        &self.world
    }
    fn branch_id(&self) -> &BranchId {
        &self.branch
    }
    fn head_digest(&self) -> &HeadDigest {
        &self.head
    }
    fn current_time(&self) -> f64 {
        self.time
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.prefixes
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        Some(&self.mechanisms)
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let want = self.prefixes.expand(rdf_type_iri);
        self.quads
            .iter()
            .filter(|q| q.p.0 == RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == want))
            .filter_map(|q| match &q.s {
                Term::NamedNode(n) => Some(n.0.clone()),
                _ => None,
            })
            .collect()
    }
    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        let s = self.prefixes.expand(subject_iri);
        let p = self.prefixes.expand(predicate_iri);
        self.quads
            .iter()
            .filter(|q| matches!(&q.s, Term::NamedNode(n) if n.0 == s) && q.p.0 == p)
            .map(|q| q.o.clone())
            .collect()
    }
    fn cognition_for(&self, _actor: &ActorId) -> Vec<CognitionAssertion> {
        vec![]
    }
    fn events(&self) -> Vec<CommittedEvent> {
        vec![]
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        BTreeMap::new()
    }
    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let mut stocks = BTreeMap::new();
        for key in tracked {
            for t in self.object_values(&key.entity, &key.property) {
                if let Term::Literal(l) = t {
                    if let Ok(v) = l.lexical.parse::<f64>() {
                        stocks.insert(key.clone(), v);
                        break;
                    }
                }
            }
        }
        ContinuousSnapshot {
            time: self.time,
            stocks,
            threshold_states: BTreeMap::new(),
        }
    }
}

#[test]
fn static_dimension_checker_rejects_mismatched_units() {
    let reg = DimensionRegistry::from_bases(["grain_dan", "soldier", "day"], vec![]).unwrap();
    let bad = parse_expr("1.0[grain_dan] + 2.0[soldier]").unwrap();
    let mut props = BTreeMap::new();
    let err = infer_and_check_dimensions(
        &reg,
        &mut props,
        &[(
            &bad,
            Some(DimensionVector::base("grain_dan").unwrap()),
            "bad_sum",
        )],
    )
    .unwrap_err();
    assert!(matches!(err, SpiError::UnitMismatch { .. }));
}

#[test]
fn threshold_state_machine_prevents_double_trigger_and_rearms() {
    let mut st = ThresholdState::default();
    assert!(safe_side(CrossingDirection::DownInclusive, 5.0, 3.0));
    assert!(!safe_side(CrossingDirection::DownInclusive, 3.0, 3.0));

    let k1 = advance_threshold_state("b", "th1", &mut st, 0.2, -0.1).unwrap();
    assert_eq!(k1.unwrap().crossing_ordinal, 1);
    assert!(!st.armed);
    assert!(advance_threshold_state("b", "th1", &mut st, -0.1, -0.5)
        .unwrap()
        .is_none());
    assert!(advance_threshold_state("b", "th1", &mut st, -0.5, 0.4)
        .unwrap()
        .is_none());
    assert!(st.armed);
    let k4 = advance_threshold_state("b", "th1", &mut st, 0.4, 0.0).unwrap();
    assert_eq!(k4.unwrap().crossing_ordinal, 2);
}

#[test]
fn compiles_guandu_mechanisms_and_hits_analytical_panic_day_on_zero_crossing() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bench = root.join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1");
    let ttl = std::fs::read(bench.join("world.ttl")).unwrap();
    let bundle: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(bench.join("mechanisms.json")).unwrap())
            .unwrap();
    let quads: Vec<Quad> = TurtleParser.parse(&ttl).map(|r| r.unwrap()).collect();
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("gd", "urn:rena:benchmark:guandu:");

    let mut view = TestView {
        world: "guandu".into(),
        branch: "main".into(),
        head: "h0".into(),
        time: 0.0,
        prefixes,
        mechanisms: bundle.clone(),
        quads,
    };

    let kernel = Rk4HybridDynamicsKernel;
    let sys0 = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let seg1 = kernel
        .integrate_until(
            &sys0,
            &view.continuous_snapshot(&sys0.stock_keys),
            2.0,
            &IntegrationBudget {
                dt: bundle.clock.integration_dt,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    assert!(!seg1.stopped_at_event);
    let yangwu_grain = StockKey {
        entity: "urn:rena:benchmark:guandu:YuanYangwuCamp".into(),
        property: "urn:rena:benchmark:guandu:grainStock".into(),
    };
    assert!((seg1.stocks[&yangwu_grain] - 20000.0).abs() < 1e-6);

    // Block supply route & advance stock to day 2 state -> recompile & verify panic at t=9.0.
    for q in &mut view.quads {
        if matches!(&q.s, Term::NamedNode(n) if n.0 == "urn:rena:benchmark:guandu:Route_WuchaoToYangwu")
            && q.p.0 == "urn:rena:benchmark:guandu:status"
        {
            q.o = Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Blocked"));
        }
        if matches!(&q.s, Term::NamedNode(n) if n.0 == "urn:rena:benchmark:guandu:YuanYangwuCamp")
            && q.p.0 == "urn:rena:benchmark:guandu:grainStock"
        {
            q.o = Term::Literal(Literal {
                lexical: "20000.0".into(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            });
        }
    }
    view.time = 2.0;

    let sys_blocked = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let seg2 = kernel
        .integrate_until(
            &sys_blocked,
            &view.continuous_snapshot(&sys_blocked.stock_keys),
            10.0,
            &IntegrationBudget {
                dt: bundle.clock.integration_dt,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    assert!(seg2.stopped_at_event);
    assert_eq!(seg2.triggered[0].emit_event, "gd:FaminePanic");
    assert!((seg2.triggered[0].crossing_time - 9.0).abs() < 1e-5);
}

#[test]
fn if_else_and_step_dimensions_validate_and_reject_mismatched_branches() {
    let reg = DimensionRegistry::from_bases(["grain_dan", "soldier", "min"], vec![]).unwrap();
    let ok = parse_expr("if_else(step(a.armed - 0.5) >= 0.5, 2.0[min/min], 0.0[min/min])").unwrap();
    let mut props = BTreeMap::new();
    infer_and_check_dimensions(
        &reg,
        &mut props,
        &[(
            &ok,
            Some(DimensionVector::parse("min/min").unwrap()),
            "ok_if",
        )],
    )
    .unwrap();

    let bad = parse_expr("if_else(a.armed >= 0.5, 1.0[grain_dan], 2.0[soldier])").unwrap();
    let mut props2 = BTreeMap::new();
    let err = infer_and_check_dimensions(
        &reg,
        &mut props2,
        &[(
            &bad,
            Some(DimensionVector::base("grain_dan").unwrap()),
            "bad_if",
        )],
    )
    .unwrap_err();
    assert!(matches!(err, SpiError::UnitMismatch { .. }));
}

#[test]
fn countdown_timer_with_if_else_triggers_down_inclusive_crossing_at_exact_zero() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix esc: <urn:rena:escape:> .

esc:BombTimer a esc:Timer ;
    esc:remaining "5.0"^^xsd:double ;
    esc:armed "1.0"^^xsd:double .
"#;
    let quads: Vec<Quad> = TurtleParser.parse(ttl).map(|r| r.unwrap()).collect();
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("esc", "urn:rena:escape:");

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "timer-test".into(),
        dimensions: DimensionsSpec {
            base: vec!["min".into()],
            conversions: vec![],
            property_units: BTreeMap::from([("remaining".into(), "min".into())]),
        },
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.25,
            horizon_days: 10.0,
        },
        flow_templates: vec![FlowTemplate {
            id: "TimerCountdown".into(),
            description: "Counts down when armed".into(),
            match_spec: FlowMatch {
                entity_type: "esc:Timer".into(),
                var: Some("timer".into()),
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "if_else(step(timer.armed - 0.5) >= 0.5, 1.0[min/min], 0.0[min/min])"
                .into(),
            rate_unit: "min/min".into(),
            outflow: Some(FlowEndpoint {
                target: "timer".into(),
                stock: "esc:remaining".into(),
            }),
            inflow: None,
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "BombExplode".into(),
            match_type: "esc:Timer".into(),
            condition: "timer.remaining <= 0.0[min]".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "esc:BombDetonated".into(),
            graph_effects: vec![],
        }],
        action_schemas: vec![],
        ..MechanismBundle::default()
    };

    let view = TestView {
        world: "timer-world".into(),
        branch: "main".into(),
        head: "h0".into(),
        time: 0.0,
        prefixes,
        mechanisms: bundle.clone(),
        quads,
    };

    let kernel = Rk4HybridDynamicsKernel;
    let sys = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let seg = kernel
        .integrate_until(
            &sys,
            &view.continuous_snapshot(&sys.stock_keys),
            10.0,
            &IntegrationBudget {
                dt: 0.25,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    assert!(seg.stopped_at_event);
    assert_eq!(seg.triggered[0].emit_event, "esc:BombDetonated");
    assert!((seg.triggered[0].crossing_time - 5.0).abs() < 1e-6);
}

#[test]
fn red_repro_expr_clamp_inverted_bounds_must_return_err_not_panic() {
    let expr = parse_expr("clamp(5.0, 10.0, 1.0)").unwrap();
    let outcome = std::panic::catch_unwind(|| eval_expr_with_margin(&expr, &|_, _| Ok(0.0)));
    assert!(
        outcome.is_ok(),
        "RED(#92): clamp(5.0, 10.0, 1.0) panicked instead of returning SpiError"
    );
    assert!(
        outcome.unwrap().is_err(),
        "RED(#92): clamp(5.0, 10.0, 1.0) should return Err for lo > hi"
    );
}

#[test]
fn red_repro_expr_deep_nesting_must_be_rejected_by_depth_limit() {
    let deep = format!("{}1.0{}", "(".repeat(200), ")".repeat(200));
    assert!(
        parse_expr(&deep).is_err(),
        "RED(#92): parse_expr accepted nesting depth 200 without recursion depth limit"
    );
}

#[test]
fn expr_bounds_and_clamp_edge_cases() {
    use rena_dynamics_ode::expr::{Expr, FuncName, MAX_EXPR_DEPTH, MAX_EXPR_LEN, MAX_EXPR_TOKENS};

    // Length limit
    let too_long = "1+".repeat((MAX_EXPR_LEN / 2) + 2) + "1";
    assert!(matches!(
        parse_expr(&too_long),
        Err(SpiError::ParseError(_))
    ));

    // Token limit (fit under MAX_EXPR_LEN)
    let many_tokens = vec!["1"; (MAX_EXPR_TOKENS / 2) + 5].join("+");
    assert!(many_tokens.len() <= MAX_EXPR_LEN);
    assert!(matches!(
        parse_expr(&many_tokens),
        Err(SpiError::ParseError(_))
    ));

    // Deep unary negation
    let deep_neg = format!("{}1.0", "-".repeat(MAX_EXPR_DEPTH + 1));
    assert!(matches!(
        parse_expr(&deep_neg),
        Err(SpiError::ParseError(_))
    ));

    // Evaluation depth limit on synthetic AST
    let mut ast = Expr::Number {
        value: 1.0,
        unit: None,
    };
    for _ in 0..=MAX_EXPR_DEPTH {
        ast = Expr::UnaryNeg(Box::new(ast));
    }
    assert!(matches!(
        eval_expr_with_margin(&ast, &|_, _| Ok(0.0)),
        Err(SpiError::ParseError(_))
    ));

    // Clamp with NaN/Inf field value -> NonFiniteNumber
    let clamp_field = parse_expr("clamp(s.x, 0.0, 10.0)").unwrap();
    assert!(matches!(
        eval_expr_with_margin(&clamp_field, &|_, _| Ok(f64::NAN)),
        Err(SpiError::NonFiniteNumber(_))
    ));
    let clamp_call = Expr::Call {
        func: FuncName::Clamp,
        args: vec![
            Expr::Number {
                value: 5.0,
                unit: None,
            },
            Expr::Number {
                value: 1.0,
                unit: None,
            },
            Expr::Number {
                value: f64::INFINITY,
                unit: None,
            },
        ],
    };
    assert!(matches!(
        eval_expr_with_margin(&clamp_call, &|_, _| Ok(0.0)),
        Err(SpiError::NonFiniteNumber(_))
    ));

    // Valid clamp bounds work cleanly
    let valid_clamp = parse_expr("clamp(15.0, 0.0, 10.0)").unwrap();
    assert_eq!(
        eval_expr_with_margin(&valid_clamp, &|_, _| Ok(0.0))
            .unwrap()
            .0,
        10.0
    );
}
