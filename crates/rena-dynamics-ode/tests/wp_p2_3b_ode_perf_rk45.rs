use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    ActorId, AuxFormula, BoundaryKind, BoundedStockSpec, BranchId, ClockSpec, CognitionAssertion,
    CommittedEvent, ContinuousSnapshot, CrossingDirection, DimensionsSpec, DynamicsKernel,
    FlowEndpoint, FlowMatch, FlowTemplate, HeadDigest, IntegrationBudget, IntegratorKind,
    MechanismBundle, PrefixMap, SpiError, StockKey, ThresholdRule, ThresholdState, WorldId,
    WorldView, RDF_TYPE,
};
use std::collections::BTreeMap;
use std::time::Instant;

struct PerfView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for PerfView {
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
        Vec::new()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        Vec::new()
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

fn ex_prefixes() -> PrefixMap {
    let mut p = PrefixMap::default();
    p.insert("ex", "urn:rena:perf:");
    p
}

fn parse_view(ttl: &str, bundle: MechanismBundle) -> PerfView {
    let quads = TurtleParser
        .parse(ttl.as_bytes())
        .map(|r| r.expect("valid turtle"))
        .collect();
    PerfView {
        world: "w-perf".into(),
        branch: "main".into(),
        head: "sha256:init".into(),
        time: 0.0,
        prefixes: ex_prefixes(),
        mechanisms: bundle,
        quads,
    }
}

#[test]
fn integration_budget_defaults_to_rk4_and_roundtrips_serde() {
    let def = IntegrationBudget::default();
    assert_eq!(def.integrator, IntegratorKind::Rk4);
    assert!(def.rtol.is_none());
    assert!(def.atol.is_none());

    let legacy_json = r#"{"dt":0.05,"max_substeps":100,"root_tol":1e-7,"boundary_id":"legacy"}"#;
    let parsed: IntegrationBudget = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(parsed.integrator, IntegratorKind::Rk4);

    let rk45 = IntegrationBudget {
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-7),
        atol: Some(1e-9),
        min_dt: Some(1e-6),
        max_dt: Some(0.5),
        ..IntegrationBudget::default()
    };
    let encoded = serde_json::to_string(&rk45).unwrap();
    assert!(encoded.contains("\"rk45\""), "encoded={encoded}");
    let decoded: IntegrationBudget = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, rk45);
}

#[test]
fn perf_100_node_network_under_2ms_in_release_and_rk4_rk45_accuracy() {
    let mut ttl = String::from(
        "@prefix ex: <urn:rena:perf:> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..100 {
        let next = (i + 1) % 100;
        let level = 100.0 + (i as f64) * 0.5;
        ttl.push_str(&format!(
            "ex:Node{i} a ex:Tank ; ex:level \"{level}\"^^xsd:double ; ex:drain \"0.05\"^^xsd:double ; ex:next ex:Node{next} .\n"
        ));
    }

    let mut dims = BTreeMap::new();
    dims.insert("level".into(), "unit_x".into());
    dims.insert("drain".into(), "1/day".into());
    let bundle = MechanismBundle {
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.1,
            horizon_days: 10.0,
        },
        dimensions: DimensionsSpec {
            base: vec!["unit_x".into(), "day".into()],
            conversions: Vec::new(),
            property_units: dims,
        },
        aux_formulas: vec![AuxFormula {
            id: "transfer".into(),
            match_type: Some("ex:Tank".into()),
            var: Some("t".into()),
            bindings: BTreeMap::new(),
            expression: "t.level * t.drain".into(),
            unit: Some("unit_x/day".into()),
            equation_spec: None,
        }],
        flow_templates: vec![FlowTemplate {
            id: "RingTransfer".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Tank".into(),
                var: Some("t".into()),
                bindings: BTreeMap::from([("dst".into(), "t -> ex:next".into())]),
                ..FlowMatch::default()
            },
            rate_expression: "aux.transfer".into(),
            rate_unit: "unit_x/day".into(),
            outflow: Some(FlowEndpoint {
                target: "t".into(),
                stock: "level".into(),
            }),
            inflow: Some(FlowEndpoint {
                target: "dst".into(),
                stock: "level".into(),
            }),
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "LowFloor".into(),
            match_type: "ex:Tank".into(),
            condition: "t.level <= 1.0[unit_x]".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "ex:Low".into(),
            graph_effects: Vec::new(),
        }],
        ..MechanismBundle::default()
    };

    let kernel = Rk4HybridDynamicsKernel;
    let view = parse_view(&ttl, bundle.clone());
    let compiled = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    assert_eq!(compiled.stock_keys.len(), 100);

    // Warmup once
    let single_step_budget = IntegrationBudget {
        dt: 0.1,
        integrator: IntegratorKind::Rk4,
        ..IntegrationBudget::default()
    };
    let warm = kernel
        .integrate_until(&compiled, &snap, 0.1, &single_step_budget)
        .unwrap();

    // Measure 1-step (dt=0.1, horizon=0.1 across 100 nodes) median over 20 runs
    let mut step_times_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let seg = kernel
            .integrate_until(&compiled, &snap, 0.1, &single_step_budget)
            .unwrap();
        step_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(seg.substeps_taken, 1);
    }
    step_times_ms.sort_by(f64::total_cmp);
    let median_step_ms = step_times_ms[step_times_ms.len() / 2];

    let total_initial: f64 = snap.stocks.values().sum();
    let total_final: f64 = warm.stocks.values().sum();
    assert!(
        (total_final - total_initial).abs() < 1e-9,
        "ring conservation drift: init={total_initial} final={total_final}"
    );

    let rk45_budget = IntegrationBudget {
        dt: 0.1,
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-6),
        atol: Some(1e-8),
        max_dt: Some(0.5),
        ..IntegrationBudget::default()
    };
    let seg_rk4 = kernel
        .integrate_until(&compiled, &snap, 1.0, &single_step_budget)
        .unwrap();
    let seg_rk45 = kernel
        .integrate_until(&compiled, &snap, 1.0, &rk45_budget)
        .unwrap();
    for k in &compiled.stock_keys {
        let diff = (seg_rk4.stocks[k] - seg_rk45.stocks[k]).abs();
        assert!(diff < 1e-5, "stock {k:?} rk4 vs rk45 diff={diff}");
    }
    assert!(
        seg_rk45.substeps_taken < seg_rk4.substeps_taken,
        "expected RK45 to adaptively use fewer substeps ({}) than fixed RK4 ({})",
        seg_rk45.substeps_taken,
        seg_rk4.substeps_taken
    );

    println!(
        "T01_100_NODE_PERF profile={} median_step_ms={median_step_ms:.4} rk4_substeps={} rk45_substeps={}",
        if cfg!(debug_assertions) { "debug" } else { "release" },
        seg_rk4.substeps_taken,
        seg_rk45.substeps_taken
    );
    #[cfg(not(debug_assertions))]
    assert!(
        median_step_ms < 2.0,
        "T-01 100-node step median {median_step_ms:.4}ms exceeded <2ms release budget"
    );
}

#[test]
fn rk45_adaptive_accuracy_determinism_and_zero_crossing_boundaries() {
    let ttl = r#"
@prefix ex: <urn:rena:perf:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Tank1 a ex:Tank ; ex:mass "10.0"^^xsd:double ; ex:floor "10.0"^^xsd:double .
"#;
    let mut dims = BTreeMap::new();
    dims.insert("mass".into(), "unit_x".into());
    dims.insert("floor".into(), "unit_x".into());
    let bundle = MechanismBundle {
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.05,
            horizon_days: 10.0,
        },
        dimensions: DimensionsSpec {
            base: vec!["unit_x".into(), "day".into()],
            conversions: Vec::new(),
            property_units: dims,
        },
        flow_templates: vec![FlowTemplate {
            id: "Decay".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Tank".into(),
                var: Some("t".into()),
                ..FlowMatch::default()
            },
            rate_expression: "2.0[1/day] * t.mass".into(),
            rate_unit: "unit_x/day".into(),
            outflow: Some(FlowEndpoint {
                target: "t".into(),
                stock: "mass".into(),
            }),
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "HalfLifeCross".into(),
            match_type: "ex:Tank".into(),
            condition: "t.mass <= 2.0[unit_x]".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "ex:Crossed".into(),
            graph_effects: Vec::new(),
        }],
        stock_boundaries: vec![BoundedStockSpec {
            entity_type: "ex:Tank".into(),
            stock: "mass".into(),
            min: Some(0.0),
            max: None,
            kind: BoundaryKind::DepletionOrSaturation,
        }],
        ..MechanismBundle::default()
    };

    let kernel = Rk4HybridDynamicsKernel;
    let view = parse_view(ttl, bundle.clone());
    let compiled = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    let mass_key = StockKey {
        entity: "urn:rena:perf:Tank1".into(),
        property: "urn:rena:perf:mass".into(),
    };

    let rk45 = IntegrationBudget {
        dt: 0.05,
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-8),
        atol: Some(1e-10),
        min_dt: Some(1e-7),
        max_dt: Some(0.4),
        root_tol: 1e-8,
        boundary_id: "rk45-det".into(),
        ..IntegrationBudget::default()
    };
    let s1 = kernel
        .integrate_until(&compiled, &snap, 5.0, &rk45)
        .unwrap();
    let s2 = kernel
        .integrate_until(&compiled, &snap, 5.0, &rk45)
        .unwrap();
    assert!(s1.stopped_at_event);
    assert_eq!(
        s1.stocks[&mass_key].to_bits(),
        s2.stocks[&mass_key].to_bits()
    );
    let expected_t = 0.5 * 5.0_f64.ln(); // 10 * exp(-2t) = 2 => t = ln(5)/2
    assert!(
        (s1.triggered[0].crossing_time - expected_t).abs() < 1e-5,
        "crossing={} expected={expected_t}",
        s1.triggered[0].crossing_time
    );

    // Compare accuracy on un-triggered window t in [0, 0.5]: 10 * exp(-1.0)
    let free1 = kernel
        .integrate_until(&compiled, &snap, 0.5, &rk45)
        .unwrap();
    let free2 = kernel
        .integrate_until(&compiled, &snap, 0.5, &rk45)
        .unwrap();
    let exact = 10.0 * (-1.0_f64).exp();
    assert!(
        (free1.stocks[&mass_key] - exact).abs() < 1e-7,
        "rk45 val={} exact={exact}",
        free1.stocks[&mass_key]
    );
    assert_eq!(
        free1.stocks[&mass_key].to_bits(),
        free2.stocks[&mass_key].to_bits()
    );

    // StrictInvariant bound > initial must reject fail-closed on RK45 too
    let mut strict_bundle = bundle.clone();
    strict_bundle.threshold_rules.clear();
    strict_bundle.stock_boundaries = vec![BoundedStockSpec {
        entity_type: "ex:Tank".into(),
        stock: "mass".into(),
        min: Some(9.5),
        max: None,
        kind: BoundaryKind::StrictInvariant,
    }];
    let s_view = parse_view(ttl, strict_bundle.clone());
    let s_comp = kernel
        .compile_from_view(&s_view, &strict_bundle.flow_templates, &[])
        .unwrap();
    let s_snap = s_view.continuous_snapshot(&s_comp.stock_keys);
    let err = kernel
        .integrate_until(&s_comp, &s_snap, 1.0, &rk45)
        .unwrap_err();
    assert!(matches!(err, SpiError::AdmissionDenied(_)), "got {err:?}");
}
