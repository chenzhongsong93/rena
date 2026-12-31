use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_spi::{
    ActionArgValue, ActionGrounder, ActionInvocation, ActionParamSpec, ActionSchema, ActorId,
    BranchId, ClockSpec, CognitionAssertion, CommittedEvent, ContinuousSnapshot, DimensionsSpec,
    EpistemicEngine, EpistemicKind, GraphEffect, HeadDigest, MechanismBundle, NumericDomainSpec,
    PrefixMap, SpiError, StockKey, ThresholdState, Truth4, WorldDelta, WorldId, WorldView,
    COG_ASSERTION, COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_TRUTH, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

struct TestView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    state_quads: Vec<Quad>,
    cognition: BTreeMap<String, Vec<CognitionAssertion>>,
}

impl TestView {
    fn from_ttl(ttl: &str, bundle: MechanismBundle) -> Self {
        let mut prefixes = PrefixMap::with_standard_defaults();
        prefixes.insert("gd", "urn:rena:benchmark:guandu:");
        let raw_quads: Vec<Quad> = TurtleParser
            .parse(ttl.as_bytes())
            .map(|r| r.unwrap())
            .collect();

        let term_s = |t: &Term| match t {
            Term::NamedNode(n) => n.0.clone(),
            Term::BlankNode(b) => format!("_:{b}"),
            Term::Literal(l) => l.lexical.clone(),
            Term::Triple(x) => format!("{x:?}"),
        };

        let mut assertion_subjs = BTreeSet::new();
        for q in &raw_quads {
            if q.p.0 == RDF_TYPE && term_s(&q.o) == COG_ASSERTION {
                assertion_subjs.insert(term_s(&q.s));
            }
        }
        let mut state_quads = Vec::new();
        let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for q in raw_quads {
            let sid = term_s(&q.s);
            if assertion_subjs.contains(&sid) {
                grouped.entry(sid).or_default().push((q.p.0, term_s(&q.o)));
            } else {
                state_quads.push(q);
            }
        }
        let mut cognition: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
        for (subj, props) in grouped {
            let mut holder = None;
            let mut kind = EpistemicKind::Belief;
            let mut claim = None;
            let mut truth = None;
            for (p, o) in props {
                if p == COG_HOLDER {
                    holder = Some(o);
                } else if p == COG_KIND {
                    kind = EpistemicKind::parse_kind(&o).unwrap();
                } else if p == COG_CLAIM_PRED {
                    claim = Some(o);
                } else if p == COG_TRUTH {
                    truth = Some(Truth4::from_code(&o).unwrap());
                }
            }
            let h = holder.unwrap();
            cognition
                .entry(h.clone())
                .or_default()
                .push(CognitionAssertion {
                    id: subj,
                    holder: h,
                    kind,
                    claim: claim.unwrap(),
                    truth: truth.unwrap(),
                    source: None,
                    timestamp_key: None,
                });
        }
        Self {
            world: "w".into(),
            branch: "main".into(),
            head: "h0".into(),
            time: 0.0,
            prefixes,
            mechanisms: bundle,
            state_quads,
            cognition,
        }
    }

    fn apply_delta(&mut self, d: &WorldDelta) {
        for q in &d.quad_deletes {
            self.state_quads.retain(|x| x != q);
        }
        for q in &d.quad_inserts {
            self.state_quads.push(q.clone());
        }
        for a in &d.cognition_adds {
            self.cognition
                .entry(a.holder.clone())
                .or_default()
                .push(a.clone());
        }
    }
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
        self.state_quads.clone()
    }
    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let want = self.prefixes.expand(rdf_type_iri);
        self.state_quads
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
        self.state_quads
            .iter()
            .filter(|q| {
                matches!(&q.s, Term::NamedNode(n) if n.0 == s) && q.p == NamedNode::new(p.clone())
            })
            .map(|q| q.o.clone())
            .collect()
    }
    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        self.cognition
            .get(&self.prefixes.expand(actor))
            .cloned()
            .unwrap_or_default()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        vec![]
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        BTreeMap::new()
    }
    fn continuous_snapshot(&self, _tracked: &[StockKey]) -> ContinuousSnapshot {
        ContinuousSnapshot::default()
    }
}

#[test]
fn non_interference_and_epistemic_unlock_on_guandu_oracle() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bench = root.join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1");
    let ttl_true = std::fs::read_to_string(bench.join("world.ttl")).unwrap();
    let ttl_false = ttl_true.replacen("cog:worldTruth \"T\"", "cog:worldTruth \"F\"", 1);
    assert_ne!(ttl_true, ttl_false);

    let bundle: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(bench.join("mechanisms.json")).unwrap())
            .unwrap();

    let mut vt_world = TestView::from_ttl(&ttl_true, bundle.clone());
    let vf_world = TestView::from_ttl(&ttl_false, bundle.clone());
    let epi = DefaultEpistemicEngine;
    let grounder = DefaultActionGrounder;

    for actor in ["gd:CaoCao", "gd:CaoFaction"] {
        let vt = epi.project_view(&vt_world, &actor.into()).unwrap();
        let vf = epi.project_view(&vf_world, &actor.into()).unwrap();
        assert_eq!(
            serde_json::to_string(&vt).unwrap(),
            serde_json::to_string(&vf).unwrap()
        );
        let gt = grounder
            .ground_actions(&vt, &bundle.action_schemas)
            .unwrap();
        let gf = grounder
            .ground_actions(&vf, &bundle.action_schemas)
            .unwrap();
        assert_eq!(
            serde_json::to_string(&gt).unwrap(),
            serde_json::to_string(&gf).unwrap()
        );
        assert!(!gt.iter().any(|g| g.schema_id == "RaidDepot"));
    }

    let cao_faction_view = epi
        .project_view(&vt_world, &"gd:CaoFaction".into())
        .unwrap();
    let raid_args = BTreeMap::from([
        (
            "actor".into(),
            ActionArgValue::Symbol("gd:CaoFaction".into()),
        ),
        (
            "depot".into(),
            ActionArgValue::Symbol("gd:WuchaoDepot".into()),
        ),
        ("strike_force".into(), ActionArgValue::Number(5000.0)),
    ]);
    let blocked = grounder
        .apply_action(
            &cao_faction_view,
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: raid_args.clone(),
            },
            &bundle.action_schemas,
        )
        .unwrap_err();
    assert!(matches!(blocked, SpiError::PreconditionFailed(_)));

    let xuyou_view = epi.project_view(&vt_world, &"gd:XuYou".into()).unwrap();
    let intel_delta = grounder
        .apply_action(
            &xuyou_view,
            &ActionInvocation {
                schema_id: "DeliverIntel".into(),
                actor: "gd:XuYou".into(),
                args: BTreeMap::from([
                    ("sender".into(), ActionArgValue::Symbol("gd:XuYou".into())),
                    (
                        "recipient".into(),
                        ActionArgValue::Symbol("gd:CaoCao".into()),
                    ),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol("gd:Claim_WuchaoWeaklyGuarded".into()),
                    ),
                    ("asserted_truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            &bundle.action_schemas,
        )
        .unwrap();
    vt_world.apply_delta(&intel_delta);

    let unlocked_view = epi
        .project_view(&vt_world, &"gd:CaoFaction".into())
        .unwrap();
    assert_eq!(
        unlocked_view
            .claim_truths
            .get("urn:rena:benchmark:guandu:Claim_WuchaoWeaklyGuarded"),
        Some(&Truth4::True)
    );
    assert!(grounder
        .apply_action(
            &unlocked_view,
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: raid_args,
            },
            &bundle.action_schemas,
        )
        .is_ok());

    // Conflicting contradictory report flips Belnap verdict to Conflict and blocks == T preconditions.
    vt_world.apply_delta(&WorldDelta {
        cognition_adds: vec![CognitionAssertion {
            id: "urn:rena:cognition:contradict".into(),
            holder: "urn:rena:benchmark:guandu:CaoCao".into(),
            kind: EpistemicKind::Report,
            claim: "urn:rena:benchmark:guandu:Claim_WuchaoWeaklyGuarded".into(),
            truth: Truth4::False,
            source: None,
            timestamp_key: None,
        }],
        ..Default::default()
    });
    let conflict_view = epi
        .project_view(&vt_world, &"gd:CaoFaction".into())
        .unwrap();
    assert_eq!(
        conflict_view
            .claim_truths
            .get("urn:rena:benchmark:guandu:Claim_WuchaoWeaklyGuarded"),
        Some(&Truth4::Conflict)
    );
}

#[test]
fn grounds_numeric_domains_without_5000_evaluates_field_guards_and_detects_clue_conflict() {
    let ttl = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix nv: <urn:rena:narrative:demo:> .
@prefix cog: <urn:rena:cognition:> .

nv:Detective a nv:Actor ;
    nv:atLocation nv:Foyer ;
    nv:gold "80.0"^^xsd:double .

nv:Butler a nv:Actor ;
    nv:atLocation nv:Foyer .

nv:Foyer a nv:Location .
nv:Vault a nv:Location .

nv:VaultDoor a nv:Door ;
    nv:fromLocation nv:Foyer ;
    nv:toLocation nv:Vault ;
    nv:status nv:Unlocked .

nv:ForgedAlibi a nv:Clue, cog:Claim ;
    nv:atLocation nv:Foyer ;
    nv:discoverableTruth "F" ;
    cog:worldTruth "T" .
"#;

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "epistemic-generic-test".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.5,
            horizon_days: 10.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![
            ActionSchema {
                id: "PayBribe".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "nv:Actor"),
                    ActionParamSpec::new("recipient", "nv:Actor"),
                    ActionParamSpec::new("amount", "double")
                        .with_unit("gold")
                        .with_domain(NumericDomainSpec {
                            min: Some(25.0),
                            max: Some(100.0),
                            step: Some(25.0),
                            ..NumericDomainSpec::default()
                        }),
                ],
                preconditions: vec![
                    "actor != recipient".into(),
                    "actor.gold >= amount".into(),
                    "amount >= 50[gold]".into(),
                ],
                effects: vec![GraphEffect::JumpStock {
                    target: "actor".into(),
                    stock: "nv:gold".into(),
                    delta: None,
                    delta_param: Some("-amount".into()),
                    delta_factor: None,
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "MoveThroughDoor".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "nv:Actor"),
                    ActionParamSpec::new("door", "nv:Door"),
                ],
                preconditions: vec![
                    "door.fromLocation == actor.atLocation".into(),
                    "door.status == nv:Unlocked".into(),
                ],
                effects: vec![GraphEffect::SetProperty {
                    target: "actor".into(),
                    predicate: "nv:atLocation".into(),
                    value: "door.toLocation".into(),
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "InspectClue".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "nv:Actor"),
                    ActionParamSpec::new("clue", "nv:Clue"),
                ],
                preconditions: vec![
                    "clue.atLocation == actor.atLocation".into(),
                    "actor_holds_claim(actor, clue) == U".into(),
                ],
                effects: vec![GraphEffect::RecordReport {
                    holder: "actor".into(),
                    claim: "clue".into(),
                    truth: "clue.discoverableTruth".into(),
                    source: "clue".into(),
                }],
                ..ActionSchema::default()
            },
        ],
        ..MechanismBundle::default()
    };

    let mut world = TestView::from_ttl(ttl, bundle.clone());
    world.prefixes.insert("nv", "urn:rena:narrative:demo:");
    let epi = DefaultEpistemicEngine;
    let grounder = DefaultActionGrounder;

    let det_view = epi.project_view(&world, &"nv:Detective".into()).unwrap();
    let grounded = grounder
        .ground_actions(&det_view, &bundle.action_schemas)
        .unwrap();

    let bribe_amounts: Vec<f64> = grounded
        .iter()
        .filter(|g| g.schema_id == "PayBribe")
        .filter_map(|g| g.args.get("amount").and_then(|v| v.as_f64()))
        .collect();
    assert_eq!(bribe_amounts, vec![50.0, 75.0]);
    assert!(grounded
        .iter()
        .filter(|g| g.schema_id == "PayBribe")
        .all(|g| g.args["actor"] != g.args["recipient"]));

    // MoveThroughDoor updates actor location via door.toLocation
    let move_delta = grounder
        .apply_action(
            &det_view,
            &ActionInvocation {
                schema_id: "MoveThroughDoor".into(),
                actor: "nv:Detective".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("nv:Detective".into()),
                    ),
                    ("door".into(), ActionArgValue::Symbol("nv:VaultDoor".into())),
                ]),
            },
            &bundle.action_schemas,
        )
        .unwrap();
    let mut moved_world = TestView::from_ttl(ttl, bundle.clone());
    moved_world
        .prefixes
        .insert("nv", "urn:rena:narrative:demo:");
    moved_world.apply_delta(&move_delta);
    assert_eq!(
        moved_world.object_values("nv:Detective", "nv:atLocation"),
        vec![Term::NamedNode(NamedNode::new(
            "urn:rena:narrative:demo:Vault"
        ))]
    );

    // InspectClue records False assertion from clue.discoverableTruth, then Conflicting testimony flips to Conflict
    let clue_delta = grounder
        .apply_action(
            &det_view,
            &ActionInvocation {
                schema_id: "InspectClue".into(),
                actor: "nv:Detective".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("nv:Detective".into()),
                    ),
                    (
                        "clue".into(),
                        ActionArgValue::Symbol("nv:ForgedAlibi".into()),
                    ),
                ]),
            },
            &bundle.action_schemas,
        )
        .unwrap();
    world.apply_delta(&clue_delta);
    let after_clue = epi.project_view(&world, &"nv:Detective".into()).unwrap();
    assert_eq!(
        after_clue
            .claim_truths
            .get("urn:rena:narrative:demo:ForgedAlibi"),
        Some(&Truth4::False)
    );

    world.apply_delta(&WorldDelta {
        cognition_adds: vec![CognitionAssertion {
            id: "urn:rena:cognition:butler-alibi".into(),
            holder: "urn:rena:narrative:demo:Detective".into(),
            kind: EpistemicKind::Report,
            claim: "urn:rena:narrative:demo:ForgedAlibi".into(),
            truth: Truth4::True,
            source: Some("urn:rena:narrative:demo:Butler".into()),
            timestamp_key: None,
        }],
        ..Default::default()
    });
    let conflict_view = epi.project_view(&world, &"nv:Detective".into()).unwrap();
    assert_eq!(
        conflict_view
            .claim_truths
            .get("urn:rena:narrative:demo:ForgedAlibi"),
        Some(&Truth4::Conflict)
    );
}

fn covert_room_fixture() -> (TestView, CommittedEvent) {
    let ttl = r#"
@prefix gd: <urn:rena:benchmark:guandu:> .

gd:Room1 a gd:Location .
gd:Spy a gd:Actor ;
    gd:atLocation gd:Room1 .
gd:Guard a gd:Actor ;
    gd:atLocation gd:Room1 .
gd:Vault a gd:SecretContainer ;
    gd:secretCode "alpha-99" .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "epi-leak-repro".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..MechanismBundle::default()
    };
    let view = TestView::from_ttl(ttl, bundle);
    let covert_event = CommittedEvent {
        event_id: "ev-covert-1".into(),
        kind: "gd:CovertPoisoning".into(),
        time: 1.0,
        target_entity: "gd:Room1".into(),
        cause_ref: Some("covert:unobserved".into()),
        summary: "Spy secretly poisoned teacup".into(),
        head_digest: "h0".into(),
        ..CommittedEvent::default()
    };
    (view, covert_event)
}

#[test]
fn red_repro_epistemic_view_must_not_leak_private_state() {
    let (view, _) = covert_room_fixture();
    let epi = DefaultEpistemicEngine;
    let guard_view = epi.project_view(&view, &"gd:Guard".into()).unwrap();
    let leaked_secret = guard_view
        .visible_facts
        .iter()
        .any(|(s, p, _)| p.ends_with("secretCode") || s.ends_with("Vault"));
    assert!(
        !leaked_secret,
        "RED(#91): DefaultEpistemicEngine::project_view leaked unpermitted objective state quads to gd:Guard"
    );
}

#[test]
fn red_repro_epistemic_covert_event_must_not_broadcast_to_room() {
    let (view, covert_event) = covert_room_fixture();
    let epi = DefaultEpistemicEngine;
    let obs = epi.propagate_observation(&view, &covert_event).unwrap();
    let guard_observed_covert = obs
        .iter()
        .any(|d| d.actor.ends_with("Guard") && d.assertion.truth == Truth4::True);
    assert!(
        !guard_observed_covert,
        "RED(#91): propagate_observation unconditionally broadcast covert event to colocated actor gd:Guard"
    );
}

#[test]
fn epistemic_visibility_and_observation_gating_rules() {
    let ttl = r#"
@prefix gd: <urn:rena:benchmark:guandu:> .
@prefix cog: <urn:rena:cognition:> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .

gd:belongsTo rdfs:subPropertyOf rmeta:membership .
gd:atLocation rdfs:subPropertyOf rmeta:coPresence .

gd:RoomA a gd:Location .
gd:RoomB a gd:Location .
gd:BlueFaction a gd:Faction .

gd:Alice a gd:Actor ;
    gd:belongsTo gd:BlueFaction ;
    gd:atLocation gd:RoomA ;
    cog:cannotObserve gd:BlindSpotEvent .

gd:Bob a gd:Actor ;
    gd:belongsTo gd:BlueFaction ;
    gd:atLocation gd:RoomB .

gd:Outsider a gd:Actor ;
    gd:atLocation gd:RoomB .

gd:PrivateNote a gd:Document ;
    cog:visibility "private" ;
    cog:visibleTo gd:Alice ;
    gd:content "alice-only" .

gd:FactionPlan a gd:Plan ;
    cog:visibility "faction" ;
    gd:belongsTo gd:BlueFaction ;
    gd:code "blue-42" .

gd:ColocatedBoard a gd:Notice ;
    cog:visibility "colocated" ;
    gd:atLocation gd:RoomA ;
    gd:summary "room-a-only" .

gd:CovertDeadDrop a gd:Operation ;
    cog:visibility "private" ;
    cog:observableBy gd:Alice .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "epi-visibility-gating".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..MechanismBundle::default()
    };
    let view = TestView::from_ttl(ttl, bundle);
    let epi = DefaultEpistemicEngine;

    let alice = epi.project_view(&view, &"gd:Alice".into()).unwrap();
    let bob = epi.project_view(&view, &"gd:Bob".into()).unwrap();
    let outsider = epi.project_view(&view, &"gd:Outsider".into()).unwrap();

    // PrivateNote visible only to Alice.
    assert!(alice
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("PrivateNote")));
    assert!(!bob
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("PrivateNote")));
    assert!(!outsider
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("PrivateNote")));

    // FactionPlan visible to both Alice and Bob, invisible to Outsider.
    assert!(alice
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("FactionPlan")));
    assert!(bob
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("FactionPlan")));
    assert!(!outsider
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("FactionPlan")));

    // ColocatedBoard visible in RoomA (Alice) but not RoomB (Bob/Outsider).
    assert!(alice
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("ColocatedBoard")));
    assert!(!bob
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("ColocatedBoard")));

    // Covert event on RoomA with explicit observableBy on CovertDeadDrop only notifies Alice.
    let covert_drop = CommittedEvent {
        event_id: "ev-drop".into(),
        kind: "gd:CovertDeadDrop".into(),
        time: 2.0,
        target_entity: "gd:RoomA".into(),
        cause_ref: None,
        summary: "covert drop".into(),
        head_digest: "h1".into(),
        ..CommittedEvent::default()
    };
    let drop_obs = epi.propagate_observation(&view, &covert_drop).unwrap();
    assert_eq!(drop_obs.len(), 1);
    assert!(drop_obs[0].actor.ends_with("Alice"));

    // Overt event on RoomB notifies both Bob and Outsider.
    let overt = CommittedEvent {
        event_id: "ev-overt".into(),
        kind: "gd:SignalFlare".into(),
        time: 3.0,
        target_entity: "gd:RoomB".into(),
        cause_ref: None,
        summary: "flare in B".into(),
        head_digest: "h2".into(),
        ..CommittedEvent::default()
    };
    let overt_obs = epi.propagate_observation(&view, &overt).unwrap();
    assert!(overt_obs.iter().any(|d| d.actor.ends_with("Bob")));
    assert!(overt_obs.iter().any(|d| d.actor.ends_with("Outsider")));

    // BlindSpotEvent suppressed for Alice by cog:cannotObserve even if overt in RoomA.
    let suppressed = CommittedEvent {
        event_id: "ev-blind".into(),
        kind: "gd:BlindSpotEvent".into(),
        time: 4.0,
        target_entity: "gd:RoomA".into(),
        cause_ref: None,
        summary: "blind spot".into(),
        head_digest: "h3".into(),
        ..CommittedEvent::default()
    };
    let suppressed_obs = epi.propagate_observation(&view, &suppressed).unwrap();
    assert!(!suppressed_obs.iter().any(|d| d.actor.ends_with("Alice")));
}

#[test]
fn discoverable_secret_clue_visible_only_when_colocated_or_known_and_private_wins() {
    let ttl = r#"
@prefix gd: <urn:rena:benchmark:guandu:> .
@prefix cog: <urn:rena:cognition:> .
@prefix rpg: <https://rena.dev/rpg/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .

rpg:atLocation rdfs:subPropertyOf rmeta:coPresence .

rpg:MarketPlaza a rpg:Location .
rpg:GuildHall a rpg:Location .

rpg:Hero a rpg:Actor ;
    rpg:atLocation rpg:MarketPlaza .

rpg:GuildSteward a rpg:Actor ;
    rpg:atLocation rpg:GuildHall .

rpg:CharterSecret a rpg:Clue, cog:Claim, rpg:Secret ;
    cog:visibility "colocated" ;
    rpg:clueKind "Secret" ;
    cog:worldTruth "T" ;
    rpg:atLocation rpg:GuildHall ;
    rpg:discoverableTruth "T" .

rpg:PrivateChamberClue a rpg:Clue, cog:Claim, rpg:Secret ;
    cog:visibility "private" ;
    cog:worldTruth "T" ;
    rpg:atLocation rpg:GuildHall ;
    rpg:discoverableTruth "T" .

gd:Vault a gd:SecretContainer ;
    rpg:atLocation rpg:GuildHall ;
    gd:secretCode "alpha-99" .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "epi-discoverable-clue".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..MechanismBundle::default()
    };
    let mut view = TestView::from_ttl(ttl, bundle);
    view.prefixes.insert("rpg", "https://rena.dev/rpg/");
    let epi = DefaultEpistemicEngine;

    // 1. Out-of-room Hero without cognition claim cannot see CharterSecret.
    let hero_before = epi.project_view(&view, &"rpg:Hero".into()).unwrap();
    assert!(!hero_before
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("CharterSecret")));

    // 2. Colocated GuildSteward can inspect CharterSecret's location and discoverableTruth,
    //    while cog:worldTruth remains strictly stripped; explicit cog:visibility "private"
    //    and non-discoverable gd:Vault stay hidden even when colocated.
    let steward_view = epi.project_view(&view, &"rpg:GuildSteward".into()).unwrap();
    assert!(steward_view
        .visible_facts
        .iter()
        .any(|(s, p, _)| { s.ends_with("CharterSecret") && p.ends_with("discoverableTruth") }));
    assert!(steward_view
        .visible_facts
        .iter()
        .any(|(s, p, _)| { s.ends_with("CharterSecret") && p.ends_with("atLocation") }));
    assert!(!steward_view
        .visible_facts
        .iter()
        .any(|(_, p, _)| p.ends_with("worldTruth")));
    assert!(!steward_view
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("PrivateChamberClue")));
    assert!(!steward_view
        .visible_facts
        .iter()
        .any(|(s, p, _)| s.ends_with("Vault") || p.ends_with("secretCode")));

    // 3. Once Hero learns the claim, CharterSecret stays visible even from another room.
    view.apply_delta(&WorldDelta {
        cognition_adds: vec![CognitionAssertion {
            id: "urn:rena:cognition:hero-charter".into(),
            holder: "https://rena.dev/rpg/Hero".into(),
            kind: EpistemicKind::Report,
            claim: "https://rena.dev/rpg/CharterSecret".into(),
            truth: Truth4::True,
            source: Some("https://rena.dev/rpg/CharterSecret".into()),
            timestamp_key: None,
        }],
        ..Default::default()
    });
    let hero_after = epi.project_view(&view, &"rpg:Hero".into()).unwrap();
    assert!(hero_after
        .visible_facts
        .iter()
        .any(|(s, _, _)| s.ends_with("CharterSecret")));
    assert!(!hero_after
        .visible_facts
        .iter()
        .any(|(_, p, _)| p.ends_with("worldTruth")));
}

#[test]
fn carbon_bug4_project_view_enforces_unbridgeable_hub_and_filters_foreign_rmeta_belief() {
    let ttl = r#"
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix cog:   <urn:rena:cognition:> .
@prefix ex:    <https://example.org/ns#> .

ex:atPlace rdfs:subPropertyOf rmeta:coPresence .
ex:GrandHall rmeta:bridgeable "0"^^xsd:boolean .
ex:Alice ex:atPlace ex:GrandHall .
ex:SecretChest ex:atPlace ex:GrandHall ;
    cog:visibility "colocated" ;
    ex:code "9999" .

ex:ForeignBelief a rmeta:Belief ;
    rmeta:holder ex:Bob ;
    ex:note "bob_private_thought" .
"#;
    let bundle: MechanismBundle = serde_json::from_value(serde_json::json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "bug4",
        "dimensions": { "base": ["day"], "conversions": [] },
        "clock": { "time_unit": "day", "integration_dt": 1.0, "horizon_days": 1.0 },
        "flow_templates": [],
        "threshold_rules": [],
        "action_schemas": []
    }))
    .unwrap();
    let view = TestView::from_ttl(ttl, bundle);
    let epi = DefaultEpistemicEngine;
    let alice_view = epi
        .project_view(&view, &"https://example.org/ns#Alice".into())
        .unwrap();
    assert!(
        alice_view
            .visible_facts
            .iter()
            .all(|(s, _, _)| s != "https://example.org/ns#SecretChest"),
        "unbridgeable GrandHall (bridgeable=\"0\") must block colocated exposure in project_view"
    );
    assert!(
        alice_view
            .visible_facts
            .iter()
            .all(|(s, _, _)| s != "https://example.org/ns#ForeignBelief"),
        "foreign rmeta:Belief node must be filtered out of project_view"
    );
}

#[test]
fn project_view_hides_rdf12_world_truth_false_and_conflict_ground_facts() {
    use rena_lo_spi::{RMETA_FALSE, RMETA_TRUE, RMETA_WORLD_TRUTH};
    use rena_rdf::term::Literal;
    use rena_rdf::triple_term::TripleTerm;
    use rena_world_spi::RDF_REIFIES;
    use std::sync::Arc;

    let ttl = r#"
@prefix ex:    <https://example.org/ns#> .

ex:Alice a <https://rena.xingdongweitu.com/meta#Perspective> .
ex:Vault ex:state "open" ;
    ex:seal "intact" .
ex:Bridge ex:status "broken" .
"#;
    let bundle: MechanismBundle = serde_json::from_value(serde_json::json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "wt_retract",
        "dimensions": { "base": ["day"], "conversions": [] },
        "clock": { "time_unit": "day", "integration_dt": 1.0, "horizon_days": 1.0 },
        "flow_templates": [],
        "threshold_rules": [],
        "action_schemas": []
    }))
    .unwrap();
    let mut view = TestView::from_ttl(ttl, bundle);
    let ns = "https://example.org/ns#";
    let vault_open = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new(format!("{ns}Vault"))),
        NamedNode::new(format!("{ns}state")),
        Term::Literal(Literal {
            lexical: "open".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )));
    let bridge_broken = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new(format!("{ns}Bridge"))),
        NamedNode::new(format!("{ns}status")),
        Term::Literal(Literal {
            lexical: "broken".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )));
    view.state_quads.extend([
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_vault_f"))),
            NamedNode::new(RDF_REIFIES),
            vault_open,
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_vault_f"))),
            NamedNode::new(RMETA_WORLD_TRUTH),
            Term::NamedNode(NamedNode::new(RMETA_FALSE)),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_br_t"))),
            NamedNode::new(RDF_REIFIES),
            bridge_broken.clone(),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_br_t"))),
            NamedNode::new(RMETA_WORLD_TRUTH),
            Term::NamedNode(NamedNode::new(RMETA_TRUE)),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_br_f"))),
            NamedNode::new(RDF_REIFIES),
            bridge_broken,
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{ns}wt_br_f"))),
            NamedNode::new(RMETA_WORLD_TRUTH),
            Term::NamedNode(NamedNode::new(RMETA_FALSE)),
        ),
    ]);
    let alice = DefaultEpistemicEngine
        .project_view(&view, &"https://example.org/ns#Alice".into())
        .unwrap();
    assert!(!alice
        .visible_facts
        .iter()
        .any(|(_, p, _)| p == "https://example.org/ns#state"));
    assert!(!alice
        .visible_facts
        .iter()
        .any(|(_, p, _)| p == "https://example.org/ns#status"));
    assert!(alice
        .visible_facts
        .iter()
        .any(|(_, p, _)| p == "https://example.org/ns#seal"));
}
