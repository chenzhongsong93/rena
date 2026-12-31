use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_world_spi::{
    allocate_unique_event_id, apply_gate_updates, canonical_term_key, canonical_term_key_lossless,
    disambiguate_delta_events, feed_canonical_head_bytes, validate_delta_event_ids, ActorId,
    CognitionAssertion, CommittedEvent, ContinuousSnapshot, EpistemicKind, EventVisibility,
    GateUpdate, HeadDigest, MechanismBundle, ObservabilityLevel, ObservabilityRule, PrefixMap,
    SpiError, StockKey, ThresholdState, Truth4, WorldDelta, WorldView, WriteGate, WriteGateMode,
    XSD_INTEGER,
};
use std::collections::{BTreeMap, BTreeSet};

struct MockHeadView {
    world: String,
    branch: String,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    triples: BTreeSet<(Term, NamedNode, Term)>,
    cognition: BTreeMap<String, Vec<CognitionAssertion>>,
    events: Vec<CommittedEvent>,
    thresholds: BTreeMap<String, ThresholdState>,
    gates: Vec<WriteGate>,
}

impl WorldView for MockHeadView {
    fn world_id(&self) -> &String {
        &self.world
    }
    fn branch_id(&self) -> &String {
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
        None
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.triples
            .iter()
            .map(|(s, p, o)| Quad::triple(s.clone(), p.clone(), o.clone()))
            .collect()
    }
    fn write_gates(&self) -> Vec<WriteGate> {
        self.gates.clone()
    }
    fn entities_of_type(&self, _rdf_type_iri: &str) -> Vec<String> {
        Vec::new()
    }
    fn object_values(&self, _subject_iri: &str, _predicate_iri: &str) -> Vec<Term> {
        Vec::new()
    }
    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        self.cognition.get(actor).cloned().unwrap_or_default()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        self.events.clone()
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        self.thresholds.clone()
    }
    fn continuous_snapshot(&self, _tracked: &[StockKey]) -> ContinuousSnapshot {
        ContinuousSnapshot::default()
    }
}

fn feed_bytes(v: &MockHeadView, gates: &[WriteGate]) -> Vec<u8> {
    let mut out = Vec::new();
    feed_canonical_head_bytes(
        &v.world,
        &v.branch,
        v.time,
        &v.triples,
        &v.cognition,
        &v.events,
        &v.thresholds,
        None,
        gates,
        |chunk| out.extend_from_slice(chunk),
    );
    out
}

#[test]
fn empty_gates_matches_wp_p2_1_head_bytes_and_gates_sort_deterministically() {
    let s1 = Term::NamedNode(NamedNode::new("urn:ex:s1"));
    let s2 = Term::NamedNode(NamedNode::new("urn:ex:s2"));
    let p = NamedNode::new("urn:ex:pin");
    let o1 = Term::Literal(Literal {
        lexical: "1234".into(),
        datatype: None,
        lang: None,
        dir: None,
    });
    let mut triples = BTreeSet::new();
    triples.insert((s1.clone(), p.clone(), o1.clone()));
    triples.insert((s2.clone(), p.clone(), o1.clone()));

    let ev = CommittedEvent {
        event_id: "ev1".into(),
        time: 1.0,
        ..Default::default()
    };

    let mut view = MockHeadView {
        world: "w1".into(),
        branch: "main".into(),
        head: "v2:0".into(),
        time: 0.0,
        prefixes: PrefixMap::with_standard_defaults(),
        triples,
        cognition: BTreeMap::from([(
            "urn:ex:alice".into(),
            vec![CognitionAssertion {
                id: "urn:c1".into(),
                holder: "urn:ex:alice".into(),
                kind: EpistemicKind::Observed,
                claim: "urn:claim:1".into(),
                truth: Truth4::True,
                source: None,
                timestamp_key: None,
            }],
        )]),
        events: vec![ev],
        thresholds: BTreeMap::new(),
        gates: Vec::new(),
    };

    let bytes_no_gates = feed_bytes(&view, &[]);
    let marker_tail_absent = !bytes_no_gates.ends_with(&[0u8]);
    // Event visibility defaults to PublicAtLocation; last chunk is schema/gate absent -> ends on f64 bytes of threshold/event.
    assert!(marker_tail_absent);

    // Switching visibility cleanly changes canonical byte feed.
    let b_pub = feed_bytes(&view, &[]);
    view.events[0].visibility = EventVisibility::Covert;
    let b_cov = feed_bytes(&view, &[]);
    view.events[0].visibility = EventVisibility::Witnesses(BTreeSet::from(["urn:ex:alice".into()]));
    let b_wit = feed_bytes(&view, &[]);
    assert_ne!(b_pub, b_cov);
    assert_ne!(b_cov, b_wit);

    // Non-empty write_gates sorts identically regardless of input order and appends [4u8] marker.
    let g_a = WriteGate {
        subject: s1,
        predicate: p.clone(),
        object: o1.clone(),
        mode: WriteGateMode::Covert,
        observers: BTreeSet::from(["urn:ex:alice".into()]),
    };
    let g_b = WriteGate {
        subject: s2,
        predicate: p,
        object: o1,
        mode: WriteGateMode::Witnesses,
        observers: BTreeSet::from(["urn:ex:bob".into()]),
    };
    let b_order1 = feed_bytes(&view, &[g_a.clone(), g_b.clone()]);
    let b_order2 = feed_bytes(&view, &[g_b, g_a]);
    assert_eq!(b_order1, b_order2);
    assert_ne!(b_wit, b_order1);
    assert!(b_order1.len() > b_wit.len());
    assert_eq!(b_order1[b_wit.len()], 4u8);
}

#[test]
fn default_mechanism_anchor_bytes_unchanged_and_observability_serializes_when_set() {
    let default_bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "golden-default".into(),
        ..MechanismBundle::default()
    };
    let anchor_str =
        String::from_utf8(default_bundle.canonical_anchor_json_bytes().unwrap()).unwrap();
    assert!(!anchor_str.contains("observability"));
    assert!(!anchor_str.contains("observability_v1_shacl"));

    let mut with_obs = default_bundle.clone();
    with_obs.observability.push(ObservabilityRule {
        target_class: Some("ex:Vault".into()),
        predicate: "ex:pin".into(),
        level: ObservabilityLevel::Private,
    });
    with_obs.observability_v1_shacl = true;
    let obs_str = String::from_utf8(with_obs.canonical_anchor_json_bytes().unwrap()).unwrap();
    assert!(obs_str.contains("\"observability\""));
    assert!(obs_str.contains("\"observability_v1_shacl\":true"));
    let roundtrip = MechanismBundle::from_anchor_or_raw_json(&obs_str).unwrap();
    assert_eq!(roundtrip, with_obs);
}

#[test]
fn canonical_term_key_is_lossless_and_rejects_rdf_star_triples() {
    let lit_plain = Term::Literal(Literal {
        lexical: "42".into(),
        datatype: None,
        lang: None,
        dir: None,
    });
    let lit_int = Term::Literal(Literal {
        lexical: "42".into(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    });
    let lit_en = Term::Literal(Literal {
        lexical: "hi".into(),
        datatype: None,
        lang: Some("en".into()),
        dir: Some(BaseDir::Ltr),
    });
    let lit_fr = Term::Literal(Literal {
        lexical: "hi".into(),
        datatype: None,
        lang: Some("fr".into()),
        dir: None,
    });
    let iri = Term::NamedNode(NamedNode::new("42"));
    let bnode = Term::BlankNode("42|b".into());

    let keys: BTreeSet<String> = [&lit_plain, &lit_int, &lit_en, &lit_fr, &iri, &bnode]
        .into_iter()
        .map(|t| canonical_term_key(t).unwrap())
        .collect();
    assert_eq!(keys.len(), 6);

    let quoted = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        iri.clone(),
        NamedNode::new("urn:ex:p"),
        lit_plain.clone(),
    )));
    assert!(matches!(
        canonical_term_key(&quoted),
        Err(SpiError::PolicyError(_))
    ));
    assert!(canonical_term_key_lossless(&quoted).starts_with("T:"));
}

#[test]
fn apply_gate_updates_enforces_2a_union_2b_public_guard_and_clear() {
    let s = Term::NamedNode(NamedNode::new("urn:ex:vault"));
    let p = NamedNode::new("urn:ex:code");
    let o = Term::NamedNode(NamedNode::new("urn:ex:Alpha"));
    let key = (s.clone(), p.clone(), o.clone());

    let pre_empty = BTreeSet::new();
    let post_has = BTreeSet::from([key.clone()]);
    let mut gates = BTreeMap::new();

    // New covert write creates gate with initial observer.
    apply_gate_updates(
        &mut gates,
        &pre_empty,
        &post_has,
        &[GateUpdate::Set(WriteGate {
            subject: s.clone(),
            predicate: p.clone(),
            object: o.clone(),
            mode: WriteGateMode::Covert,
            observers: BTreeSet::from(["urn:ex:alice".into()]),
        })],
    )
    .unwrap();
    assert_eq!(
        gates.get(&key).unwrap().observers,
        BTreeSet::from(["urn:ex:alice".into()])
    );

    // Rule 2a: same-value write when already gated unions observers rather than replacing.
    apply_gate_updates(
        &mut gates,
        &post_has,
        &post_has,
        &[GateUpdate::Set(WriteGate {
            subject: s.clone(),
            predicate: p.clone(),
            object: o.clone(),
            mode: WriteGateMode::Covert,
            observers: BTreeSet::from(["urn:ex:bob".into()]),
        })],
    )
    .unwrap();
    assert_eq!(
        gates.get(&key).unwrap().observers,
        BTreeSet::from(["urn:ex:alice".into(), "urn:ex:bob".into()])
    );

    // Deleting triple from post_triples clears gate.
    apply_gate_updates(&mut gates, &post_has, &pre_empty, &[]).unwrap();
    assert!(gates.is_empty());

    // Rule 2b: same-value write on already-public triple refuses to create a new gate.
    apply_gate_updates(
        &mut gates,
        &post_has,
        &post_has,
        &[GateUpdate::Set(WriteGate {
            subject: s,
            predicate: p,
            object: o,
            mode: WriteGateMode::Covert,
            observers: BTreeSet::from(["urn:ex:alice".into()]),
        })],
    )
    .unwrap();
    assert!(gates.is_empty());
}

#[test]
fn allocate_disambiguate_and_validate_event_ids_preserve_first_and_reject_dups() {
    let mut existing = BTreeSet::new();
    let id1 = allocate_unique_event_id("act:ChannelMana:0", &existing);
    assert_eq!(id1, "act:ChannelMana:0");
    existing.insert(id1);

    let id2 = allocate_unique_event_id("act:ChannelMana:0", &existing);
    assert_eq!(id2, "act:ChannelMana:0.s000002");
    existing.insert(id2);

    // Pre-existing gap .s000004 is skipped cleanly, continuing up to .s000010.
    existing.insert("act:ChannelMana:0.s000004".to_string());
    let id3 = allocate_unique_event_id("act:ChannelMana:0", &existing);
    assert_eq!(id3, "act:ChannelMana:0.s000003");
    existing.insert(id3);
    for seq in 5..=10 {
        let next = allocate_unique_event_id("act:ChannelMana:0", &existing);
        assert_eq!(next, format!("act:ChannelMana:0.s{seq:06}"));
        existing.insert(next);
    }

    let mk = |id: &str| CommittedEvent {
        event_id: id.into(),
        kind: "action:ChannelMana".into(),
        ..Default::default()
    };
    let committed = vec![mk("act:ChannelMana:0")];
    let mut delta = WorldDelta {
        world_id: "w".into(),
        branch_id: "main".into(),
        events: vec![mk("act:ChannelMana:0"), mk("act:ChannelMana:0")],
        ..Default::default()
    };
    assert!(matches!(
        validate_delta_event_ids(committed.iter(), &delta.events, "main"),
        Err(SpiError::PolicyError(_))
    ));
    disambiguate_delta_events(&committed, &mut delta);
    assert_eq!(delta.events[0].event_id, "act:ChannelMana:0.s000002");
    assert_eq!(delta.events[1].event_id, "act:ChannelMana:0.s000003");
    validate_delta_event_ids(committed.iter(), &delta.events, "main").unwrap();

    // Empty and intra-delta duplicate IDs must fail closed.
    let blank_delta = vec![mk("   ")];
    assert!(matches!(
        validate_delta_event_ids(&[], &blank_delta, "main"),
        Err(SpiError::PolicyError(_))
    ));
    let intra_dup = vec![mk("ev-x"), mk("ev-x")];
    assert!(matches!(
        validate_delta_event_ids(&[], &intra_dup, "main"),
        Err(SpiError::PolicyError(_))
    ));
}
