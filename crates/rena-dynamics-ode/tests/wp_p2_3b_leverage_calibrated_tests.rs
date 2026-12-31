use rena_dynamics_ode::st_derive::{
    ST_HAS_LEVERAGE_LEVEL, ST_LEVERAGE_LEVEL, ST_LEVERAGE_RANK, ST_LEV_BUFFERS_AND_STOCKS,
    ST_LEV_GOALS_AND_ANCHORS, ST_LEV_INFORMATION_FLOWS, ST_LEV_MATERIAL_DELAYS,
    ST_LEV_NEGATIVE_LOOPS, ST_LEV_PARAMETERS, ST_LEV_POSITIVE_LOOPS, ST_LEV_RULES_AND_CONTRACTS,
};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::term::Term;
use rena_world_spi::{
    ActionSchema, AnchorSpec, AuxFormula, BoundaryKind, BoundedStockSpec, CalibrationSource,
    ClockSpec, CrossingDirection, DelayMagnitude, DelaySpec, DimensionsSpec, DynamicsKernel,
    EquationSpec, FlowEndpoint, FlowMatch, FlowTemplate, GraphEffect, LookupTable, MechanismBundle,
    ObservabilityLevel, ObservabilityRule, Polarity, PrefixMap, QualitativeDriver, ThresholdRule,
    RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

fn full_leverage_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "leverage-8".into(),
        dimensions: DimensionsSpec {
            base: vec!["unit_x".into(), "day".into()],
            conversions: Vec::new(),
            property_units: BTreeMap::from([
                ("a".into(), "unit_x".into()),
                ("b".into(), "unit_x".into()),
                ("c".into(), "unit_x".into()),
                ("d".into(), "unit_x".into()),
            ]),
        },
        clock: ClockSpec::default(),
        aux_formulas: vec![AuxFormula {
            id: "param_drive".into(),
            match_type: Some("ex:Node".into()),
            var: Some("n".into()),
            bindings: BTreeMap::new(),
            expression: "0.2[1/day] * n.a".into(),
            unit: Some("unit_x/day".into()),
            equation_spec: None,
        }],
        lookup_tables: vec![LookupTable {
            id: "curve_u".into(),
            points: vec![(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)],
            input_unit: None,
            output_unit: None,
        }],
        delay_chains: vec![DelaySpec {
            id: "mat_delay".into(),
            order: 3,
            match_type: Some("ex:Node".into()),
            var: Some("n".into()),
            bindings: BTreeMap::new(),
            input_expression: "n.a".into(),
            delay_time_expression: "2.0[day]".into(),
            initial_output_expression: None,
            unit: None,
        }],
        flow_templates: vec![
            // Positive / Reinforcing loop: a ->+ b ->+ a
            FlowTemplate {
                id: "PosAB".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Node".into(),
                    var: Some("n".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "0.1[1/day] * n.a".into(),
                rate_unit: "unit_x/day".into(),
                inflow: Some(FlowEndpoint {
                    target: "n".into(),
                    stock: "b".into(),
                }),
                equation_spec: Some(EquationSpec::Qualitative {
                    drivers: vec![QualitativeDriver {
                        target: "n.a".into(),
                        polarity: Polarity::Pos,
                        confidence: None,
                        revealed_at: None,
                    }],
                    delay_mag: DelayMagnitude::MinorDelay,
                    non_monotonic: false,
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "PosBA".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Node".into(),
                    var: Some("n".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "0.1[1/day] * n.b".into(),
                rate_unit: "unit_x/day".into(),
                inflow: Some(FlowEndpoint {
                    target: "n".into(),
                    stock: "a".into(),
                }),
                equation_spec: Some(EquationSpec::Qualitative {
                    drivers: vec![QualitativeDriver {
                        target: "n.b".into(),
                        polarity: Polarity::Pos,
                        confidence: None,
                        revealed_at: None,
                    }],
                    delay_mag: DelayMagnitude::MinorDelay,
                    non_monotonic: false,
                }),
                ..FlowTemplate::default()
            },
            // Negative / Balancing loop: c ->+ d ->- c
            FlowTemplate {
                id: "BalCD".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Node".into(),
                    var: Some("n".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "0.1[1/day] * n.c".into(),
                rate_unit: "unit_x/day".into(),
                inflow: Some(FlowEndpoint {
                    target: "n".into(),
                    stock: "d".into(),
                }),
                equation_spec: Some(EquationSpec::Qualitative {
                    drivers: vec![QualitativeDriver {
                        target: "n.c".into(),
                        polarity: Polarity::Pos,
                        confidence: None,
                        revealed_at: None,
                    }],
                    delay_mag: DelayMagnitude::MinorDelay,
                    non_monotonic: false,
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "BalDC".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Node".into(),
                    var: Some("n".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "1.0[unit_x/day] - 0.1[1/day] * n.d".into(),
                rate_unit: "unit_x/day".into(),
                inflow: Some(FlowEndpoint {
                    target: "n".into(),
                    stock: "c".into(),
                }),
                equation_spec: Some(EquationSpec::Qualitative {
                    drivers: vec![QualitativeDriver {
                        target: "n.d".into(),
                        polarity: Polarity::Neg,
                        confidence: None,
                        revealed_at: None,
                    }],
                    delay_mag: DelayMagnitude::MinorDelay,
                    non_monotonic: false,
                }),
                ..FlowTemplate::default()
            },
        ],
        stock_boundaries: vec![BoundedStockSpec {
            entity_type: "ex:Node".into(),
            stock: "a".into(),
            min: Some(0.0),
            max: None,
            kind: BoundaryKind::DepletionOrSaturation,
        }],
        observability: vec![ObservabilityRule {
            target_class: Some("ex:Node".into()),
            predicate: "ex:secretSignal".into(),
            level: ObservabilityLevel::Private,
        }],
        action_schemas: vec![ActionSchema {
            id: "SendIntel".into(),
            effects: vec![GraphEffect::RecordReport {
                holder: "actor".into(),
                claim: "ex:signal".into(),
                truth: "True".into(),
                source: "obs".into(),
            }],
            ..ActionSchema::default()
        }],
        threshold_rules: vec![ThresholdRule {
            id: "GoalCeiling".into(),
            match_type: "ex:Node".into(),
            condition: "n.a >= 50.0[unit_x]".into(),
            direction: CrossingDirection::UpInclusive,
            emit_event: "ex:GoalHit".into(),
            graph_effects: Vec::new(),
        }],
        anchors: vec![AnchorSpec {
            id: "MainQuestion".into(),
            kind: "question".into(),
            summary: "Balance c vs a".into(),
            focus_entities: Vec::new(),
            target_stock: Some("a".into()),
            activation_condition: None,
            weight: Some(1.0),
        }],
        ..MechanismBundle::default()
    }
}

#[test]
fn meadows_all_8_leverage_levels_materialized_in_schema_inferred() {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ex", "urn:rena:lev:");
    let bundle = full_leverage_bundle();
    let kernel = Rk4HybridDynamicsKernel;
    let quads = kernel.derive_schema_inferred(&bundle, &prefixes).unwrap();

    let expected_levels = [
        (ST_LEV_PARAMETERS, "12"),
        (ST_LEV_BUFFERS_AND_STOCKS, "11"),
        (ST_LEV_MATERIAL_DELAYS, "9"),
        (ST_LEV_NEGATIVE_LOOPS, "8"),
        (ST_LEV_POSITIVE_LOOPS, "7"),
        (ST_LEV_INFORMATION_FLOWS, "6"),
        (ST_LEV_RULES_AND_CONTRACTS, "5"),
        (ST_LEV_GOALS_AND_ANCHORS, "3"),
    ];

    for (iri, rank) in expected_levels {
        assert!(
            quads.iter().any(|q| {
                matches!(&q.s, Term::NamedNode(s) if s.0 == iri)
                    && q.p.0 == RDF_TYPE
                    && matches!(&q.o, Term::NamedNode(o) if o.0 == ST_LEVERAGE_LEVEL)
            }),
            "missing rdf:type st:LeverageLevel for {iri}"
        );
        assert!(
            quads.iter().any(|q| {
                matches!(&q.s, Term::NamedNode(s) if s.0 == iri)
                    && q.p.0 == ST_LEVERAGE_RANK
                    && matches!(&q.o, Term::Literal(l) if l.lexical == rank)
            }),
            "missing st:leverageRank {rank} for {iri}"
        );
    }

    let linked_levels: BTreeSet<String> = quads
        .iter()
        .filter(|q| q.p.0 == ST_HAS_LEVERAGE_LEVEL)
        .filter_map(|q| match &q.o {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    for (iri, _) in expected_levels {
        assert!(
            linked_levels.contains(iri),
            "expected at least one bundle artifact linked via st:hasLeverageLevel to {iri}, got {linked_levels:?}"
        );
    }
}

#[test]
fn calibrated_upgrade_partial_derivative_sign_consistency_and_non_monotonic_exemptions() {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ex", "urn:rena:cal:");
    let kernel = Rk4HybridDynamicsKernel;

    let mut old_bundle = full_leverage_bundle();
    old_bundle.flow_templates = vec![
        FlowTemplate {
            id: "MonoGrow".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Node".into(),
                var: Some("n".into()),
                ..FlowMatch::default()
            },
            rate_expression: "0.2[1/day] * n.a".into(),
            rate_unit: "unit_x/day".into(),
            inflow: Some(FlowEndpoint {
                target: "n".into(),
                stock: "b".into(),
            }),
            equation_spec: Some(EquationSpec::Qualitative {
                drivers: vec![QualitativeDriver {
                    target: "n.a".into(),
                    polarity: Polarity::Pos,
                    confidence: None,
                    revealed_at: None,
                }],
                delay_mag: DelayMagnitude::MinorDelay,
                non_monotonic: false,
            }),
            ..FlowTemplate::default()
        },
        FlowTemplate {
            id: "NonMonoAllowed".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Node".into(),
                var: Some("n".into()),
                ..FlowMatch::default()
            },
            rate_expression: "0.2[1/day] * n.a".into(),
            rate_unit: "unit_x/day".into(),
            inflow: Some(FlowEndpoint {
                target: "n".into(),
                stock: "c".into(),
            }),
            equation_spec: Some(EquationSpec::Qualitative {
                drivers: vec![QualitativeDriver {
                    target: "n.a".into(),
                    polarity: Polarity::Pos,
                    confidence: None,
                    revealed_at: None,
                }],
                delay_mag: DelayMagnitude::MinorDelay,
                non_monotonic: true,
            }),
            ..FlowTemplate::default()
        },
    ];

    // 1. Flipping Pos -> definite Neg on non_monotonic=false MUST fail with structured diagnostic.
    let mut flipped = old_bundle.clone();
    let cal_neg_expr = "1.0[unit_x/day] - 0.5[1/day] * n.a".to_string();
    flipped.flow_templates[0].rate_expression = cal_neg_expr.clone();
    flipped.flow_templates[0].equation_spec = Some(EquationSpec::Calibrated {
        expr: cal_neg_expr,
        calibration: CalibrationSource::Measured,
        provenance: Some("test-flip".into()),
        sensitivity_band: None,
    });
    let diags_flip = kernel
        .validate_calibrated_upgrade(&old_bundle, &flipped, &prefixes)
        .unwrap();
    assert!(
        !diags_flip.is_empty(),
        "expected structured diagnostic for Pos -> definite Neg sign flip"
    );
    assert!(
        diags_flip[0].code.contains("SIGN"),
        "got {:?}",
        diags_flip[0]
    );

    // 2. Same sign (Pos -> Pos) succeeds with 0 diagnostics.
    let mut same_sign = old_bundle.clone();
    let cal_pos_expr = "0.25[1/day] * n.a".to_string();
    same_sign.flow_templates[0].rate_expression = cal_pos_expr.clone();
    same_sign.flow_templates[0].equation_spec = Some(EquationSpec::Calibrated {
        expr: cal_pos_expr,
        calibration: CalibrationSource::Measured,
        provenance: None,
        sensitivity_band: None,
    });
    assert!(kernel
        .validate_calibrated_upgrade(&old_bundle, &same_sign, &prefixes)
        .unwrap()
        .is_empty());

    // 3. Old Qualitative with non_monotonic=true + flipped calibrated expression => 0 false positives.
    let mut nm_exempt = old_bundle.clone();
    let nm_expr = "(-0.5[1/day]) * n.a + 2.0[unit_x/day]".to_string();
    nm_exempt.flow_templates[1].rate_expression = nm_expr.clone();
    nm_exempt.flow_templates[1].equation_spec = Some(EquationSpec::Calibrated {
        expr: nm_expr,
        calibration: CalibrationSource::Measured,
        provenance: None,
        sensitivity_band: None,
    });
    assert!(kernel
        .validate_calibrated_upgrade(&old_bundle, &nm_exempt, &prefixes)
        .unwrap()
        .is_empty());

    // 4. Inverted-U calibrated expression `n.a * (1.0 - n.a)` => non-monotonic (Mixed) => 0 false positives.
    let mut inverted_u = old_bundle.clone();
    let u_expr = "0.5[1/unit_x/day] * n.a * (1.0[unit_x] - n.a)".to_string();
    inverted_u.flow_templates[0].rate_expression = u_expr.clone();
    inverted_u.flow_templates[0].equation_spec = Some(EquationSpec::Calibrated {
        expr: u_expr,
        calibration: CalibrationSource::Measured,
        provenance: None,
        sensitivity_band: None,
    });
    assert!(kernel
        .validate_calibrated_upgrade(&old_bundle, &inverted_u, &prefixes)
        .unwrap()
        .is_empty());

    // 5. Non-monotonic Lookup table `curve_u` => 0 false positives.
    let mut lookup_u = old_bundle.clone();
    let lkp_expr = "lookup(curve_u, n.a / 1.0[unit_x]) * 1.0[unit_x/day]".to_string();
    lookup_u.flow_templates[0].rate_expression = lkp_expr.clone();
    lookup_u.flow_templates[0].equation_spec = Some(EquationSpec::Calibrated {
        expr: lkp_expr,
        calibration: CalibrationSource::Measured,
        provenance: None,
        sensitivity_band: None,
    });
    assert!(kernel
        .validate_calibrated_upgrade(&old_bundle, &lookup_u, &prefixes)
        .unwrap()
        .is_empty());
}
