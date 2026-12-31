use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_spi::{
    ActionArgValue, ActionGrounder, ActionInvocation, ActionParamSpec, ActionSchema, ActorId,
    AnchorSpec, BranchId, ClockSpec, CognitionAssertion, CommittedEvent, ConditionExpr,
    ContinuousSnapshot, DimensionsSpec, EpistemicEngine, EpistemicKind, EventVisibility, FactValue,
    GraphEffect, HeadDigest, MechanismBundle, PrefixMap, StockKey, ThresholdState, Truth4,
    WorldDelta, WorldId, WorldView, COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_TRUTH,
    COG_VISIBILITY, RDF_TYPE, SYS_DELAY_PREFIX, SYS_URN_PREFIX,
};
use std::collections::{BTreeMap, BTreeSet};

const NV: &str = "urn:rena:narrative:p03:";

struct MemView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    quads: Vec<Quad>,
    cognition: BTreeMap<String, Vec<CognitionAssertion>>,
    mechanisms: MechanismBundle,
}

impl MemView {
    fn from_ttl(ttl: &str, mechanisms: MechanismBundle) -> Self {
        let mut prefixes = PrefixMap::with_standard_defaults();
        prefixes.insert("nv", NV);
        let quads: Vec<Quad> = TurtleParser
            .parse(ttl.as_bytes())
            .map(|r| r.expect("valid turtle"))
            .collect();
        let mut cognition: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
        let mut by_subj: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for q in &quads {
            if let Term::NamedNode(n) = &q.s {
                let o_str = match &q.o {
                    Term::NamedNode(x) => x.0.clone(),
                    Term::Literal(l) => l.lexical.clone(),
                    _ => String::new(),
                };
                by_subj
                    .entry(n.0.clone())
                    .or_default()
                    .push((q.p.0.clone(), o_str));
            }
        }
        for (subj, props) in by_subj {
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
            if let (Some(h), Some(c), Some(t)) = (holder, claim, truth) {
                cognition
                    .entry(h.clone())
                    .or_default()
                    .push(CognitionAssertion {
                        id: subj,
                        holder: h,
                        kind,
                        claim: c,
                        truth: t,
                        source: None,
                        timestamp_key: None,
                    });
            }
        }
        Self {
            world: "w-p0-3".into(),
            branch: "main".into(),
            head: "v2:init".into(),
            time: 1.0,
            prefixes,
            quads,
            cognition,
            mechanisms,
        }
    }
}

impl WorldView for MemView {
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

fn empty_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p0-3".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec::default(),
        anchors: vec![AnchorSpec {
            id: "DormantBridge".into(),
            kind: "dormant_seed".into(),
            summary: "Latent alliance seed".into(),
            focus_entities: vec!["nv:Alice".into()],
            target_stock: Some("trust".into()),
            activation_condition: None,
            weight: Some(0.5),
        }],
        ..MechanismBundle::default()
    }
}

#[test]
fn r1_project_view_hard_filters_urn_rena_sys_delay_stocks() {
    let ttl = r#"
@prefix nv: <urn:rena:narrative:p03:> .
@prefix cog: <urn:rena:cognition:> .

nv:Room1 a nv:Location .
nv:Alice a nv:Actor ;
    nv:atLocation nv:Room1 ;
    nv:trust "12.0"^^<http://www.w3.org/2001/XMLSchema#double> .
nv:Note a nv:Document ;
    cog:visibility "public" ;
    nv:label "visible-fact" .
"#;
    let mut view = MemView::from_ttl(ttl, empty_bundle());
    // Inject internal sys delay subject, predicate, object reference, AND hostile public override.
    let delay_subj = Term::NamedNode(NamedNode::new(format!("{SYS_DELAY_PREFIX}supply:stage:1")));
    view.quads.push(Quad::triple(
        delay_subj.clone(),
        NamedNode::new(format!("{SYS_DELAY_PREFIX}level")),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "42.5".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#double")),
            lang: None,
            dir: None,
        }),
    ));
    view.quads.push(Quad::triple(
        delay_subj,
        NamedNode::new(COG_VISIBILITY),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "public".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    ));
    view.quads.push(Quad::triple(
        Term::NamedNode(NamedNode::new(format!("{NV}Room1"))),
        NamedNode::new(format!("{SYS_URN_PREFIX}debugEdge")),
        Term::NamedNode(NamedNode::new(format!("{NV}Alice"))),
    ));
    view.quads.push(Quad::triple(
        Term::NamedNode(NamedNode::new(format!("{NV}Room1"))),
        NamedNode::new(format!("{NV}linkedInternal")),
        Term::NamedNode(NamedNode::new(format!("{SYS_DELAY_PREFIX}supply:stage:2"))),
    ));

    let epi = DefaultEpistemicEngine;
    let av = epi.project_view(&view, &"nv:Alice".into()).unwrap();
    assert!(
        av.visible_facts.iter().all(|(s, p, o)| {
            !s.starts_with(SYS_URN_PREFIX)
                && !p.starts_with(SYS_URN_PREFIX)
                && !o.as_str().starts_with(SYS_URN_PREFIX)
        }),
        "urn:rena:sys:* leaked into ActorView: {:?}",
        av.visible_facts
    );
    assert!(
        av.visible_facts
            .iter()
            .any(|(s, p, _)| s.ends_with("Note") && p.ends_with("label")),
        "legitimate public domain fact was wrongly stripped"
    );
}

#[test]
fn r2_event_visibility_covert_witnesses_public_and_parameter_binding() {
    let ttl = r#"
@prefix nv: <urn:rena:narrative:p03:> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
nv:atLocation rdfs:subPropertyOf rmeta:coPresence .
nv:Hall a nv:Location .
nv:Courtyard a nv:Location .
nv:Spy a nv:Actor ; nv:atLocation nv:Hall .
nv:Partner a nv:Actor ; nv:atLocation nv:Hall .
nv:Bystander a nv:Actor ; nv:atLocation nv:Hall .
nv:Outsider a nv:Actor ; nv:atLocation nv:Courtyard .
"#;
    let schemas = vec![
        ActionSchema {
            id: "WhisperPlan".into(),
            parameters: vec![
                ActionParamSpec::new("actor", "nv:Actor"),
                ActionParamSpec::new("partner", "nv:Actor"),
            ],
            preconditions: vec!["actor != partner".into()],
            effects: vec![GraphEffect::SetProperty {
                target: "actor".into(),
                predicate: "nv:status".into(),
                value: "nv:Alert".into(),
            }],
            visibility: EventVisibility::Witnesses(BTreeSet::from([
                "?actor".into(),
                "?partner".into(),
            ])),
        },
        ActionSchema {
            id: "PoisonCup".into(),
            parameters: vec![ActionParamSpec::new("actor", "nv:Actor")],
            preconditions: vec![],
            effects: vec![],
            visibility: EventVisibility::Covert,
        },
        ActionSchema {
            id: "RingBell".into(),
            parameters: vec![ActionParamSpec::new("actor", "nv:Actor")],
            preconditions: vec![],
            effects: vec![],
            visibility: EventVisibility::PublicByExposure,
        },
    ];
    let mut bundle = empty_bundle();
    bundle.action_schemas = schemas.clone();
    let view = MemView::from_ttl(ttl, bundle);
    let epi = DefaultEpistemicEngine;
    let grounder = DefaultActionGrounder;
    let spy_view = epi.project_view(&view, &"nv:Spy".into()).unwrap();

    // 1. Covert ActionSchema -> bystander receives 0 Observed, acting actor sees self.
    let covert_delta: WorldDelta = grounder
        .apply_action(
            &spy_view,
            &ActionInvocation {
                schema_id: "PoisonCup".into(),
                actor: "nv:Spy".into(),
                args: BTreeMap::from([(
                    "actor".into(),
                    ActionArgValue::Symbol(format!("{NV}Hall")),
                )]),
            },
            &schemas,
        )
        .unwrap();
    assert_eq!(covert_delta.events[0].visibility, EventVisibility::Covert);
    let covert_event = CommittedEvent {
        target_entity: "nv:Hall".into(),
        ..covert_delta.events[0].clone()
    };
    let covert_obs = epi.propagate_observation(&view, &covert_event).unwrap();
    assert!(
        covert_obs.iter().all(|d| !d.actor.ends_with("Bystander")),
        "Covert event leaked to colocated Bystander: {covert_obs:?}"
    );
    assert!(covert_obs.iter().any(|d| d.actor.ends_with("Spy")));

    // 2. Witnesses(["?actor", "?partner"]) resolves exact pair and hides from Bystander/Outsider.
    let witness_delta = grounder
        .apply_action(
            &spy_view,
            &ActionInvocation {
                schema_id: "WhisperPlan".into(),
                actor: "nv:Spy".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("nv:Spy".into())),
                    (
                        "partner".into(),
                        ActionArgValue::Symbol("nv:Partner".into()),
                    ),
                ]),
            },
            &schemas,
        )
        .unwrap();
    let mut wit_ev = witness_delta.events[0].clone();
    wit_ev.target_entity = "nv:Hall".into();
    let wit_obs = epi.propagate_observation(&view, &wit_ev).unwrap();
    let wit_actors: BTreeSet<String> = wit_obs.into_iter().map(|d| d.actor).collect();
    assert_eq!(
        wit_actors,
        BTreeSet::from([format!("{NV}Partner"), format!("{NV}Spy")])
    );

    // 3. Empty Witnesses([]) fails closed with 0 observers.
    let empty_wit_obs = epi
        .propagate_observation(
            &view,
            &CommittedEvent {
                event_id: "ev-empty-wit".into(),
                kind: "nv:SilentSignal".into(),
                time: 1.0,
                target_entity: "nv:Hall".into(),
                visibility: EventVisibility::Witnesses(BTreeSet::new()),
                ..CommittedEvent::default()
            },
        )
        .unwrap();
    assert!(empty_wit_obs.is_empty());

    // 4. PublicAtLocation notifies colocated Hall actors, not Outsider in Courtyard.
    let pub_obs = epi
        .propagate_observation(
            &view,
            &CommittedEvent {
                event_id: "ev-bell".into(),
                kind: "nv:RingBell".into(),
                time: 2.0,
                target_entity: "nv:Hall".into(),
                visibility: EventVisibility::PublicByExposure,
                ..CommittedEvent::default()
            },
        )
        .unwrap();
    assert!(pub_obs.iter().any(|d| d.actor.ends_with("Bystander")));
    assert!(pub_obs.iter().all(|d| !d.actor.ends_with("Outsider")));
}

#[test]
fn r3_p0_counterexample_bare_secret_triple_leaks_vs_claim_isolation() {
    // Counterexample per DEC-008: P0 without `observability v1` + SHACL cannot automatically detect
    // arbitrary bare domain triples with non-sensitive predicate names as secret; secrets MUST be
    // modeled as `cog:Claim` (e.g. via `NarrativeClueSpec`).
    let ttl = r#"
@prefix nv: <urn:rena:narrative:p03:> .
@prefix cog: <urn:rena:cognition:> .

nv:Room1 a nv:Location .
nv:Spy a nv:Actor ; nv:atLocation nv:Room1 .
nv:Guard a nv:Actor ; nv:atLocation nv:Room1 .

# Anti-pattern counterexample: bare triple without sensitive token or cog:Claim
nv:Spy nv:trueAllegiance nv:HostileKingdom .

# P0 compliant pattern: secret modeled as cog:Claim + holder assertion only for Spy
nv:SecretAllegianceClaim a nv:Clue, cog:Claim ;
    cog:worldTruth "T" ;
    cog:about nv:Spy .

nv:EpSpy a cog:Assertion ;
    cog:holder nv:Spy ;
    cog:kind "Knowledge" ;
    cog:claim nv:SecretAllegianceClaim ;
    cog:truth "T" .
"#;
    let view = MemView::from_ttl(ttl, empty_bundle());
    let epi = DefaultEpistemicEngine;
    let guard_view = epi.project_view(&view, &"nv:Guard".into()).unwrap();
    let spy_view = epi.project_view(&view, &"nv:Spy".into()).unwrap();

    // 1. Bare non-sensitive triple leaks into Guard's P0 ActorView (documents P0 convention reason).
    assert!(guard_view.visible_facts.iter().any(|(_, p, o)| {
        p.ends_with("trueAllegiance")
            && matches!(o, FactValue::Iri(i) if i.ends_with("HostileKingdom"))
    }));

    // 2. Claim-modeled secret completely protects worldTruth and keeps Guard at Truth4::Unknown.
    assert!(guard_view
        .visible_facts
        .iter()
        .all(|(_, p, _)| !p.ends_with("worldTruth")));
    let guard_truth = epi
        .eval_truth4(
            &guard_view,
            &ConditionExpr::ClaimHolds {
                claim: "nv:SecretAllegianceClaim".into(),
            },
        )
        .unwrap();
    let spy_truth = epi
        .eval_truth4(
            &spy_view,
            &ConditionExpr::ClaimHolds {
                claim: "nv:SecretAllegianceClaim".into(),
            },
        )
        .unwrap();
    assert_eq!(guard_truth, Truth4::Unknown);
    assert_eq!(spy_truth, Truth4::True);
}
