use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_epistemic::{extract_reader_epistemic_surface, DefaultEpistemicEngine};
use rena_world_spi::{
    build_recorded_intents, ActorId, BranchGenesis, BranchReplayLog, CognitionAssertion,
    CognitionDelta, CommittedEvent, ConditionExpr, ContinuousSnapshot, EpistemicEngine,
    EpistemicKind, EventVisibility, HeadDigest, IntentRecord, MechanismBundle, ObservabilityLevel,
    ObservabilityRule, PrefixMap, SpiError, StepReceiptMeta, StockKey, ThresholdState, Truth4,
    WorldDelta, WorldView, WriteGate, WriteGateMode, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

struct ReplayTestView {
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    state_quads: Vec<Quad>,
    schema_quads: Vec<Quad>,
    events: Vec<CommittedEvent>,
}

impl ReplayTestView {
    fn new(
        state_ttl: &str,
        schema_ttl: &str,
        mechanisms: MechanismBundle,
        events: Vec<CommittedEvent>,
    ) -> Self {
        let mut prefixes = PrefixMap::with_standard_defaults();
        prefixes.insert("ex", "urn:test:r22c:");
        let parse = |raw: &str| -> Vec<Quad> {
            TurtleParser
                .parse(raw.as_bytes())
                .map(|r| r.unwrap())
                .collect()
        };
        Self {
            prefixes,
            mechanisms,
            state_quads: parse(state_ttl),
            schema_quads: parse(schema_ttl),
            events,
        }
    }
}

impl WorldView for ReplayTestView {
    fn world_id(&self) -> &String {
        static W: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        W.get_or_init(|| "w_r22c".to_string())
    }
    fn branch_id(&self) -> &String {
        static B: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        B.get_or_init(|| "main".to_string())
    }
    fn head_digest(&self) -> &HeadDigest {
        static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        H.get_or_init(|| "v2:secret_omni_head_9999".to_string())
    }
    fn current_time(&self) -> f64 {
        99.5
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.prefixes
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.state_quads.clone()
    }
    fn schema_quads(&self) -> Vec<Quad> {
        self.schema_quads.clone()
    }
    fn object_values(&self, _: &str, _: &str) -> Vec<Term> {
        Vec::new()
    }
    fn entities_of_type(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
    fn continuous_snapshot(&self, _: &[StockKey]) -> ContinuousSnapshot {
        ContinuousSnapshot::default()
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        BTreeMap::new()
    }
    fn cognition_for(&self, _: &ActorId) -> Vec<CognitionAssertion> {
        Vec::new()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        self.events.clone()
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        Some(&self.mechanisms)
    }
}

fn triple(s: &str, p: &str, o: Term) -> (Term, NamedNode, Term) {
    (
        Term::NamedNode(NamedNode::new(format!("urn:test:r22c:{s}"))),
        NamedNode::new(format!("urn:test:r22c:{p}")),
        o,
    )
}

fn lit(v: &str) -> Term {
    Term::Literal(rena_rdf::term::Literal {
        lexical: v.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn iri(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("urn:test:r22c:{local}")))
}

fn ev(
    id: &str,
    t: f64,
    vis: EventVisibility,
    reveal_cursor: Option<u64>,
    head_digest: &str,
) -> CommittedEvent {
    CommittedEvent {
        event_id: id.into(),
        kind: "ex:Beat".into(),
        time: t,
        target_entity: "urn:test:r22c:hall".into(),
        cause_ref: Some("urn:test:r22c:alice".into()),
        summary: format!("summary_{id}"),
        head_digest: head_digest.into(),
        visibility: vis,
        reveal_cursor,
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_rec(
    seq: u64,
    t: f64,
    del: Vec<Quad>,
    ins: Vec<Quad>,
    cog: Vec<CognitionAssertion>,
    gates: Vec<WriteGate>,
    events: Vec<CommittedEvent>,
    delta_cursor: Option<u64>,
) -> IntentRecord {
    let delta = WorldDelta {
        world_id: "w_r22c".into(),
        branch_id: "main".into(),
        new_time: Some(t),
        quad_deletes: del,
        quad_inserts: ins,
        cognition_adds: cog,
        events,
        gate_updates: gates
            .into_iter()
            .map(rena_world_spi::GateUpdate::Set)
            .collect(),
        reveal_cursor: delta_cursor,
        ..Default::default()
    };
    let meta = StepReceiptMeta {
        operation_id: format!("op-{seq}"),
        actor: Some("urn:test:r22c:alice".into()),
        cause: "test".into(),
    };
    let mut rec = build_recorded_intents(&delta, &meta, &[]).pop().unwrap();
    rec.seq = seq;
    rec
}

#[test]
fn reader_replay_cursor_zero_intersection_flashback_gates_and_surface() {
    let ep = DefaultEpistemicEngine;
    let schema_ttl = r#"
@prefix ex: <urn:test:r22c:> .
@prefix cog: <urn:rena:cognition:> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
ex:SecretShape a sh:NodeShape ;
  sh:targetClass ex:Chamber ;
  sh:property [ sh:path ex:secretPin ; cog:observability "Private" ] .
"#;
    let state_ttl = r#"
@prefix ex: <urn:test:r22c:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
ex:door a ex:Chamber ; ex:state "open" ; ex:secretPin "7788" .
ex:letter ex:status "opened" .
"#;
    let view = ReplayTestView::new(
        state_ttl,
        schema_ttl,
        MechanismBundle {
            observability: vec![ObservabilityRule {
                target_class: Some("ex:Chamber".into()),
                predicate: "ex:secretPin".into(),
                level: ObservabilityLevel::Private,
            }],
            ..Default::default()
        },
        vec![
            ev(
                "ev_flashback",
                2.0,
                EventVisibility::PublicByExposure,
                Some(10),
                "v2:omni_1",
            ),
            ev(
                "ev_early",
                3.0,
                EventVisibility::PublicByExposure,
                Some(2),
                "v2:omni_2",
            ),
            ev(
                "ev_covert_unrevealed",
                4.0,
                EventVisibility::Covert,
                None,
                "v2:omni_3",
            ),
            ev(
                "ev_covert_c12",
                5.0,
                EventVisibility::Covert,
                Some(12),
                "v2:omni_4",
            ),
        ],
    );

    let (d0, p0, o0) = triple("door", "state", lit("closed"));
    let (l0, lp0, lo0) = triple("letter", "status", lit("sealed"));
    let (pin_s, pin_p, pin_o) = triple("door", "secretPin", lit("7788"));
    let door_ty = (d0.clone(), NamedNode::new(RDF_TYPE), iri("Chamber"));
    let genesis = BranchGenesis::from_parts(
        0.0,
        &[
            door_ty,
            (d0.clone(), p0.clone(), o0.clone()),
            (l0.clone(), lp0.clone(), lo0.clone()),
            (pin_s, pin_p, pin_o),
        ],
        &[],
        &[],
    );

    // seq=1 (t=2.0, reveal_cursor=10): mutates door state + emits flashback event
    let r1 = commit_rec(
        1,
        2.0,
        vec![Quad::triple(d0.clone(), p0.clone(), o0)],
        vec![Quad::triple(d0.clone(), p0.clone(), lit("open"))],
        vec![],
        vec![],
        vec![view.events[0].clone()],
        Some(10),
    );
    // seq=2 (t=3.0, reveal_cursor=2): reveals letter opened earlier on cursor axis!
    let r2 = commit_rec(
        2,
        3.0,
        vec![Quad::triple(l0.clone(), lp0.clone(), lo0)],
        vec![Quad::triple(l0, lp0, lit("opened"))],
        vec![],
        vec![],
        vec![view.events[1].clone()],
        Some(2),
    );
    // seq=3 (t=4.0, Covert, reveal_cursor=None): fail-closed invisible to Reader!
    let hidden_trap = triple("door", "ambush", lit("secret_poison"));
    let r3 = commit_rec(
        3,
        4.0,
        vec![],
        vec![Quad::triple(
            hidden_trap.0.clone(),
            hidden_trap.1.clone(),
            hidden_trap.2.clone(),
        )],
        vec![],
        vec![WriteGate {
            subject: hidden_trap.0,
            predicate: hidden_trap.1,
            object: hidden_trap.2,
            mode: WriteGateMode::Covert,
            observers: BTreeSet::from(["urn:test:r22c:villain".to_string()]),
        }],
        vec![view.events[2].clone()],
        None,
    );
    // seq=4 (t=5.0, Covert, explicit reveal_cursor=12 + Claim Truth4::True unlocking ex:secretPin):
    let r4 = commit_rec(
        4,
        5.0,
        vec![],
        vec![],
        vec![CognitionAssertion {
            id: "urn:test:r22c:c_pin".into(),
            holder: "urn:test:r22c:alice".into(),
            kind: EpistemicKind::Observed,
            claim: "urn:test:r22c:cl_pin".into(),
            truth: Truth4::True,
            source: None,
            timestamp_key: None,
        }],
        vec![],
        vec![view.events[3].clone()],
        Some(12),
    );
    let _ = triple("cl_pin", "about", d0);
    // Also put cog:about link in genesis/commit via r4 inserts so claim unlocks ex:secretPin!
    let mut r4_with_about = r4;
    if let Some(ref mut eff) = r4_with_about.effects {
        eff.inserts
            .push(rena_world_spi::IntentQuad::from_quad(&Quad::triple(
                iri("cl_pin"),
                NamedNode::new(rena_world_spi::COG_ABOUT),
                iri("door"),
            )));
        eff.inserts
            .push(rena_world_spi::IntentQuad::from_quad(&Quad::triple(
                iri("cl_pin"),
                NamedNode::new(rena_world_spi::COG_ABOUT_PREDICATE),
                iri("secretPin"),
            )));
    }

    let log = BranchReplayLog {
        genesis: Some(genesis),
        entries: vec![r1, r2, r3, r4_with_about],
    };

    // 1. Missing genesis fails closed.
    let err = ep
        .project_reader_view(
            &view,
            &BranchReplayLog {
                genesis: None,
                entries: log.entries.clone(),
            },
            0,
            &BTreeSet::new(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("DEC-009.REPLAY_LOG_INCOMPLETE"));

    // 2. cursor = 0 -> strictly genesis (door closed, letter sealed, 0 events, no secretPin, t=0.0).
    let rv0 = ep
        .project_reader_view(&view, &log, 0, &BTreeSet::new())
        .unwrap();
    assert!(rv0.view_digest.starts_with("v2-view:"));
    assert_eq!(f64::from_bits(rv0.as_of_time_bits), 0.0);
    assert!(rv0.visible_events.is_empty());
    assert!(rv0
        .visible_facts
        .iter()
        .any(|(s, p, v)| s.ends_with("door") && p.ends_with("state") && v.as_str() == "closed"));
    assert!(rv0
        .visible_facts
        .iter()
        .any(|(s, p, v)| s.ends_with("letter") && p.ends_with("status") && v.as_str() == "sealed"));
    assert!(!rv0
        .visible_facts
        .iter()
        .any(|(_, p, _)| p.ends_with("secretPin")));

    // 3. cursor = 2, revealed_events = [] -> sees r2 flashback (letter=opened) while r1 (door=open, c=10) & r3 & r4 remain hidden!
    let rv2 = ep
        .project_reader_view(&view, &log, 2, &BTreeSet::new())
        .unwrap();
    assert_eq!(f64::from_bits(rv2.as_of_time_bits), 3.0);
    assert_eq!(rv2.visible_events.len(), 1);
    assert_eq!(rv2.visible_events[0].event_id, "ev_early");
    assert!(rv2.visible_events[0].head_digest.is_empty()); // side-channel free!
    assert!(rv2
        .visible_facts
        .iter()
        .any(|(s, p, v)| s.ends_with("letter") && p.ends_with("status") && v.as_str() == "opened"));
    assert!(rv2
        .visible_facts
        .iter()
        .any(|(s, p, v)| s.ends_with("door") && p.ends_with("state") && v.as_str() == "closed"));

    // 4. revealed_events non-empty intersection: future ev_flashback (c=10) & nonexistent ignored silently at cursor=5!
    let inter_set: BTreeSet<String> = ["ev_early", "ev_flashback", "ev_never_existed"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let rv5_inter = ep.project_reader_view(&view, &log, 5, &inter_set).unwrap();
    assert_eq!(rv5_inter.visible_events.len(), 1);
    assert_eq!(rv5_inter.visible_events[0].event_id, "ev_early");
    // Empty revealed_events with cursor=5 vs non-empty revealed_events excluding ev_early yields different views!
    let only_bogus: BTreeSet<String> = ["ev_flashback", "ev_never_existed"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let rv5_none = ep.project_reader_view(&view, &log, 5, &only_bogus).unwrap();
    assert!(rv5_none.visible_events.is_empty());
    assert!(rv5_none
        .visible_facts
        .iter()
        .any(|(_, p, v)| p.ends_with("status") && v.as_str() == "sealed"));
    assert_ne!(rv5_inter.view_digest, rv5_none.view_digest);

    // 5. cursor = 12, revealed_events = [] -> unlocks ev_flashback + ev_covert_c12 + secretPin via revealed claim; r3 stays invisible!
    let rv12 = ep
        .project_reader_view(&view, &log, 12, &BTreeSet::new())
        .unwrap();
    assert_eq!(rv12.visible_events.len(), 3);
    assert!(rv12
        .visible_facts
        .iter()
        .any(|(_, p, v)| p.ends_with("state") && v.as_str() == "open"));
    assert!(rv12
        .visible_facts
        .iter()
        .any(|(_, p, v)| p.ends_with("secretPin") && v.as_str() == "7788"));
    assert!(!rv12
        .visible_facts
        .iter()
        .any(|(_, p, _)| p.ends_with("ambush")));

    // 6. Surface extraction collects secret/unrevealed tokens cleanly at cursor=2!
    let surf2 =
        extract_reader_epistemic_surface(&ep, &view, &log, 2, &BTreeSet::new(), &[]).unwrap();
    assert!(surf2.hidden_secrets.contains("7788"));
    assert!(surf2.hidden_secrets.contains("ev_flashback"));
    assert!(!surf2.hidden_secrets.contains("ev_early"));
    let _ = (
        ActorId::default(),
        CognitionDelta {
            actor: String::new(),
            assertion: CognitionAssertion {
                id: String::new(),
                holder: String::new(),
                kind: EpistemicKind::Belief,
                claim: String::new(),
                truth: Truth4::Unknown,
                source: None,
                timestamp_key: None,
            },
        },
        ConditionExpr::ClaimHolds {
            claim: String::new(),
        },
        SpiError::NotFound(String::new()),
    );
}

#[test]
fn t01_t05_reader_view_retains_disambiguated_same_timestamp_events() {
    let ep = DefaultEpistemicEngine;
    let state_ttl = r#"
@prefix ex: <urn:test:r22c:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Hero a ex:Actor ; ex:mana "60.0"^^xsd:double .
"#;
    let view = ReplayTestView::new(state_ttl, "", MechanismBundle::default(), Vec::new());
    let (_, pred_iri, val0) = triple("Hero", "mana", lit("50.0"));
    let (_, _, val1) = triple("Hero", "mana", lit("55.0"));
    let (_, _, val2) = triple("Hero", "mana", lit("60.0"));
    let hero_s = iri("Hero");
    let genesis = BranchGenesis::from_parts(
        0.0,
        &[(hero_s.clone(), pred_iri.clone(), val0.clone())],
        &[],
        &[],
    );
    let r1 = commit_rec(
        1,
        0.0,
        vec![Quad::triple(hero_s.clone(), pred_iri.clone(), val0)],
        vec![Quad::triple(hero_s.clone(), pred_iri.clone(), val1.clone())],
        Vec::new(),
        Vec::new(),
        vec![ev(
            "act:ChannelMana:0",
            0.0,
            EventVisibility::PublicByExposure,
            Some(1),
            "v2:h1",
        )],
        Some(1),
    );
    let r2 = commit_rec(
        2,
        0.0,
        vec![Quad::triple(hero_s.clone(), pred_iri.clone(), val1)],
        vec![Quad::triple(hero_s, pred_iri, val2)],
        Vec::new(),
        Vec::new(),
        vec![ev(
            "act:ChannelMana:0.s000002",
            0.0,
            EventVisibility::PublicByExposure,
            Some(2),
            "v2:h2",
        )],
        Some(2),
    );
    let log = BranchReplayLog {
        genesis: Some(genesis),
        entries: vec![r1, r2],
    };

    let rv1 = ep
        .project_reader_view(&view, &log, 1, &BTreeSet::new())
        .unwrap();
    let ids1: Vec<&str> = rv1
        .visible_events
        .iter()
        .map(|e| e.event_id.as_str())
        .collect();
    assert_eq!(ids1, vec!["act:ChannelMana:0"]);

    let rv2 = ep
        .project_reader_view(&view, &log, 2, &BTreeSet::new())
        .unwrap();
    let ids2: Vec<&str> = rv2
        .visible_events
        .iter()
        .map(|e| e.event_id.as_str())
        .collect();
    assert_eq!(ids2, vec!["act:ChannelMana:0", "act:ChannelMana:0.s000002"]);
}
