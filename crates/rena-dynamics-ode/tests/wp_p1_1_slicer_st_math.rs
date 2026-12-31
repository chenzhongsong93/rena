mod common;
use common::archetypes::{
    stress_resilience_archetype, suspicion_escalation_archetype,
    yerkes_dodson_qualitative_archetype, PSYCH_NS,
};
use rena_dynamics_ode::expr::{eval_expr_with_margin, infer_and_check_dimensions, parse_expr};
use rena_dynamics_ode::slicer::{analyze_backward_slice, OrphanStockKind};
use rena_dynamics_ode::st_derive::{
    derive_st_graph, derive_st_quads, DerivedLoopKind, RDF_OBJECT, RDF_PREDICATE, RDF_SUBJECT,
    ST_BALANCING_LOOP, ST_DELAY_MAGNITUDE, ST_HAS_DELAY, ST_MIXED_LOOP, ST_NON_MONOTONIC_INFLUENCE,
    ST_POSITIVELY_INFLUENCES, ST_REINFORCING_LOOP,
};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    BoundaryKind, BoundedStockSpec, CalibrationSource, ContinuousSnapshot, DelayMagnitude,
    DimensionRegistry, DimensionVector, DynamicsKernel, EquationSpec, FlowEndpoint, FlowMatch,
    FlowTemplate, HeadDigest, IntegrationBudget, LookupTable, MechanismBundle, PrefixMap, SpiError,
    StockKey, WorldView, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

struct MemView {
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for MemView {
    fn world_id(&self) -> &String {
        static W: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        W.get_or_init(|| "psych".into())
    }
    fn branch_id(&self) -> &String {
        static B: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        B.get_or_init(|| "main".into())
    }
    fn head_digest(&self) -> &HeadDigest {
        static H: std::sync::OnceLock<HeadDigest> = std::sync::OnceLock::new();
        H.get_or_init(|| "v2:psych".into())
    }
    fn current_time(&self) -> f64 {
        0.0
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
    fn cognition_for(&self, _actor: &String) -> Vec<rena_world_spi::CognitionAssertion> {
        Vec::new()
    }
    fn events(&self) -> Vec<rena_world_spi::CommittedEvent> {
        Vec::new()
    }
    fn threshold_states(&self) -> BTreeMap<String, rena_world_spi::ThresholdState> {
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
            time: 0.0,
            stocks,
            threshold_states: BTreeMap::new(),
        }
    }
}

fn load_fixture_view(ttl_rel: &str, bundle: MechanismBundle) -> MemView {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(ttl_rel);
    let bytes = std::fs::read(&path).expect("fixture turtle exists");
    let quads: Vec<Quad> = TurtleParser
        .parse(bytes.as_slice())
        .map(|r| r.unwrap())
        .collect();
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ps", PSYCH_NS);
    MemView {
        prefixes,
        mechanisms: bundle,
        quads,
    }
}

#[test]
fn r1_exp_ln_pow_sqrt_eval_domain_guards_and_dimensions() {
    let noop = |_t: &str, _p: &str| Ok(0.0);

    let (v_exp, _) = eval_expr_with_margin(&parse_expr("ln(exp(2.5))").unwrap(), &noop).unwrap();
    assert!((v_exp - 2.5).abs() < 1e-12);
    let (v_sqrt, _) =
        eval_expr_with_margin(&parse_expr("sqrt(9.0) + pow(2.0, 5.0)").unwrap(), &noop).unwrap();
    assert!((v_sqrt - 35.0).abs() < 1e-12);

    for bad in [
        "ln(0.0)",
        "ln(-1.5)",
        "sqrt(-0.01)",
        "exp(1000.0)",
        "pow(-2.0, 0.5)",
        "pow(0.0, -1.0)",
        "pow(10.0, 400.0)",
    ] {
        let ast = parse_expr(bad).unwrap();
        let err = eval_expr_with_margin(&ast, &noop).unwrap_err();
        assert!(
            matches!(err, SpiError::NonFiniteNumber(_)),
            "expected NonFiniteNumber for {bad}, got {err:?}"
        );
    }

    for bad_arity in ["exp()", "ln(1.0, 2.0)", "sqrt()", "pow(2.0)"] {
        let ast = parse_expr(bad_arity).unwrap();
        let mut reg = DimensionRegistry::default();
        reg.register_base("mana").unwrap();
        let mut known = BTreeMap::new();
        assert!(matches!(
            infer_and_check_dimensions(&reg, &mut known, &[(&ast, None, "arity")]),
            Err(SpiError::ParseError(_))
        ));
    }

    let mut reg = DimensionRegistry::default();
    reg.register_base("mana").unwrap();
    reg.register_base("day").unwrap();
    let mana = DimensionVector::parse("mana").unwrap();
    let mana_sq = DimensionVector::parse("mana*mana").unwrap();

    // Valid sqrt of mana^2 and pow(mana, 2) -> mana^2
    let mut known_ok = BTreeMap::from([("sq".into(), mana_sq.clone()), ("m".into(), mana.clone())]);
    let ast_sqrt_ok = parse_expr("sqrt(a.sq)").unwrap();
    let ast_pow_ok = parse_expr("pow(a.m, 2)").unwrap();
    infer_and_check_dimensions(
        &reg,
        &mut known_ok,
        &[
            (&ast_sqrt_ok, Some(mana.clone()), "sqrt_ok"),
            (&ast_pow_ok, Some(mana_sq), "pow_ok"),
        ],
    )
    .unwrap();

    // Reject odd exponent under sqrt and dimensional argument under ln/exp/fractional pow.
    let mut known_bad = BTreeMap::from([("m".into(), mana)]);
    assert!(matches!(
        infer_and_check_dimensions(
            &reg,
            &mut known_bad,
            &[(&parse_expr("sqrt(a.m)").unwrap(), None, "odd_sqrt")]
        ),
        Err(SpiError::InvalidDimension(_))
    ));
    assert!(matches!(
        infer_and_check_dimensions(
            &reg,
            &mut known_bad,
            &[(&parse_expr("pow(a.m, 0.5)").unwrap(), None, "frac_pow")]
        ),
        Err(SpiError::InvalidDimension(_))
    ));
    assert!(matches!(
        infer_and_check_dimensions(
            &reg,
            &mut known_bad,
            &[(&parse_expr("ln(a.m)").unwrap(), None, "dim_ln")]
        ),
        Err(SpiError::UnitMismatch { .. })
    ));
}

#[test]
fn r2_backward_slice_anchors_dormant_seed_and_orphan_stocks() {
    let mut bundle = suspicion_escalation_archetype();
    // 1. StrictInvariant stock with zero flow/aux/anchor connection -> must NOT enter slice roots & must be Isolated.
    bundle.stock_boundaries.push(BoundedStockSpec {
        entity_type: "ps:Agent".into(),
        stock: "ps:strict_budget".into(),
        min: Some(0.0),
        max: Some(100.0),
        kind: BoundaryKind::StrictInvariant,
    });
    // 2. WriteOnlySink stock + 3. OutsideAnchorSlice connected flow outside suspicion/dormant slice.
    bundle.flow_templates.push(FlowTemplate {
        id: "rumor_sink_flow".into(),
        description: "writes sink".into(),
        match_spec: FlowMatch {
            entity_type: "ps:Agent".into(),
            var: Some("self".into()),
            ..FlowMatch::default()
        },
        active_when: None,
        rate_expression: "0.05[1/day]".into(),
        rate_unit: "1/day".into(),
        outflow: None,
        inflow: Some(FlowEndpoint {
            target: "self".into(),
            stock: "ps:write_only_rumor".into(),
        }),
        equation_spec: None,
    });
    bundle.flow_templates.push(FlowTemplate {
        id: "unrelated_side_flow".into(),
        description: "unrelated active loop".into(),
        match_spec: FlowMatch {
            entity_type: "ps:Agent".into(),
            var: Some("self".into()),
            ..FlowMatch::default()
        },
        active_when: None,
        rate_expression: "0.03[1/day] * self.side_trade".into(),
        rate_unit: "1/day".into(),
        outflow: Some(FlowEndpoint {
            target: "self".into(),
            stock: "ps:side_trade".into(),
        }),
        inflow: Some(FlowEndpoint {
            target: "self".into(),
            stock: "ps:side_sink".into(),
        }),
        equation_spec: None,
    });

    let report = analyze_backward_slice(&bundle, None, &[]).expect("slice ok");
    assert!(report.shadow_mode);
    assert!(report.anchor_roots.contains("suspicion"));
    assert!(!report.anchor_roots.contains("strict_budget"));
    assert!(report.invariant_targets_excluded.contains("strict_budget"));
    assert!(report
        .protected_dormant_seeds
        .contains("latent_letter_leverage"));
    assert!(report.reachable_flows.contains("suspicion_growth"));
    assert!(report.reachable_aux.contains("mask_drive"));
    assert!(report.pruned_flows.contains("unrelated_side_flow"));

    let by_stock: BTreeMap<String, OrphanStockKind> = report
        .orphan_stocks
        .iter()
        .map(|f| (f.stock_key.clone(), f.kind))
        .collect();
    assert_eq!(
        by_stock.get("strict_budget"),
        Some(&OrphanStockKind::Isolated)
    );
    assert_eq!(
        by_stock.get("write_only_rumor"),
        Some(&OrphanStockKind::WriteOnlySink)
    );
    assert_eq!(
        by_stock.get("side_trade"),
        Some(&OrphanStockKind::OutsideAnchorSlice)
    );
    assert!(!by_stock.contains_key("latent_letter_leverage"));
    assert!(!by_stock.contains_key("suspicion"));
}

#[test]
fn r3_equation_spec_st_derivation_tarjan_loops_and_non_monotonic() {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ps", PSYCH_NS);

    let esc = suspicion_escalation_archetype();
    let esc_sum = derive_st_graph(&esc, &prefixes).unwrap();
    assert!(
        esc_sum
            .loops
            .iter()
            .any(|l| l.kind == DerivedLoopKind::Reinforcing
                && l.has_delay
                && l.dominant_delay == Some(DelayMagnitude::SignificantDelay)),
        "expected delayed Reinforcing loop, got {:?}",
        esc_sum.loops
    );
    let esc_quads = derive_st_quads(&esc, &prefixes).unwrap();
    assert!(esc_quads.iter().any(|q| q.p.0 == RDF_SUBJECT));
    assert!(esc_quads.iter().any(|q| q.p.0 == RDF_PREDICATE));
    assert!(esc_quads.iter().any(|q| q.p.0 == RDF_OBJECT));
    assert!(!esc_quads.iter().any(|q| matches!(q.o, Term::Triple(_))));
    assert!(esc_quads.iter().any(|q| q.p.0 == ST_POSITIVELY_INFLUENCES));
    assert!(esc_quads.iter().any(|q| q.p.0 == ST_DELAY_MAGNITUDE));
    assert!(esc_quads.iter().any(|q| q.p.0 == ST_HAS_DELAY));
    assert!(esc_quads
        .iter()
        .any(|q| q.p.0 == RDF_TYPE
            && matches!(&q.o, Term::NamedNode(n) if n.0 == ST_REINFORCING_LOOP)));

    let res = stress_resilience_archetype();
    let res_sum = derive_st_graph(&res, &prefixes).unwrap();
    assert!(
        res_sum
            .loops
            .iter()
            .any(|l| l.kind == DerivedLoopKind::Balancing
                && l.has_delay
                && l.dominant_delay == Some(DelayMagnitude::DominantDelay)),
        "expected delayed Balancing loop, got {:?}",
        res_sum.loops
    );
    let res_quads = derive_st_quads(&res, &prefixes).unwrap();
    assert!(res_quads.iter().any(
        |q| q.p.0 == RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == ST_BALANCING_LOOP)
    ));

    // Qualitative bundle must be rejected by P0-P1 RK4 compiler, yet derive st:* and MixedLoop cleanly.
    let qual = yerkes_dodson_qualitative_archetype();
    let view = load_fixture_view(
        "tests/fixtures/world-benchmarks-v1/psych-archetypes-v1/suspicion-escalation.ttl",
        qual.clone(),
    );
    let kernel = Rk4HybridDynamicsKernel;
    assert!(matches!(
        kernel.compile_from_view(&view, &qual.flow_templates, &qual.threshold_rules),
        Err(SpiError::InvalidDimension(_))
    ));
    let qual_quads = kernel.derive_schema_inferred(&qual, &prefixes).unwrap();
    assert!(!qual_quads.iter().any(|q| matches!(q.o, Term::Triple(_))));
    assert!(qual_quads
        .iter()
        .any(|q| q.p.0 == ST_NON_MONOTONIC_INFLUENCE));
    assert!(qual_quads
        .iter()
        .any(|q| q.p.0 == RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == ST_MIXED_LOOP)));

    // LookupTable non-monotonic inflection detection in Calibrated flow.
    let mut hill = MechanismBundle::default();
    hill.lookup_tables.push(LookupTable {
        id: "inverted_u".into(),
        points: vec![(0.0, 0.2), (0.5, 1.0), (1.0, 0.1)],
        input_unit: None,
        output_unit: None,
    });
    hill.flow_templates.push(FlowTemplate {
        id: "hill_flow".into(),
        match_spec: FlowMatch {
            entity_type: "ps:Agent".into(),
            ..FlowMatch::default()
        },
        rate_expression: "lookup(\"inverted_u\", self.arousal)".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "self".into(),
            stock: "ps:arousal".into(),
        }),
        ..FlowTemplate::default()
    });
    let hill_sum = derive_st_graph(&hill, &prefixes).unwrap();
    assert!(hill_sum.edges.iter().all(|e| e.non_monotonic));
    assert!(hill_sum
        .loops
        .iter()
        .any(|l| l.kind == DerivedLoopKind::Mixed));
}

#[test]
fn r4_psychological_archetypes_compile_step_and_sensitivity_band() {
    let kernel = Rk4HybridDynamicsKernel;

    // 1. Suspicion Escalation crosses >= 0.65 and stays within DepletionOrSaturation [0, 1].
    let esc_bundle = suspicion_escalation_archetype();
    let esc_view = load_fixture_view(
        "tests/fixtures/world-benchmarks-v1/psych-archetypes-v1/suspicion-escalation.ttl",
        esc_bundle.clone(),
    );
    let compiled = kernel
        .compile_from_view(
            &esc_view,
            &esc_bundle.flow_templates,
            &esc_bundle.threshold_rules,
        )
        .unwrap();
    assert_eq!(
        compiled.calibration_sources.get("suspicion_growth"),
        Some(&CalibrationSource::ArchetypeDefault)
    );
    let mut snap = esc_view.continuous_snapshot(&compiled.stock_keys);
    let budget = IntegrationBudget {
        dt: 0.1,
        max_substeps: 5000,
        root_tol: 1e-7,
        boundary_id: "psych-esc".into(),
        ..IntegrationBudget::default()
    };
    let seg = kernel
        .integrate_until(&compiled, &snap, 10.0, &budget)
        .unwrap();
    assert!(
        seg.stopped_at_event,
        "expected betrayal threshold crossing within 10d"
    );
    assert_eq!(seg.triggered[0].emit_event, "ps:BetrayalTriggered");
    let sus_key = StockKey {
        entity: format!("{PSYCH_NS}LinMo"),
        property: format!("{PSYCH_NS}suspicion"),
    };
    assert!((seg.stocks[&sus_key] - 0.65).abs() < 1e-4);

    // Sensitivity check across ArchetypeDefault band keeps trajectory bounded & finite.
    let mut lo_bundle = esc_bundle.clone();
    let lo_expr = "0.10[1/day] * exp(0.4 * max(0.0, self.concealment))".to_string();
    lo_bundle.aux_formulas[0].expression = lo_expr.clone();
    if let Some(EquationSpec::Calibrated { expr, .. }) =
        &mut lo_bundle.aux_formulas[0].equation_spec
    {
        *expr = lo_expr;
    }
    let lo_view = load_fixture_view(
        "tests/fixtures/world-benchmarks-v1/psych-archetypes-v1/suspicion-escalation.ttl",
        lo_bundle.clone(),
    );
    let lo_comp = kernel
        .compile_from_view(
            &lo_view,
            &lo_bundle.flow_templates,
            &lo_bundle.threshold_rules,
        )
        .unwrap();
    snap.time = 0.0;
    let lo_seg = kernel
        .integrate_until(&lo_comp, &snap, 2.0, &budget)
        .unwrap();
    let mid_seg = kernel
        .integrate_until(&compiled, &snap, 2.0, &budget)
        .unwrap();
    assert!(lo_seg.stocks[&sus_key] < mid_seg.stocks[&sus_key]);

    // 2. Stress Resilience compiles ln/sqrt/pow + delay3 and triggers BreakdownTriggered <= 0.25.
    let res_bundle = stress_resilience_archetype();
    let res_view = load_fixture_view(
        "tests/fixtures/world-benchmarks-v1/psych-archetypes-v1/stress-resilience.ttl",
        res_bundle.clone(),
    );
    let res_comp = kernel
        .compile_from_view(
            &res_view,
            &res_bundle.flow_templates,
            &res_bundle.threshold_rules,
        )
        .unwrap();
    let res_snap = res_view.continuous_snapshot(&res_comp.stock_keys);
    let res_seg = kernel
        .integrate_until(
            &res_comp,
            &res_snap,
            10.0,
            &IntegrationBudget {
                dt: 0.1,
                max_substeps: 5000,
                root_tol: 1e-7,
                boundary_id: "psych-res".into(),
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    assert!(res_seg.stopped_at_event);
    assert_eq!(res_seg.triggered[0].emit_event, "ps:BreakdownTriggered");
    let res_key = StockKey {
        entity: format!("{PSYCH_NS}ShenQing"),
        property: format!("{PSYCH_NS}resilience"),
    };
    assert!((res_seg.stocks[&res_key] - 0.25).abs() < 1e-4);
    let obs_key = StockKey {
        entity: format!("{PSYCH_NS}ShenQing"),
        property: format!("{PSYCH_NS}obsession"),
    };
    assert!((0.0..=1.0).contains(&res_seg.stocks[&obs_key]));
    let sys_delays: BTreeSet<_> = res_seg
        .stocks
        .keys()
        .filter(|k| k.entity.starts_with("urn:rena:sys:delay:"))
        .collect();
    assert_eq!(
        sys_delays.len(),
        3,
        "delay3 must create 3 internal stage stocks"
    );
}
