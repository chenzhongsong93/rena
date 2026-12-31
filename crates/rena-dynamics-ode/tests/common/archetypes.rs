use rena_world_spi::{
    ActionParamSpec, ActionSchema, AnchorSpec, AuxFormula, BoundaryKind, BoundedStockSpec,
    CalibrationSource, ClockSpec, CrossingDirection, DelayMagnitude, DimensionsSpec, EquationSpec,
    EventVisibility, FlowEndpoint, FlowMatch, FlowTemplate, GraphEffect, MechanismBundle, Polarity,
    QualitativeDriver, ThresholdRule,
};
use std::collections::BTreeMap;

pub const PSYCH_NS: &str = "https://rena.dev/psych#";

fn unit_dims(keys: &[&str]) -> DimensionsSpec {
    let property_units = keys.iter().map(|k| ((*k).into(), "1".into())).collect();
    DimensionsSpec {
        base: vec!["day".into()],
        conversions: Vec::new(),
        property_units,
    }
}

fn cal_spec(expr: &str, prov: &str, lo: f64, hi: f64) -> Option<EquationSpec> {
    Some(EquationSpec::Calibrated {
        expr: expr.into(),
        calibration: CalibrationSource::ArchetypeDefault,
        provenance: Some(prov.into()),
        sensitivity_band: Some((lo, hi)),
    })
}

fn unit_bound(entity_type: &str, stock: &str) -> BoundedStockSpec {
    BoundedStockSpec {
        entity_type: entity_type.into(),
        stock: stock.into(),
        min: Some(0.0),
        max: Some(1.0),
        kind: BoundaryKind::DepletionOrSaturation,
    }
}

fn aux_cal(id: &str, ty: &str, expr: &str, prov: &str, band: (f64, f64)) -> AuxFormula {
    AuxFormula {
        id: id.into(),
        match_type: Some(ty.into()),
        var: Some("self".into()),
        bindings: BTreeMap::new(),
        expression: expr.into(),
        unit: Some("1/day".into()),
        equation_spec: cal_spec(expr, prov, band.0, band.1),
    }
}

fn flow_tpl(
    id: &str,
    desc: &str,
    ty: &str,
    rate: &str,
    out_s: Option<&str>,
    in_s: Option<&str>,
    spec: Option<EquationSpec>,
) -> FlowTemplate {
    let ep = |s: &str| FlowEndpoint {
        target: "self".into(),
        stock: s.into(),
    };
    FlowTemplate {
        id: id.into(),
        description: desc.into(),
        match_spec: FlowMatch {
            entity_type: ty.into(),
            var: Some("self".into()),
            ..FlowMatch::default()
        },
        active_when: None,
        rate_expression: rate.into(),
        rate_unit: "1/day".into(),
        outflow: out_s.map(ep),
        inflow: in_s.map(ep),
        equation_spec: spec,
    }
}

/// First novel-driven psychological archetype: suspicion-concealment reinforcing spiral (`R` loop with delay).
pub fn suspicion_escalation_archetype() -> MechanismBundle {
    let prov = "archetype:psych-escalation-v1";
    let e_mask = "0.15[1/day] * exp(0.4 * max(0.0, self.concealment))";
    let e_buf = "0.06[1/day] * delay1(max(0.0, self.trust), 2.0)";
    let r_susp = "max(0.0[1/day], aux.mask_drive * (1.0 - self.trust) + 0.08[1/day] * self.suspicion - aux.trust_buffer)";
    let r_conc = "0.25[1/day] * max(0.0, self.suspicion) * (1.0 - self.concealment)";
    let r_trus = "0.18[1/day] * max(0.0, self.suspicion) * max(0.0, self.trust)";
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "psych-suspicion-escalation-v1".into(),
        dimensions: unit_dims(&["ps:suspicion", "ps:concealment", "ps:trust"]),
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.1,
            horizon_days: 12.0,
        },
        aux_formulas: vec![
            aux_cal("mask_drive", "ps:Agent", e_mask, prov, (0.10, 0.22)),
            aux_cal("trust_buffer", "ps:Agent", e_buf, prov, (0.04, 0.10)),
        ],
        flow_templates: vec![
            flow_tpl(
                "suspicion_growth",
                "Concealment drives suspicion up while delayed trust dampens it",
                "ps:Agent",
                r_susp,
                None,
                Some("ps:suspicion"),
                cal_spec(r_susp, prov, 0.05, 0.15),
            ),
            flow_tpl(
                "concealment_rise",
                "Rising suspicion incentivizes reciprocal concealment",
                "ps:Agent",
                r_conc,
                None,
                Some("ps:concealment"),
                cal_spec(r_conc, prov, 0.15, 0.35),
            ),
            flow_tpl(
                "trust_erosion",
                "High suspicion drains interpersonal trust",
                "ps:Agent",
                r_trus,
                Some("ps:trust"),
                None,
                cal_spec(r_trus, prov, 0.10, 0.25),
            ),
        ],
        threshold_rules: vec![ThresholdRule {
            id: "betrayal_rupture".into(),
            match_type: "ps:Agent".into(),
            condition: "self.suspicion >= 0.65".into(),
            direction: CrossingDirection::UpInclusive,
            emit_event: "ps:BetrayalTriggered".into(),
            graph_effects: vec![GraphEffect::SetProperty {
                target: "self".into(),
                predicate: "ps:relationPhase".into(),
                value: "ps:Ruptured".into(),
            }],
        }],
        action_schemas: vec![ActionSchema {
            id: "confide_secret".into(),
            parameters: vec![ActionParamSpec::new("actor", "ps:Agent")],
            preconditions: vec![],
            effects: vec![GraphEffect::SetProperty {
                target: "actor".into(),
                predicate: "ps:relationPhase".into(),
                value: "ps:Reconciled".into(),
            }],
            visibility: EventVisibility::PublicByExposure,
        }],
        lookup_tables: Vec::new(),
        delay_chains: Vec::new(),
        stock_boundaries: vec![
            unit_bound("ps:Agent", "ps:suspicion"),
            unit_bound("ps:Agent", "ps:concealment"),
            unit_bound("ps:Agent", "ps:trust"),
        ],
        anchors: vec![
            AnchorSpec {
                id: "q_betrayal".into(),
                kind: "question".into(),
                summary: "Will mutual suspicion trigger betrayal rupture?".into(),
                focus_entities: vec!["ps:Agent".into()],
                target_stock: Some("ps:suspicion".into()),
                activation_condition: Some("self.suspicion >= 0.65".into()),
                weight: Some(1.0),
            },
            AnchorSpec {
                id: "seed_burnt_letter".into(),
                kind: "dormant_seed".into(),
                summary: "Unopened confession letter preserved for Act III".into(),
                focus_entities: Vec::new(),
                target_stock: Some("ps:latent_letter_leverage".into()),
                activation_condition: None,
                weight: Some(0.5),
            },
        ],
        ..MechanismBundle::default()
    }
}

/// Second novel-driven psychological archetype: obsession burn & delayed coping (`B` loop with delay3 + ln/sqrt/pow).
pub fn stress_resilience_archetype() -> MechanismBundle {
    let prov = "archetype:psych-resilience-v1";
    let e_coping = "0.25[1/day] * sqrt(max(0.01, delay3(max(0.0, self.obsession), 3.0)))";
    let r_relief = "aux.delayed_coping * max(0.1, ln(1.0 + max(0.0, self.resilience))) + 0.05[1/day] * pow(max(0.0, self.obsession), 2.0)";
    let r_drain = "0.22[1/day] * max(0.0, self.obsession) * max(0.0, self.resilience)";
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "psych-stress-resilience-v1".into(),
        dimensions: unit_dims(&["ps:obsession", "ps:resilience"]),
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.1,
            horizon_days: 10.0,
        },
        aux_formulas: vec![aux_cal(
            "delayed_coping",
            "ps:Character",
            e_coping,
            prov,
            (0.15, 0.35),
        )],
        flow_templates: vec![
            flow_tpl(
                "obsession_relief",
                "Delayed cognitive coping drains obsession nonlinearly",
                "ps:Character",
                r_relief,
                Some("ps:obsession"),
                None,
                cal_spec(r_relief, prov, 0.10, 0.40),
            ),
            flow_tpl(
                "resilience_drain",
                "Sustained obsession wears down psychological resilience",
                "ps:Character",
                r_drain,
                Some("ps:resilience"),
                None,
                None,
            ),
        ],
        threshold_rules: vec![ThresholdRule {
            id: "breakdown_threshold".into(),
            match_type: "ps:Character".into(),
            condition: "self.resilience <= 0.25".into(),
            direction: CrossingDirection::DownInclusive,
            emit_event: "ps:BreakdownTriggered".into(),
            graph_effects: vec![GraphEffect::SetProperty {
                target: "self".into(),
                predicate: "ps:statePhase".into(),
                value: "ps:Exhausted".into(),
            }],
        }],
        action_schemas: Vec::new(),
        lookup_tables: Vec::new(),
        delay_chains: Vec::new(),
        stock_boundaries: vec![
            unit_bound("ps:Character", "ps:obsession"),
            unit_bound("ps:Character", "ps:resilience"),
        ],
        anchors: vec![AnchorSpec {
            id: "attr_resilience".into(),
            kind: "attractor".into(),
            summary: "Track coping delay and collapse threshold".into(),
            focus_entities: vec!["ps:Character".into()],
            target_stock: Some("ps:resilience".into()),
            activation_condition: None,
            weight: Some(1.0),
        }],
        ..MechanismBundle::default()
    }
}

/// Qualitative Yerkes-Dodson inverted-U bundle (allowed in `st:*` derivation, rejected by P0-P1 RK4).
pub fn yerkes_dodson_qualitative_archetype() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "psych-yerkes-dodson-qual-v1".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        aux_formulas: vec![AuxFormula {
            id: "clarity".into(),
            match_type: Some("ps:Agent".into()),
            var: Some("self".into()),
            bindings: BTreeMap::new(),
            expression: String::new(),
            unit: None,
            equation_spec: Some(EquationSpec::Qualitative {
                drivers: vec![QualitativeDriver {
                    target: "ps:arousal".into(),
                    polarity: Polarity::Pos,
                    confidence: Some(0.82),
                    revealed_at: Some("ch2:s1".into()),
                }],
                delay_mag: DelayMagnitude::SignificantDelay,
                non_monotonic: true,
            }),
        }],
        flow_templates: vec![flow_tpl(
            "arousal_feedback",
            "Qualitative composure loop",
            "ps:Agent",
            "",
            None,
            Some("ps:arousal"),
            Some(EquationSpec::Qualitative {
                drivers: vec![QualitativeDriver {
                    target: "aux.clarity".into(),
                    polarity: Polarity::Neg,
                    confidence: Some(0.75),
                    revealed_at: None,
                }],
                delay_mag: DelayMagnitude::MinorDelay,
                non_monotonic: false,
            }),
        )],
        threshold_rules: Vec::new(),
        action_schemas: Vec::new(),
        lookup_tables: Vec::new(),
        delay_chains: Vec::new(),
        stock_boundaries: Vec::new(),
        anchors: Vec::new(),
        ..MechanismBundle::default()
    }
}
