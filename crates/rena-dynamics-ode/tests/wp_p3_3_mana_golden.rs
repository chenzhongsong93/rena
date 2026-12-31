use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    ActorId, BoundaryKind, BoundedStockSpec, ClockSpec, CognitionAssertion, CommittedEvent,
    ContinuousSnapshot, DynamicsKernel, FlowEndpoint, FlowMatch, FlowTemplate, HeadDigest,
    IntegrationBudget, IntegratorKind, MechanismBundle, PrefixMap, SpiError, StockKey,
    ThresholdState, WorldId, WorldView, RDF_TYPE,
};
use std::collections::BTreeMap;

/// Exact analytical solution reference documented for `tools/rena-sd/examples/mana.ttl`:
/// d(mana)/dt = 5 - 0.1 * mana, mana(0) = 100 at t = 20 -> 50 + 50 * e^(-2) = 56.7667641618...
const ANALYTICAL_MANA_T20_DOC: f64 = 56.7667641618;
/// Legacy explicit Euler result documented in `tools/rena-sd/README.md` at dt = 0.25, t = 20.
const LEGACY_EULER_DT025_T20_DOC: f64 = 56.5968902693;

struct ManaView {
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for ManaView {
    fn world_id(&self) -> &WorldId {
        static W: std::sync::OnceLock<WorldId> = std::sync::OnceLock::new();
        W.get_or_init(|| "mana-golden".into())
    }
    fn branch_id(&self) -> &rena_world_spi::BranchId {
        static B: std::sync::OnceLock<rena_world_spi::BranchId> = std::sync::OnceLock::new();
        B.get_or_init(|| "main".into())
    }
    fn head_digest(&self) -> &HeadDigest {
        static H: std::sync::OnceLock<HeadDigest> = std::sync::OnceLock::new();
        H.get_or_init(|| "v2:mana-golden".into())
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
            time: 0.0,
            stocks,
            threshold_states: BTreeMap::new(),
        }
    }
}

fn prefixes_ex() -> PrefixMap {
    let mut p = PrefixMap::with_standard_defaults();
    p.insert("ex", "urn:rena:ex:");
    p
}

fn mana_bundle(kind: BoundaryKind, min: Option<f64>, max: Option<f64>) -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "mana-golden".into(),
        clock: ClockSpec::default(),
        stock_boundaries: vec![BoundedStockSpec {
            entity_type: "ex:ManaSystem".into(),
            stock: "mana".into(),
            min,
            max,
            kind,
        }],
        flow_templates: vec![
            FlowTemplate {
                id: "regen".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:ManaSystem".into(),
                    var: Some("m".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "m.r".into(),
                rate_unit: "1".into(),
                inflow: Some(FlowEndpoint {
                    target: "m".into(),
                    stock: "mana".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "use".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:ManaSystem".into(),
                    var: Some("m".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "m.k * m.mana".into(),
                rate_unit: "1".into(),
                outflow: Some(FlowEndpoint {
                    target: "m".into(),
                    stock: "mana".into(),
                }),
                ..FlowTemplate::default()
            },
        ],
        ..MechanismBundle::default()
    }
}

fn explicit_euler(initial: f64, r: f64, k: f64, dt: f64, steps: usize) -> f64 {
    let mut y = initial;
    for _ in 0..steps {
        y += dt * (r - k * y);
    }
    y
}

#[test]
fn mana_rk4_and_rk45_strictly_outperform_legacy_euler_against_analytical_solution() {
    let ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Pool a ex:ManaSystem ;
    ex:mana "100.0"^^xsd:double ;
    ex:r "5.0"^^xsd:double ;
    ex:k "0.1"^^xsd:double .
"#;
    let bundle = mana_bundle(BoundaryKind::DepletionOrSaturation, Some(0.0), None);
    let view = ManaView {
        prefixes: prefixes_ex(),
        mechanisms: bundle.clone(),
        quads: TurtleParser.parse(ttl).map(|r| r.unwrap()).collect(),
    };
    let kernel = Rk4HybridDynamicsKernel;
    let compiled = kernel
        .compile_from_view(&view, &bundle.flow_templates, &[])
        .expect("mana model should compile");
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    let mana_key = StockKey {
        entity: "urn:rena:ex:Pool".into(),
        property: "urn:rena:ex:mana".into(),
    };

    let exact = 50.0 + 50.0 * (-2.0_f64).exp();
    assert!((exact - ANALYTICAL_MANA_T20_DOC).abs() < 1e-9);

    let euler_025 = explicit_euler(100.0, 5.0, 0.1, 0.25, 80);
    assert!((euler_025 - LEGACY_EULER_DT025_T20_DOC).abs() < 1e-9);
    let euler_err = (euler_025 - exact).abs();
    assert!(euler_err > 0.16 && euler_err < 0.18);

    // RK4 on identical dt = 0.25 grid
    let seg_rk4_025 = kernel
        .integrate_until(
            &compiled,
            &snap,
            20.0,
            &IntegrationBudget {
                dt: 0.25,
                integrator: IntegratorKind::Rk4,
                ..IntegrationBudget::default()
            },
        )
        .expect("RK4 dt=0.25 integration should succeed");
    let rk4_025_val = seg_rk4_025.stocks[&mana_key];
    let rk4_025_err = (rk4_025_val - exact).abs();
    assert!(
        rk4_025_err < 1e-6,
        "RK4 dt=0.25 error must be < 1e-6, got {rk4_025_err} (val={rk4_025_val}, exact={exact})"
    );
    assert!(
        rk4_025_err * 1_000.0 < euler_err,
        "ON-HDS RK4 error ({rk4_025_err}) must be >1000x smaller than legacy Euler ({euler_err})"
    );

    // Half-step convergence check (dt = 0.125): 4th-order scaling (~16x reduction)
    let seg_rk4_0125 = kernel
        .integrate_until(
            &compiled,
            &snap,
            20.0,
            &IntegrationBudget {
                dt: 0.125,
                integrator: IntegratorKind::Rk4,
                ..IntegrationBudget::default()
            },
        )
        .expect("RK4 dt=0.125 integration should succeed");
    let rk4_0125_err = (seg_rk4_0125.stocks[&mana_key] - exact).abs();
    assert!(
        rk4_0125_err < rk4_025_err / 12.0,
        "halving dt from 0.25 to 0.125 must reduce RK4 error ~16x: err025={rk4_025_err}, err0125={rk4_0125_err}"
    );

    // Deterministic adaptive RK45 check + bit-exact repeatability
    let budget_rk45 = IntegrationBudget {
        dt: 0.25,
        integrator: IntegratorKind::Rk45,
        rtol: Some(1e-9),
        atol: Some(1e-11),
        min_dt: Some(1e-6),
        max_dt: Some(1.0),
        ..IntegrationBudget::default()
    };
    let seg_rk45_a = kernel
        .integrate_until(&compiled, &snap, 20.0, &budget_rk45)
        .expect("RK45 integration A should succeed");
    let seg_rk45_b = kernel
        .integrate_until(&compiled, &snap, 20.0, &budget_rk45)
        .expect("RK45 integration B should succeed");
    let rk45_val = seg_rk45_a.stocks[&mana_key];
    let rk45_err = (rk45_val - exact).abs();
    assert!(
        rk45_err < 1e-6 && rk45_err * 1_000.0 < euler_err,
        "RK45 must achieve < 1e-6 error: rk45_err={rk45_err}, euler_err={euler_err}"
    );
    assert_eq!(
        rk45_val.to_bits(),
        seg_rk45_b.stocks[&mana_key].to_bits(),
        "RK45 must be bitwise deterministic across identical runs"
    );
}

#[test]
fn mana_pure_depletion_stays_non_negative_and_strict_invariant_rejects_out_of_bounds() {
    // 1. Positive depletion boundary: r = 0 -> mana(20) = 100 * exp(-2) = 13.53352832366127
    let ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Pool a ex:ManaSystem ;
    ex:mana "100.0"^^xsd:double ;
    ex:r "0.0"^^xsd:double ;
    ex:k "0.1"^^xsd:double .
"#;
    let bundle = mana_bundle(BoundaryKind::DepletionOrSaturation, Some(0.0), None);
    let view = ManaView {
        prefixes: prefixes_ex(),
        mechanisms: bundle.clone(),
        quads: TurtleParser.parse(ttl).map(|r| r.unwrap()).collect(),
    };
    let kernel = Rk4HybridDynamicsKernel;
    let compiled = kernel
        .compile_from_view(&view, &bundle.flow_templates, &[])
        .unwrap();
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    let mana_key = StockKey {
        entity: "urn:rena:ex:Pool".into(),
        property: "urn:rena:ex:mana".into(),
    };
    let seg = kernel
        .integrate_until(
            &compiled,
            &snap,
            20.0,
            &IntegrationBudget {
                dt: 0.25,
                integrator: IntegratorKind::Rk4,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    let val = seg.stocks[&mana_key];
    let exact_decay = 100.0 * (-2.0_f64).exp();
    assert!(val.is_finite() && val >= 0.0);
    assert!(
        (val - exact_decay).abs() < 1e-6,
        "pure decay RK4 mismatch: got={val}, exact={exact_decay}"
    );

    // 2. Negative Fail-Closed check: StrictInvariant(min=60.0) rejects trajectory converging to 50.0
    let strict_ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Pool a ex:ManaSystem ;
    ex:mana "100.0"^^xsd:double ;
    ex:r "5.0"^^xsd:double ;
    ex:k "0.1"^^xsd:double .
"#;
    let strict_bundle = mana_bundle(BoundaryKind::StrictInvariant, Some(60.0), Some(120.0));
    let strict_view = ManaView {
        prefixes: prefixes_ex(),
        mechanisms: strict_bundle.clone(),
        quads: TurtleParser.parse(strict_ttl).map(|r| r.unwrap()).collect(),
    };
    let strict_compiled = kernel
        .compile_from_view(&strict_view, &strict_bundle.flow_templates, &[])
        .unwrap();
    let strict_snap = strict_view.continuous_snapshot(&strict_compiled.stock_keys);
    let err = kernel
        .integrate_until(
            &strict_compiled,
            &strict_snap,
            20.0,
            &IntegrationBudget {
                dt: 0.25,
                integrator: IntegratorKind::Rk4,
                ..IntegrationBudget::default()
            },
        )
        .expect_err("StrictInvariant(min=60) must reject trajectory dropping toward 50");
    assert!(
        matches!(err, SpiError::AdmissionDenied(_)),
        "expected AdmissionDenied on StrictInvariant breach, got {err:?}"
    );
}
