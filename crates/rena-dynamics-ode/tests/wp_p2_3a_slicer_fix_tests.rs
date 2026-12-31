use rena_dynamics_ode::slicer::{analyze_backward_slice, OrphanStockKind};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    ActionSchema, ActorId, AnchorSpec, BoundaryKind, BoundedStockSpec, BranchId, ClockSpec,
    CognitionAssertion, CommittedEvent, ContinuousSnapshot, DimensionsSpec, FlowEndpoint,
    FlowMatch, FlowTemplate, GraphEffect, HeadDigest, MechanismBundle, PrefixMap, StockKey,
    ThresholdState, WorldId, WorldView, XSD_DOUBLE,
};
use std::collections::{BTreeMap, BTreeSet};

struct MockSlicerView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    prefixes: PrefixMap,
    bundle: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for MockSlicerView {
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
        0.0
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.prefixes
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        Some(&self.bundle)
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn entities_of_type(&self, _rdf_type_iri: &str) -> Vec<String> {
        Vec::new()
    }
    fn object_values(&self, _subject_iri: &str, _predicate_iri: &str) -> Vec<Term> {
        Vec::new()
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
    fn continuous_snapshot(&self, _tracked: &[StockKey]) -> ContinuousSnapshot {
        ContinuousSnapshot::default()
    }
}

fn double_quad(s: &str, p: &str, v: &str) -> Quad {
    Quad {
        s: Term::NamedNode(NamedNode::new(s)),
        p: NamedNode::new(p),
        o: Term::Literal(Literal {
            lexical: v.into(),
            datatype: Some(NamedNode::new(XSD_DOUBLE)),
            lang: None,
            dir: None,
        }),
        g: None,
    }
}

fn test_prefixes() -> PrefixMap {
    let mut map = PrefixMap::default();
    map.insert("ex", "urn:test:slicer:");
    map
}

#[test]
fn non_stock_double_triples_in_world_view_do_not_trigger_isolated_orphans() {
    let prefixes = test_prefixes();
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "slicer-no-false-isolated".into(),
        dimensions: DimensionsSpec {
            base: vec!["unit".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "drain".into(),
            description: "Drains active supply".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Depot".into(),
                var: Some("d".into()),
                ..Default::default()
            },
            outflow: Some(FlowEndpoint {
                target: "d".into(),
                stock: "ex:supply".into(),
            }),
            rate_expression: "d.supply * 0.1[1/day]".into(),
            rate_unit: "1/day".into(),
            ..Default::default()
        }],
        anchors: vec![AnchorSpec {
            id: "q_supply".into(),
            kind: "question".into(),
            summary: String::new(),
            focus_entities: Vec::new(),
            target_stock: Some("ex:supply".into()),
            activation_condition: None,
            weight: None,
        }],
        ..Default::default()
    };

    // State contains unrelated numeric metadata predicates (coordinate_x, temperature_hint)
    // not declared anywhere in MechanismBundle -> must NOT be falsely flagged Isolated.
    let view = MockSlicerView {
        world: "w".into(),
        branch: "main".into(),
        head: "h0".into(),
        prefixes,
        bundle: bundle.clone(),
        quads: vec![
            double_quad("urn:test:slicer:d1", "urn:test:slicer:supply", "100.0"),
            double_quad(
                "urn:test:slicer:prop1",
                "urn:test:slicer:coordinate_x",
                "42.5",
            ),
            double_quad(
                "urn:test:slicer:room1",
                "urn:test:slicer:temperature_hint",
                "19.0",
            ),
        ],
    };

    let report = analyze_backward_slice(&bundle, Some(&view), &[]).unwrap();
    assert!(
        report.orphan_stocks.is_empty(),
        "non-stock xsd:double triples must not produce Isolated findings: {:?}",
        report.orphan_stocks
    );
}

#[test]
fn action_preconditions_record_numeric_readers_without_symbolic_equality_pollution() {
    let prefixes = test_prefixes();
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "slicer-precond-readers".into(),
        dimensions: DimensionsSpec {
            base: vec!["mana".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![
            FlowTemplate {
                id: "mana_regen".into(),
                description: "Regens hero mana".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Hero".into(),
                    var: Some("h".into()),
                    ..Default::default()
                },
                inflow: Some(FlowEndpoint {
                    target: "h".into(),
                    stock: "ex:mana".into(),
                }),
                rate_expression: "1.0[mana/day]".into(),
                rate_unit: "mana/day".into(),
                ..Default::default()
            },
            FlowTemplate {
                id: "unreferenced_sink".into(),
                description: "Writes sink stock with no reader and no anchor".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Hero".into(),
                    var: Some("h".into()),
                    ..Default::default()
                },
                inflow: Some(FlowEndpoint {
                    target: "h".into(),
                    stock: "ex:write_only_metric".into(),
                }),
                rate_expression: "1.0[mana/day]".into(),
                rate_unit: "mana/day".into(),
                ..Default::default()
            },
        ],
        action_schemas: vec![ActionSchema {
            id: "CastSpell".into(),
            preconditions: vec!["actor.atLocation == ex:Sanctum && actor.mana >= 10.0".into()],
            effects: vec![GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:mana".into(),
                delta: Some(-10.0),
                delta_param: None,
                delta_factor: None,
            }],
            ..Default::default()
        }],
        stock_boundaries: vec![
            BoundedStockSpec {
                entity_type: "ex:Hero".into(),
                stock: "ex:mana".into(),
                min: Some(0.0),
                max: Some(100.0),
                kind: BoundaryKind::DepletionOrSaturation,
            },
            BoundedStockSpec {
                entity_type: "ex:Hero".into(),
                stock: "ex:declared_unused".into(),
                min: Some(0.0),
                max: Some(10.0),
                kind: BoundaryKind::StrictInvariant,
            },
        ],
        anchors: vec![AnchorSpec {
            id: "q_mana".into(),
            kind: "question".into(),
            summary: String::new(),
            focus_entities: Vec::new(),
            target_stock: Some("ex:mana".into()),
            activation_condition: None,
            weight: None,
        }],
        ..Default::default()
    };

    let view = MockSlicerView {
        world: "w".into(),
        branch: "main".into(),
        head: "h0".into(),
        prefixes,
        bundle: bundle.clone(),
        quads: Vec::new(),
    };
    let report = analyze_backward_slice(&bundle, Some(&view), &[]).unwrap();

    // `atLocation` from `actor.atLocation == ex:Sanctum` must NOT pollute reachable_stocks or orphans.
    assert!(!report.reachable_stocks.contains("atLocation"));
    assert!(report
        .orphan_stocks
        .iter()
        .all(|o| o.stock_key != "atLocation"));

    // `mana` is read via numeric comparison in precondition and anchored -> zero orphan finding.
    assert!(report.reachable_stocks.contains("mana"));
    assert!(report.orphan_stocks.iter().all(|o| o.stock_key != "mana"));

    // Declared unused boundary stock still triggers Isolated, and sink flow triggers WriteOnlySink.
    let by_key: BTreeMap<String, OrphanStockKind> = report
        .orphan_stocks
        .iter()
        .map(|f| (f.stock_key.clone(), f.kind))
        .collect();
    assert_eq!(
        by_key.get("declared_unused"),
        Some(&OrphanStockKind::Isolated)
    );
    assert_eq!(
        by_key.get("write_only_metric"),
        Some(&OrphanStockKind::WriteOnlySink)
    );

    // Explicitly passing `write_only_metric` as an active lease root (extra_roots) clears its orphan status.
    let leased: BTreeSet<String> = ["write_only_metric".to_string()].into_iter().collect();
    let roots: Vec<String> = leased.into_iter().collect();
    let leased_report = analyze_backward_slice(&bundle, Some(&view), &roots).unwrap();
    assert!(leased_report
        .orphan_stocks
        .iter()
        .all(|o| o.stock_key != "write_only_metric"));
}

#[test]
fn t07_t08_jumpstock_no_cross_effect_edge_and_discrete_write_outside_anchor() {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ex", "urn:example:slicer_t07_t08:");

    let dual_jump = ActionSchema {
        id: "DualJump".into(),
        preconditions: vec!["actor.mana >= 5.0".into()],
        effects: vec![
            GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:mana".into(),
                delta: Some(-5.0),
                delta_param: None,
                delta_factor: None,
            },
            GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:orphan_jump".into(),
                delta: Some(3.0),
                delta_param: None,
                delta_factor: None,
            },
        ],
        ..Default::default()
    };
    let set_discrete = ActionSchema {
        id: "SetDiscrete".into(),
        effects: vec![GraphEffect::SetScalar {
            target: "actor".into(),
            stock: "ex:orphan_scalar".into(),
            value: 42.0,
        }],
        ..Default::default()
    };
    // Reads both discrete stocks without mentioning anchored `mana` (`has_r == true`, no Flow).
    let read_discrete = ActionSchema {
        id: "ReadDiscrete".into(),
        preconditions: vec!["actor.orphan_jump >= 0.0 && actor.orphan_scalar >= 0.0".into()],
        ..Default::default()
    };

    let anchored_bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "slicer-t07-t08".into(),
        dimensions: DimensionsSpec {
            base: vec!["mana".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "mana_flow".into(),
            description: "Anchored mana flow".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Hero".into(),
                var: Some("h".into()),
                ..Default::default()
            },
            inflow: Some(FlowEndpoint {
                target: "h".into(),
                stock: "ex:mana".into(),
            }),
            rate_expression: "1.0[mana/day]".into(),
            rate_unit: "mana/day".into(),
            ..Default::default()
        }],
        action_schemas: vec![dual_jump.clone(), set_discrete.clone(), read_discrete],
        anchors: vec![AnchorSpec {
            id: "q_mana".into(),
            kind: "question".into(),
            summary: String::new(),
            focus_entities: Vec::new(),
            target_stock: Some("ex:mana".into()),
            activation_condition: None,
            weight: None,
        }],
        ..Default::default()
    };

    let view = MockSlicerView {
        world: "w".into(),
        branch: "main".into(),
        head: "h0".into(),
        prefixes: prefixes.clone(),
        bundle: anchored_bundle.clone(),
        quads: Vec::new(),
    };
    let report = analyze_backward_slice(&anchored_bundle, Some(&view), &[]).unwrap();

    // T-07: JumpStock(mana) + JumpStock(orphan_jump) on same action must NOT pull orphan_jump into reachable_stocks.
    assert!(report.reachable_stocks.contains("mana"));
    assert!(
        !report.reachable_stocks.contains("orphan_jump"),
        "T-07 regression: JumpStock added a false reader edge pulling orphan_jump into reachable slice"
    );
    assert!(!report.reachable_stocks.contains("orphan_scalar"));

    let by_key: BTreeMap<String, OrphanStockKind> = report
        .orphan_stocks
        .iter()
        .map(|f| (f.stock_key.clone(), f.kind))
        .collect();
    // T-08: discrete-only stocks with has_w && has_r outside anchor slice must trigger OutsideAnchorSlice.
    assert_eq!(
        by_key.get("orphan_jump"),
        Some(&OrphanStockKind::OutsideAnchorSlice),
        "expected JumpStock-written discrete stock to be flagged OutsideAnchorSlice"
    );
    assert_eq!(
        by_key.get("orphan_scalar"),
        Some(&OrphanStockKind::OutsideAnchorSlice),
        "expected SetScalar-written discrete stock to be flagged OutsideAnchorSlice"
    );

    // Unanchored compatibility: JumpStock still populates all_readers so unanchored mode does not emit false WriteOnlySink.
    let unanchored = MechanismBundle {
        action_schemas: vec![dual_jump, set_discrete],
        anchors: Vec::new(),
        ..anchored_bundle
    };
    let unanchored_view = MockSlicerView {
        prefixes,
        bundle: unanchored.clone(),
        ..view
    };
    let unanchored_report =
        analyze_backward_slice(&unanchored, Some(&unanchored_view), &[]).unwrap();
    let u_keys: BTreeMap<String, OrphanStockKind> = unanchored_report
        .orphan_stocks
        .iter()
        .map(|f| (f.stock_key.clone(), f.kind))
        .collect();
    assert!(
        !u_keys.contains_key("orphan_jump"),
        "JumpStock must keep all_readers unanchored compat (not WriteOnlySink)"
    );
    assert_eq!(
        u_keys.get("orphan_scalar"),
        Some(&OrphanStockKind::WriteOnlySink)
    );
}
