use rena_world_planner::{MultiActorTurnSpec, TurnActionOption, TurnActorSpec};
use rena_world_spi::{
    ActionArgValue, ActionParamSpec, ActionSchema, ClockSpec, DimensionsSpec, FlowEndpoint,
    FlowMatch, FlowTemplate, GraphEffect, MechanismBundle,
};
use std::collections::BTreeMap;

/// Exact variant specification mirroring `tests/fixtures/rule-horror-v1/generalization.mjs`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ArchiveVariantSpec {
    pub id: String,
    pub label: String,
    pub backlog: f64,
    pub alarm: f64,
    pub lin_fatigue: f64,
    pub qiao_fatigue: f64,
    pub lin_clue: f64,
    pub qiao_clue: f64,
    pub tire: f64,
    pub recovery: f64,
    pub delivery_alarm: f64,
    pub certification_alarm: Option<f64>,
    pub delivery_actor: Option<String>,
    pub clerk_only: bool,
    pub clerk_present: f64,
    pub deadline: usize,
}

impl ArchiveVariantSpec {
    fn base(id: &str, label: &str) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            backlog: 5.0,
            alarm: 1.0,
            lin_fatigue: 0.0,
            qiao_fatigue: 0.0,
            lin_clue: 1.0,
            qiao_clue: 0.0,
            tire: 0.4,
            recovery: 0.8,
            delivery_alarm: 3.0,
            certification_alarm: None,
            delivery_actor: None,
            clerk_only: false,
            clerk_present: 0.0,
            deadline: 7,
        }
    }
}

/// Returns the 7 canonical Midnight Archive generalization variants (`V01`..`V07`).
pub fn archive_variants_v1() -> Vec<ArchiveVariantSpec> {
    vec![
        ArchiveVariantSpec {
            backlog: 9.0,
            alarm: 1.0,
            deadline: 7,
            ..ArchiveVariantSpec::base("V01", "积压增多")
        },
        ArchiveVariantSpec {
            backlog: 4.0,
            alarm: 4.4,
            deadline: 6,
            delivery_alarm: 2.0,
            ..ArchiveVariantSpec::base("V02", "低语高且交付阈值收紧")
        },
        ArchiveVariantSpec {
            backlog: 6.0,
            alarm: 1.0,
            lin_fatigue: 3.0,
            tire: 0.55,
            recovery: 1.2,
            deadline: 7,
            ..ArchiveVariantSpec::base("V03", "林墨疲惫，疲劳增长和恢复加快")
        },
        ArchiveVariantSpec {
            backlog: 5.5,
            alarm: 1.0,
            lin_clue: 0.0,
            qiao_clue: 1.0,
            deadline: 6,
            ..ArchiveVariantSpec::base("V04", "交接观察属于乔")
        },
        ArchiveVariantSpec {
            backlog: 5.0,
            alarm: 1.4,
            delivery_actor: Some("qiao".into()),
            deadline: 5,
            ..ArchiveVariantSpec::base("V05", "只有乔可交付")
        },
        ArchiveVariantSpec {
            backlog: 6.8,
            alarm: 2.0,
            certification_alarm: Some(1.1),
            deadline: 7,
            ..ArchiveVariantSpec::base("V06", "签章时也须安静")
        },
        ArchiveVariantSpec {
            backlog: 2.5,
            alarm: 0.7,
            clerk_only: true,
            deadline: 5,
            ..ArchiveVariantSpec::base("V07", "副章许可撤销")
        },
    ]
}

/// Renders native RDF Turtle representation of a Midnight Archive variant.
pub fn build_archive_turtle(v: &ArchiveVariantSpec) -> Vec<u8> {
    let lin_can_deliv = if v.delivery_actor.as_deref().is_none_or(|a| a == "lin") {
        1.0
    } else {
        0.0
    };
    let qiao_can_deliv = if v.delivery_actor.as_deref().is_none_or(|a| a == "qiao") {
        1.0
    } else {
        0.0
    };
    let clerk_only_val = if v.clerk_only { 1.0 } else { 0.0 };

    format!(
        r#"@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ar: <urn:rena:benchmark:archive:{id}:> .

ar:queue a ar:Queue ;
    ar:backlog "{backlog}"^^xsd:double ;
    ar:whispers ar:whispers ;
    ar:lin ar:lin ;
    ar:qiao ar:qiao ;
    ar:clerk ar:clerk .

ar:whispers a ar:Whispers ;
    ar:alarm "{alarm}"^^xsd:double ;
    ar:queue ar:queue ;
    ar:lin ar:lin ;
    ar:qiao ar:qiao .

ar:lin a ar:Archivist ;
    ar:fatigue "{lin_fatigue}"^^xsd:double ;
    ar:clue "{lin_clue}"^^xsd:double ;
    ar:tire "{tire}"^^xsd:double ;
    ar:recovery "{recovery}"^^xsd:double ;
    ar:can_deliver "{lin_can_deliv}"^^xsd:double ;
    ar:is_rest "1.0"^^xsd:double ;
    ar:is_process "0.0"^^xsd:double ;
    ar:is_quiet "0.0"^^xsd:double ;
    ar:is_certify "0.0"^^xsd:double ;
    ar:is_deliver "0.0"^^xsd:double .

ar:qiao a ar:Archivist ;
    ar:fatigue "{qiao_fatigue}"^^xsd:double ;
    ar:clue "{qiao_clue}"^^xsd:double ;
    ar:tire "{tire}"^^xsd:double ;
    ar:recovery "{recovery}"^^xsd:double ;
    ar:can_deliver "{qiao_can_deliv}"^^xsd:double ;
    ar:is_rest "1.0"^^xsd:double ;
    ar:is_process "0.0"^^xsd:double ;
    ar:is_quiet "0.0"^^xsd:double ;
    ar:is_certify "0.0"^^xsd:double ;
    ar:is_deliver "0.0"^^xsd:double .

ar:manifest a ar:Manifest ;
    ar:sealed "0.0"^^xsd:double ;
    ar:delivered "0.0"^^xsd:double ;
    ar:lin ar:lin ;
    ar:qiao ar:qiao ;
    ar:clerk ar:clerk .

ar:clerk a ar:Clerk ;
    ar:present "{clerk_present}"^^xsd:double ;
    ar:clerkOnly "{clerk_only_val}"^^xsd:double .
"#,
        id = v.id,
        backlog = v.backlog,
        alarm = v.alarm,
        lin_fatigue = v.lin_fatigue,
        qiao_fatigue = v.qiao_fatigue,
        lin_clue = v.lin_clue,
        qiao_clue = v.qiao_clue,
        tire = v.tire,
        recovery = v.recovery,
        lin_can_deliv = lin_can_deliv,
        qiao_can_deliv = qiao_can_deliv,
        clerk_present = v.clerk_present,
        clerk_only_val = clerk_only_val,
    )
    .into_bytes()
}

/// Builds ON-HDS `MechanismBundle` directly implementing `generalization.mjs` equations & guards.
pub fn build_archive_mechanisms(v: &ArchiveVariantSpec) -> MechanismBundle {
    let property_units = [
        "backlog",
        "alarm",
        "fatigue",
        "clue",
        "tire",
        "recovery",
        "can_deliver",
        "is_rest",
        "is_process",
        "is_quiet",
        "is_certify",
        "is_deliver",
        "sealed",
        "delivered",
        "present",
        "clerkOnly",
    ]
    .into_iter()
    .map(|p| (p.to_string(), "1".to_string()))
    .collect();

    let mut certify_pre = vec![
        "manifest.sealed < 0.5".to_string(),
        "clerk.present + (1.0 - clerk.clerkOnly) * actor.clue >= 0.999999999".to_string(),
    ];
    if let Some(max_a) = v.certification_alarm {
        certify_pre.push(format!("whispers.alarm <= {max_a}"));
    }

    let deliver_pre = vec![
        "manifest.sealed >= 0.999999999".to_string(),
        "queue.backlog <= 3.0".to_string(),
        format!("whispers.alarm <= {}", v.delivery_alarm),
        "actor.can_deliver >= 0.5".to_string(),
    ];

    let actor_params = vec![ActionParamSpec::new("actor", "ar:Archivist")];
    let certify_params = vec![
        ActionParamSpec::new("actor", "ar:Archivist"),
        ActionParamSpec::new("manifest", "ar:Manifest"),
        ActionParamSpec::new("clerk", "ar:Clerk"),
        ActionParamSpec::new("whispers", "ar:Whispers"),
    ];
    let deliver_params = vec![
        ActionParamSpec::new("actor", "ar:Archivist"),
        ActionParamSpec::new("manifest", "ar:Manifest"),
        ActionParamSpec::new("queue", "ar:Queue"),
        ActionParamSpec::new("whispers", "ar:Whispers"),
    ];

    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: format!("archive-variants-{}", v.id),
        dimensions: DimensionsSpec {
            base: vec!["min".into()],
            conversions: Vec::new(),
            property_units,
        },
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.1,
            horizon_days: v.deadline as f64,
        },
        flow_templates: vec![
            FlowTemplate {
                id: "QueueArrival".into(),
                description: "New backlog rate = 0.8 + 0.2 * alarm".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Queue".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([("w".into(), "?q -> ar:whispers".into())]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(0.8 + 0.2 * w.alarm) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: None,
                inflow: Some(FlowEndpoint {
                    target: "q".into(),
                    stock: "ar:backlog".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "QueueProcessing".into(),
                description: "Processors and clerk clear backlog with alarm & fatigue damping".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Queue".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([
                        ("w".into(), "?q -> ar:whispers".into()),
                        ("lin".into(), "?q -> ar:lin".into()),
                        ("qiao".into(), "?q -> ar:qiao".into()),
                        ("ck".into(), "?q -> ar:clerk".into()),
                    ]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(3.0 * lin.is_process / (1.0 + 0.3 * lin.fatigue) + 3.0 * qiao.is_process / (1.0 + 0.3 * qiao.fatigue) + 1.5 * ck.present) * q.backlog / (q.backlog + 1.0) / (1.0 + 0.2 * w.alarm) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: Some(FlowEndpoint {
                    target: "q".into(),
                    stock: "ar:backlog".into(),
                }),
                inflow: None,
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "WhispersAgitation".into(),
                description: "Backlog, processing & certification raise whispers".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Whispers".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([
                        ("q".into(), "?w -> ar:queue".into()),
                        ("lin".into(), "?w -> ar:lin".into()),
                        ("qiao".into(), "?w -> ar:qiao".into()),
                    ]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(0.22 * q.backlog + 0.25 * (lin.is_process + qiao.is_process) + 0.4 * (lin.is_certify + qiao.is_certify)) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: None,
                inflow: Some(FlowEndpoint {
                    target: "w".into(),
                    stock: "ar:alarm".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "WhispersCalming".into(),
                description: "Natural decay + quiet actions dampen whispers".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Whispers".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([
                        ("lin".into(), "?w -> ar:lin".into()),
                        ("qiao".into(), "?w -> ar:qiao".into()),
                    ]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(0.4 + 0.7 * (lin.is_quiet + qiao.is_quiet)) * w.alarm * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: Some(FlowEndpoint {
                    target: "w".into(),
                    stock: "ar:alarm".into(),
                }),
                inflow: None,
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "ArchivistTire".into(),
                description: "Non-rest work accumulates fatigue".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Archivist".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::new(),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "archivist.tire * (1.0 - archivist.is_rest) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: None,
                inflow: Some(FlowEndpoint {
                    target: "archivist".into(),
                    stock: "ar:fatigue".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "ArchivistRecover".into(),
                description: "Rest decays own fatigue proportionally".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Archivist".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::new(),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "archivist.recovery * archivist.is_rest * archivist.fatigue * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: Some(FlowEndpoint {
                    target: "archivist".into(),
                    stock: "ar:fatigue".into(),
                }),
                inflow: None,
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "ManifestSeal".into(),
                description: "Certify increments sealed by 1 per min".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Manifest".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([
                        ("lin".into(), "?m -> ar:lin".into()),
                        ("qiao".into(), "?m -> ar:qiao".into()),
                    ]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(lin.is_certify + qiao.is_certify) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: None,
                inflow: Some(FlowEndpoint {
                    target: "m".into(),
                    stock: "ar:sealed".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "ManifestDeliver".into(),
                description: "Deliver increments delivered by 1 per min".into(),
                match_spec: FlowMatch {
                    entity_type: "ar:Manifest".into(),
                    var: None,
                    required_status: None,
                    bindings: BTreeMap::from([
                        ("lin".into(), "?m -> ar:lin".into()),
                        ("qiao".into(), "?m -> ar:qiao".into()),
                    ]),
                    ..FlowMatch::default()
                },
                active_when: None,
                rate_expression: "(lin.is_deliver + qiao.is_deliver) * 1.0[1/min]".into(),
                rate_unit: "1/min".into(),
                outflow: None,
                inflow: Some(FlowEndpoint {
                    target: "m".into(),
                    stock: "ar:delivered".into(),
                }),
                ..FlowTemplate::default()
            },
        ],
        threshold_rules: Vec::new(),
        action_schemas: vec![
            verb_schema("archive_rest", actor_params.clone(), vec![], "is_rest"),
            verb_schema("archive_process", actor_params.clone(), vec![], "is_process"),
            verb_schema("archive_quiet", actor_params, vec![], "is_quiet"),
            verb_schema("archive_certify", certify_params, certify_pre, "is_certify"),
            verb_schema("archive_deliver", deliver_params, deliver_pre, "is_deliver"),
        ],
        ..MechanismBundle::default()
    }
}

/// Builds a `MultiActorTurnSpec` for `BeamHybridPlanner` on the given archive variant.
pub fn archive_turn_spec(v: &ArchiveVariantSpec) -> MultiActorTurnSpec {
    let common = BTreeMap::from([
        (
            "manifest".into(),
            ActionArgValue::Symbol("ar:manifest".into()),
        ),
        ("clerk".into(), ActionArgValue::Symbol("ar:clerk".into())),
        ("queue".into(), ActionArgValue::Symbol("ar:queue".into())),
        (
            "whispers".into(),
            ActionArgValue::Symbol("ar:whispers".into()),
        ),
    ]);
    let actor_options = |actor_iri: &str| {
        [
            ("R", "archive_rest"),
            ("P", "archive_process"),
            ("Q", "archive_quiet"),
            ("C", "archive_certify"),
            ("D", "archive_deliver"),
        ]
        .into_iter()
        .map(|(label, schema_id)| {
            let mut args = common.clone();
            args.insert("actor".into(), ActionArgValue::Symbol(actor_iri.into()));
            TurnActionOption {
                label: label.into(),
                schema_id: schema_id.into(),
                args,
            }
        })
        .collect::<Vec<_>>()
    };

    MultiActorTurnSpec {
        actors: vec![
            TurnActorSpec {
                actor_iri: "ar:lin".into(),
                options: actor_options("ar:lin"),
            },
            TurnActorSpec {
                actor_iri: "ar:qiao".into(),
                options: actor_options("ar:qiao"),
            },
        ],
        exclusive_schemas: vec!["archive_certify".into(), "archive_deliver".into()],
        phase_unlock_stock: Some(".sealed".into()),
        guard_focus_pre_unlock: vec!["archive_certify".into(), "archive_deliver".into()],
        guard_focus_post_unlock: vec!["archive_deliver".into()],
        secondary_cost_props: vec![".fatigue".into()],
        tertiary_alarm_key: Some("ar:whispers.alarm".into()),
        goal_expr: "ar:manifest.delivered >= 0.999999999".into(),
        step_duration: 1.0,
        max_turns: v.deadline,
        max_solutions: 3,
    }
}

fn verb_schema(
    id: &str,
    parameters: Vec<ActionParamSpec>,
    preconditions: Vec<String>,
    active_flag: &str,
) -> ActionSchema {
    let flags = [
        "is_rest",
        "is_process",
        "is_quiet",
        "is_certify",
        "is_deliver",
    ];
    let effects = flags
        .into_iter()
        .map(|f| GraphEffect::SetScalar {
            target: "actor".into(),
            stock: format!("ar:{f}"),
            value: if f == active_flag { 1.0 } else { 0.0 },
        })
        .collect();
    ActionSchema {
        id: id.into(),
        parameters,
        preconditions,
        effects,
        ..ActionSchema::default()
    }
}
