use rena_dynamics_ode::expr::{
    eval_expr_with_context, eval_expr_with_margin, parse_expr, safe_clamp, EvalContext,
    MAX_EXPR_DEPTH, MAX_EXPR_LEN, MAX_EXPR_TOKENS,
};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    ActorId, AuxFormula, BoundaryKind, BoundedStockSpec, CalibrationSource, ClockSpec,
    CognitionAssertion, CommittedEvent, ContinuousSnapshot, CrossingDirection, DelayMagnitude,
    DelaySpec, DimensionRegistry, DynamicsKernel, EquationSpec, FlowEndpoint, FlowMatch,
    FlowTemplate, HeadDigest, IntegrationBudget, LookupTable, MechanismBundle, Polarity, PrefixMap,
    QualitativeDriver, SpiError, StockKey, ThresholdState, WorldId, WorldView, RDF_TYPE,
    SYS_DELAY_LEVEL_PROP,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

struct MemTestView {
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for MemTestView {
    fn world_id(&self) -> &WorldId {
        static W: std::sync::OnceLock<WorldId> = std::sync::OnceLock::new();
        W.get_or_init(|| "mem-test".into())
    }
    fn branch_id(&self) -> &rena_world_spi::BranchId {
        static B: std::sync::OnceLock<rena_world_spi::BranchId> = std::sync::OnceLock::new();
        B.get_or_init(|| "main".into())
    }
    fn head_digest(&self) -> &HeadDigest {
        static H: std::sync::OnceLock<HeadDigest> = std::sync::OnceLock::new();
        H.get_or_init(|| "v2:mem".into())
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

fn empty_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "golden".into(),
        clock: ClockSpec::default(),
        ..MechanismBundle::default()
    }
}

#[test]
fn r1_expr_security_aliases_limits_and_deterministic_fuzz() {
    // if_then_else short-circuits around division by zero cleanly
    let e_then = parse_expr("if_then_else(x.denom > 0.0, x.num / x.denom, 42.0)").unwrap();
    let v_zero = eval_expr_with_margin(&e_then, &|_, p| match p {
        "denom" => Ok(0.0),
        "num" => Ok(10.0),
        _ => Err(SpiError::UnknownProperty(p.into())),
    })
    .unwrap();
    assert_eq!(v_zero.0, 42.0);
    let e_legacy = parse_expr("if_else(x.denom > 0.0, x.num / x.denom, 42.0)").unwrap();
    let v_pos =
        eval_expr_with_margin(&e_then, &|_, p| Ok(if p == "denom" { 2.0 } else { 10.0 })).unwrap();
    let v_leg = eval_expr_with_margin(&e_legacy, &|_, p| Ok(if p == "denom" { 2.0 } else { 10.0 }))
        .unwrap();
    assert_eq!(v_pos.0, v_leg.0);

    // safe_clamp + limit bounds (length / token / binary depth)
    assert!(matches!(
        safe_clamp(5.0, 10.0, 1.0, "test"),
        Err(SpiError::ParseError(_))
    ));
    assert!(matches!(
        safe_clamp(f64::NAN, 0.0, 1.0, "test"),
        Err(SpiError::NonFiniteNumber(_))
    ));
    assert!(parse_expr(&" ".repeat(MAX_EXPR_LEN + 1)).is_err());
    let flat_many = vec!["1"; MAX_EXPR_DEPTH + 2].join("+");
    assert!(matches!(
        parse_expr(&flat_many),
        Err(SpiError::ParseError(_))
    ));
    let max_tok = vec!["1"; (MAX_EXPR_TOKENS / 2) + 2].join("+");
    assert!(matches!(parse_expr(&max_tok), Err(SpiError::ParseError(_))));

    // Deterministic seeded fuzz over 512 mutated inputs -> zero panics, finite or SpiError
    let mut seed: u64 = 0x5EED_CAFE_BEEF_1029;
    let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz._+-*/()<>=!,\"[] ";
    let empty_map = BTreeMap::new();
    let empty_tbl = BTreeMap::new();
    let empty_single = BTreeSet::new();
    let empty_multi = BTreeMap::new();
    for case in 0..512 {
        let len = (case % 96) + 1;
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let ch = alphabet[(seed as usize) % alphabet.len()] as char;
            s.push(ch);
        }
        let outcome = std::panic::catch_unwind(|| {
            if let Ok(ast) = parse_expr(&s) {
                let lookup = |_: &str, _: &str| Ok(2.5);
                let ctx = EvalContext {
                    lookup: &lookup,
                    aux_values: &empty_map,
                    delay_outputs: &empty_map,
                    lookup_tables: &empty_tbl,
                    single_entities: &empty_single,
                    multi_entities: &empty_multi,
                };
                if let Ok((v, _)) = eval_expr_with_context(&ast, &ctx) {
                    assert!(v.is_finite());
                }
            }
        });
        assert!(outcome.is_ok(), "fuzz panicked on case {case}: {s}");
    }
}

#[test]
fn r2_compiler_multi_edge_aggregations_arbitrary_predicates_and_aux_dag() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:rena:ex:> .

ex:Hub1 a ex:Hub ;
    ex:mode ex:Emergency ;
    ex:tier "2"^^xsd:double ;
    ex:reserve "10.0"^^xsd:double .

ex:SupA a ex:Supplier ; ex:stock "30.0"^^xsd:double ; ex:feeds ex:Hub1 .
ex:SupB a ex:Supplier ; ex:stock "10.0"^^xsd:double ; ex:feeds ex:Hub1 .
ex:SupC a ex:Supplier ; ex:stock "20.0"^^xsd:double ; ex:feeds ex:Hub1 .
"#;
    let quads: Vec<Quad> = TurtleParser.parse(ttl).map(|r| r.unwrap()).collect();

    // 1. Bare multi-edge `.stock` without aggregation MUST fail closed
    let mut bad_bundle = empty_bundle();
    bad_bundle.flow_templates.push(FlowTemplate {
        id: "BareMultiFail".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Hub".into(),
            var: Some("h".into()),
            bindings: BTreeMap::from([("s".into(), "?h <- ex:feeds".into())]),
            ..FlowMatch::default()
        },
        rate_expression: "s.stock".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "h".into(),
            stock: "reserve".into(),
        }),
        ..FlowTemplate::default()
    });
    let kernel = Rk4HybridDynamicsKernel;
    let bad_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: bad_bundle.clone(),
        quads: quads.clone(),
    };
    assert!(matches!(
        kernel.compile_from_view(&bad_view, &bad_bundle.flow_templates, &[]),
        Err(SpiError::ParseError(_))
    ));

    // 2. Aux cycle + non-monotonic lookup rejection
    let mut cyc_bundle = empty_bundle();
    cyc_bundle.aux_formulas = vec![
        AuxFormula {
            id: "a".into(),
            expression: "aux.b + 1.0".into(),
            ..AuxFormula::default()
        },
        AuxFormula {
            id: "b".into(),
            expression: "aux.a + 1.0".into(),
            ..AuxFormula::default()
        },
    ];
    let cyc_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: cyc_bundle.clone(),
        quads: quads.clone(),
    };
    assert!(matches!(
        kernel.compile_from_view(&cyc_view, &[], &[]),
        Err(SpiError::ParseError(_))
    ));

    // 3. Reverse edge `<-`, required_properties (non-"status"), sum/avg/count/min/max, Aux DAG & Lookup, plus Quad shuffle invariance
    let mut ok_bundle = empty_bundle();
    ok_bundle.lookup_tables = vec![LookupTable {
        id: "scale_tbl".into(),
        points: vec![(0.0, 1.0), (100.0, 3.0)],
        ..LookupTable::default()
    }];
    ok_bundle.aux_formulas = vec![
        AuxFormula {
            id: "step2".into(),
            expression: "aux.step1 * 2.0".into(),
            ..AuxFormula::default()
        },
        AuxFormula {
            id: "step1".into(),
            match_type: Some("ex:Hub".into()),
            var: Some("h".into()),
            bindings: BTreeMap::from([("sups".into(), "?h <- ex:feeds".into())]),
            expression: "(sum(sups.stock) + avg(sups.stock) + min(sups.stock) + max(sups.stock) + count(sups)) * lookup(\"scale_tbl\", 50.0)".into(),
            ..AuxFormula::default()
        },
    ];
    ok_bundle.flow_templates = vec![FlowTemplate {
        id: "InflowWithAux".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Hub".into(),
            var: Some("h".into()),
            required_properties: BTreeMap::from([
                ("ex:mode".into(), "ex:Emergency".into()),
                ("ex:tier".into(), "2".into()),
            ]),
            ..FlowMatch::default()
        },
        rate_expression: "aux.step2".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "h".into(),
            stock: "reserve".into(),
        }),
        ..FlowTemplate::default()
    }];
    let view1 = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: ok_bundle.clone(),
        quads: quads.clone(),
    };
    let mut rev_quads = quads;
    rev_quads.reverse();
    let view2 = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: ok_bundle.clone(),
        quads: rev_quads,
    };
    let sys1 = kernel
        .compile_from_view(&view1, &ok_bundle.flow_templates, &[])
        .unwrap();
    let sys2 = kernel
        .compile_from_view(&view2, &ok_bundle.flow_templates, &[])
        .unwrap();
    let seg1 = kernel
        .integrate_until(
            &sys1,
            &view1.continuous_snapshot(&sys1.stock_keys),
            1.0,
            &IntegrationBudget::default(),
        )
        .unwrap();
    let seg2 = kernel
        .integrate_until(
            &sys2,
            &view2.continuous_snapshot(&sys2.stock_keys),
            1.0,
            &IntegrationBudget::default(),
        )
        .unwrap();
    // sum=60, avg=20, min=10, max=30, count=3 => 123 * lookup(50)=2.0 => 246 * 2 = 492/day => 10 + 492 = 502
    let rk = StockKey {
        entity: "urn:rena:ex:Hub1".into(),
        property: "urn:rena:ex:reserve".into(),
    };
    assert!((seg1.stocks[&rk] - 502.0).abs() < 1e-6);
    assert_eq!(seg1.stocks[&rk].to_bits(), seg2.stocks[&rk].to_bits());
}

#[test]
fn r3_delay3_analytical_step_tau_conservation_bullwhip_and_boundaries() {
    let kernel = Rk4HybridDynamicsKernel;

    // 1. Analytical delay3 step response: y(tau) = 1 - e^-3 * (1 + 3 + 4.5) = 0.57680991
    let mut step_bundle = empty_bundle();
    step_bundle.flow_templates.push(FlowTemplate {
        id: "StepAccum".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Plant".into(),
            var: Some("p".into()),
            ..FlowMatch::default()
        },
        rate_expression: "delay3(p.step_in, p.tau, 0.0)".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "p".into(),
            stock: "cum".into(),
        }),
        ..FlowTemplate::default()
    });
    let ttl_step = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:P1 a ex:Plant ; ex:cum "0.0"^^xsd:double ; ex:step_in "1.0"^^xsd:double ; ex:tau "3.0"^^xsd:double .
"#;
    let view_step = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: step_bundle.clone(),
        quads: TurtleParser.parse(ttl_step).map(|r| r.unwrap()).collect(),
    };
    let sys_step = kernel
        .compile_from_view(&view_step, &step_bundle.flow_templates, &[])
        .unwrap();
    let seg_step = kernel
        .integrate_until(
            &sys_step,
            &view_step.continuous_snapshot(&sys_step.stock_keys),
            3.0,
            &IntegrationBudget {
                dt: 0.05,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    let stage2_key = sys_step
        .delay_chains
        .iter()
        .find(|c| c.order == 3)
        .unwrap()
        .stage_keys
        .last()
        .unwrap()
        .clone();
    let y_at_tau = seg_step.stocks[&stage2_key] * 3.0 / 3.0;
    let exact = 1.0 - (-3.0_f64).exp() * (1.0 + 3.0 + 4.5);
    assert!(
        (y_at_tau - exact).abs() < 1e-4,
        "delay3 step response at tau got {y_at_tau}, exact {exact}"
    );

    // 2. Time-varying tau conservation + partial stage Storage error + tau<=0 InvalidDimension
    let mut tv_bundle = empty_bundle();
    tv_bundle.delay_chains.push(DelaySpec {
        id: "tv".into(),
        order: 3,
        match_type: Some("ex:Plant".into()),
        var: Some("p".into()),
        input_expression: "2.0".into(),
        delay_time_expression: "p.tau".into(),
        initial_output_expression: Some("1.0".into()),
        ..DelaySpec::default()
    });
    tv_bundle.flow_templates = vec![
        FlowTemplate {
            id: "TauGrow".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Plant".into(),
                var: Some("p".into()),
                ..FlowMatch::default()
            },
            rate_expression: "0.5".into(),
            rate_unit: "1".into(),
            inflow: Some(FlowEndpoint {
                target: "p".into(),
                stock: "tau".into(),
            }),
            ..FlowTemplate::default()
        },
        FlowTemplate {
            id: "NetMaterial".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Plant".into(),
                var: Some("p".into()),
                ..FlowMatch::default()
            },
            rate_expression: "2.0 - delay.tv".into(),
            rate_unit: "1".into(),
            inflow: Some(FlowEndpoint {
                target: "p".into(),
                stock: "cum".into(),
            }),
            ..FlowTemplate::default()
        },
    ];
    let tv_ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:P1 a ex:Plant ; ex:cum "0.0"^^xsd:double ; ex:tau "2.0"^^xsd:double .
"#;
    let tv_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: tv_bundle.clone(),
        quads: TurtleParser.parse(tv_ttl).map(|r| r.unwrap()).collect(),
    };
    let sys_tv = kernel
        .compile_from_view(&tv_view, &tv_bundle.flow_templates, &[])
        .unwrap();
    let tv_stages = &sys_tv.delay_chains[0].stage_keys;
    let mut init_snap = tv_view.continuous_snapshot(&sys_tv.stock_keys);
    let seg_tv = kernel
        .integrate_until(
            &sys_tv,
            &init_snap,
            4.0,
            &IntegrationBudget {
                dt: 0.05,
                ..IntegrationBudget::default()
            },
        )
        .unwrap();
    let total_0 = 1.0 * 2.0; // steady-state equilibrium total sum S_k(0) = y0 * tau0 = 2.0
    let total_t: f64 = tv_stages.iter().map(|k| seg_tv.stocks[k]).sum();
    let cum_key = StockKey {
        entity: "urn:rena:ex:P1".into(),
        property: "urn:rena:ex:cum".into(),
    };
    assert!(
        ((total_t - total_0) - seg_tv.stocks[&cum_key]).abs() < 1e-4,
        "Vensim varying-tau material conservation violated: delta_S={}, net_in_out={}",
        total_t - total_0,
        seg_tv.stocks[&cum_key]
    );

    // Partial stage failure -> SpiError::Storage
    init_snap.stocks.insert(tv_stages[0].clone(), 1.0);
    assert!(matches!(
        kernel.integrate_until(&sys_tv, &init_snap, 1.0, &IntegrationBudget::default()),
        Err(SpiError::Storage(_))
    ));

    // tau <= 0 -> SpiError::InvalidDimension
    let zero_tau_ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:P1 a ex:Plant ; ex:cum "0.0"^^xsd:double ; ex:tau "0.0"^^xsd:double .
"#;
    let bad_tau_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: tv_bundle.clone(),
        quads: TurtleParser
            .parse(zero_tau_ttl)
            .map(|r| r.unwrap())
            .collect(),
    };
    let sys_bad_tau = kernel
        .compile_from_view(&bad_tau_view, &tv_bundle.flow_templates, &[])
        .unwrap();
    assert!(matches!(
        kernel.integrate_until(
            &sys_bad_tau,
            &bad_tau_view.continuous_snapshot(&sys_bad_tau.stock_keys),
            1.0,
            &IntegrationBudget::default(),
        ),
        Err(SpiError::InvalidDimension(_))
    ));

    // 3. DepletionOrSaturation vs StrictInvariant
    let drain_ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:T1 a ex:Tank ; ex:lvl "2.0"^^xsd:double .
"#;
    let make_bnd_bundle = |kind: BoundaryKind| {
        let mut b = empty_bundle();
        b.flow_templates.push(FlowTemplate {
            id: "Drain".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Tank".into(),
                var: Some("t".into()),
                ..FlowMatch::default()
            },
            rate_expression: "5.0".into(),
            rate_unit: "1".into(),
            outflow: Some(FlowEndpoint {
                target: "t".into(),
                stock: "lvl".into(),
            }),
            ..FlowTemplate::default()
        });
        b.stock_boundaries.push(BoundedStockSpec {
            entity_type: "ex:Tank".into(),
            stock: "lvl".into(),
            min: Some(0.0),
            max: Some(100.0),
            kind,
        });
        b
    };
    let dep_b = make_bnd_bundle(BoundaryKind::DepletionOrSaturation);
    let dep_v = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: dep_b.clone(),
        quads: TurtleParser.parse(drain_ttl).map(|r| r.unwrap()).collect(),
    };
    let dep_sys = kernel
        .compile_from_view(&dep_v, &dep_b.flow_templates, &[])
        .unwrap();
    let dep_seg = kernel
        .integrate_until(
            &dep_sys,
            &dep_v.continuous_snapshot(&dep_sys.stock_keys),
            2.0,
            &IntegrationBudget::default(),
        )
        .unwrap();
    let lvl_k = StockKey {
        entity: "urn:rena:ex:T1".into(),
        property: "urn:rena:ex:lvl".into(),
    };
    assert_eq!(dep_seg.stocks[&lvl_k], 0.0);

    let strict_b = make_bnd_bundle(BoundaryKind::StrictInvariant);
    let strict_v = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: strict_b.clone(),
        quads: TurtleParser.parse(drain_ttl).map(|r| r.unwrap()).collect(),
    };
    let strict_sys = kernel
        .compile_from_view(&strict_v, &strict_b.flow_templates, &[])
        .unwrap();
    assert!(matches!(
        kernel.integrate_until(
            &strict_sys,
            &strict_v.continuous_snapshot(&strict_sys.stock_keys),
            2.0,
            &IntegrationBudget::default(),
        ),
        Err(SpiError::AdmissionDenied(_))
    ));

    // 4. Frozen bullwhip-delay3 fixture: genuine order overshoot & multi-echelon amplification > 1.0
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bench = root.join("../../tests/fixtures/world-benchmarks-v1/supply-chain-bullwhip-v1");
    let bw_bundle: MechanismBundle = serde_json::from_str(
        &std::fs::read_to_string(bench.join("bullwhip-delay3-mechanisms.json")).unwrap(),
    )
    .unwrap();
    let bw_quads: Vec<Quad> = TurtleParser
        .parse(&std::fs::read(bench.join("bullwhip-delay3-world.ttl")).unwrap())
        .map(|r| r.unwrap())
        .collect();
    let mut bw_pref = PrefixMap::with_standard_defaults();
    bw_pref.insert("sc", "urn:rena:benchmark:supplychain:");
    let bw_view = MemTestView {
        prefixes: bw_pref,
        mechanisms: bw_bundle.clone(),
        quads: bw_quads,
    };
    let bw_sys = kernel
        .compile_from_view(&bw_view, &bw_bundle.flow_templates, &[])
        .unwrap();
    let ret_obs_key = bw_sys
        .delay_chains
        .iter()
        .find(|c| c.chain_id == "dist_order_obs")
        .unwrap()
        .stage_keys[0]
        .clone();
    let fac_obs_key = bw_sys
        .delay_chains
        .iter()
        .find(|c| c.chain_id == "factory_order_obs")
        .unwrap()
        .stage_keys[0]
        .clone();
    let mut cur_snap = bw_view.continuous_snapshot(&bw_sys.stock_keys);
    let mut max_ret_order = 0.0_f64;
    let mut max_fac_order = 0.0_f64;
    for _ in 0..60 {
        let seg = kernel
            .integrate_until(&bw_sys, &cur_snap, 0.2, &IntegrationBudget::default())
            .unwrap();
        max_ret_order = max_ret_order.max(seg.stocks[&ret_obs_key] / 0.25);
        max_fac_order = max_fac_order.max(seg.stocks[&fac_obs_key] / 0.25);
        cur_snap = ContinuousSnapshot {
            time: seg.end_time,
            stocks: seg.stocks,
            threshold_states: seg.threshold_states,
        };
    }
    let demand_step_rate = 15.0;
    assert!(
        max_ret_order > demand_step_rate,
        "tier-1 bullwhip missing: peak_ret={max_ret_order} <= {demand_step_rate}"
    );
    assert!(
        max_fac_order > max_ret_order,
        "tier-2 bullwhip amplification missing: fac={max_fac_order} <= ret={max_ret_order}"
    );
}

#[test]
fn r4_equation_spec_qualitative_rejection_polarity_and_calibration_sources() {
    let kernel = Rk4HybridDynamicsKernel;
    let ttl = br#"
@prefix ex: <urn:rena:ex:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:A1 a ex:Node ; ex:val "10.0"^^xsd:double .
"#;
    let quads: Vec<Quad> = TurtleParser.parse(ttl).map(|r| r.unwrap()).collect();

    // 1. Qualitative on FlowTemplate & AuxFormula rejected cleanly at compile_dynamics
    let mut qual_flow = empty_bundle();
    qual_flow.flow_templates.push(FlowTemplate {
        id: "QualFlow".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Node".into(),
            var: Some("n".into()),
            ..FlowMatch::default()
        },
        rate_expression: "1.0".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "n".into(),
            stock: "val".into(),
        }),
        equation_spec: Some(EquationSpec::Qualitative {
            drivers: vec![QualitativeDriver {
                target: "ex:Trust".into(),
                polarity: Polarity::Neg,
                confidence: Some(0.8),
                revealed_at: None,
            }],
            delay_mag: DelayMagnitude::SignificantDelay,
            non_monotonic: false,
        }),
        ..FlowTemplate::default()
    });
    let q_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: qual_flow.clone(),
        quads: quads.clone(),
    };
    assert!(matches!(
        kernel.compile_from_view(&q_view, &qual_flow.flow_templates, &[]),
        Err(SpiError::InvalidDimension(_))
    ));

    let mut qual_aux = empty_bundle();
    qual_aux.aux_formulas.push(AuxFormula {
        id: "q_aux".into(),
        expression: "1.0".into(),
        equation_spec: Some(EquationSpec::Qualitative {
            drivers: vec![QualitativeDriver {
                target: "ex:Fear".into(),
                polarity: Polarity::Pos,
                confidence: Some(0.9),
                revealed_at: None,
            }],
            delay_mag: DelayMagnitude::MinorDelay,
            non_monotonic: true,
        }),
        ..AuxFormula::default()
    });
    let qa_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: qual_aux.clone(),
        quads: quads.clone(),
    };
    assert!(matches!(
        kernel.compile_from_view(&qa_view, &[], &[]),
        Err(SpiError::InvalidDimension(_))
    ));

    // 2. Integer polarity rejected by serde + invalid band / confidence rejected
    assert!(serde_json::from_str::<Polarity>("1").is_err());
    assert!(serde_json::from_str::<Polarity>("-1").is_err());
    let mut bad_band = empty_bundle();
    bad_band.flow_templates.push(FlowTemplate {
        id: "BadBand".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Node".into(),
            ..FlowMatch::default()
        },
        rate_expression: "1.0".into(),
        rate_unit: "1".into(),
        equation_spec: Some(EquationSpec::Calibrated {
            expr: "1.0".into(),
            calibration: CalibrationSource::Measured,
            provenance: None,
            sensitivity_band: Some((10.0, 5.0)),
        }),
        ..FlowTemplate::default()
    });
    assert!(bad_band.validate_finite().is_err());

    // 3. Calibrated preserves CalibrationSource::Measured/Expert/ArchetypeDefault
    let mut cal_b = empty_bundle();
    cal_b.aux_formulas.push(AuxFormula {
        id: "c_aux".into(),
        expression: "2.0".into(),
        equation_spec: Some(EquationSpec::Calibrated {
            expr: "2.0".into(),
            calibration: CalibrationSource::Expert,
            provenance: None,
            sensitivity_band: Some((1.0, 3.0)),
        }),
        ..AuxFormula::default()
    });
    cal_b.flow_templates.push(FlowTemplate {
        id: "c_flow".into(),
        match_spec: FlowMatch {
            entity_type: "ex:Node".into(),
            var: Some("n".into()),
            ..FlowMatch::default()
        },
        rate_expression: "aux.c_aux".into(),
        rate_unit: "1".into(),
        inflow: Some(FlowEndpoint {
            target: "n".into(),
            stock: "val".into(),
        }),
        equation_spec: Some(EquationSpec::Calibrated {
            expr: "aux.c_aux".into(),
            calibration: CalibrationSource::ArchetypeDefault,
            provenance: Some("archetype".into()),
            sensitivity_band: None,
        }),
        ..FlowTemplate::default()
    });
    let cal_view = MemTestView {
        prefixes: prefixes_ex(),
        mechanisms: cal_b.clone(),
        quads,
    };
    let sys = kernel
        .compile_from_view(&cal_view, &cal_b.flow_templates, &[])
        .unwrap();
    assert_eq!(sys.calibration_sources["c_aux"], CalibrationSource::Expert);
    assert_eq!(
        sys.calibration_sources["c_flow"],
        CalibrationSource::ArchetypeDefault
    );
    assert!(DimensionRegistry::default()
        .validate_dimension(&rena_world_spi::DimensionVector::dimensionless())
        .is_ok());
    let _ = CrossingDirection::UpInclusive;
    let _ = SYS_DELAY_LEVEL_PROP;
}
