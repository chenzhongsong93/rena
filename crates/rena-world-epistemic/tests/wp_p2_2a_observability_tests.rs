use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_epistemic::DefaultEpistemicEngine;
use rena_world_spi::{
    ActorId, CognitionAssertion, CommittedEvent, ContinuousSnapshot, EpistemicEngine,
    EpistemicKind, HeadDigest, MechanismBundle, ObservabilityLevel, ObservabilityRule, PrefixMap,
    StockKey, ThresholdState, Truth4, WorldView, WriteGate, WriteGateMode, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

struct ObsTestView {
    world: String,
    branch: String,
    head: HeadDigest,
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    state_quads: Vec<Quad>,
    schema_quads: Vec<Quad>,
    write_gates: Vec<WriteGate>,
    cognition: BTreeMap<String, Vec<CognitionAssertion>>,
}

impl ObsTestView {
    fn from_ttl(
        state_ttl: &str,
        schema_ttl: &str,
        mechanisms: MechanismBundle,
        write_gates: Vec<WriteGate>,
        cognition: BTreeMap<String, Vec<CognitionAssertion>>,
    ) -> Self {
        let mut prefixes = PrefixMap::with_standard_defaults();
        prefixes.insert("ex", "urn:test:obs:");
        let parse = |raw: &str| -> Vec<Quad> {
            TurtleParser
                .parse(raw.as_bytes())
                .map(|r| r.unwrap())
                .collect()
        };
        Self {
            world: "w_obs".into(),
            branch: "main".into(),
            head: "v2:0".into(),
            prefixes,
            mechanisms,
            state_quads: parse(state_ttl),
            schema_quads: parse(schema_ttl),
            write_gates,
            cognition,
        }
    }
}

impl WorldView for ObsTestView {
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
        0.0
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
    fn schema_quads(&self) -> Vec<Quad> {
        self.schema_quads.clone()
    }
    fn write_gates(&self) -> Vec<WriteGate> {
        self.write_gates.clone()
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
    fn object_values(&self, _subject_iri: &str, _predicate_iri: &str) -> Vec<Term> {
        Vec::new()
    }
    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        self.cognition
            .get(&self.prefixes.expand(actor))
            .cloned()
            .unwrap_or_default()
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

fn has_fact(view: &rena_world_spi::ActorView, subj: &str, pred: &str) -> bool {
    let s = view.prefixes.expand(subj);
    let p = view.prefixes.expand(pred);
    view.visible_facts
        .iter()
        .any(|(fs, fp, _)| fs == &s && fp == &p)
}

#[test]
fn truth4_false_does_not_unlock_and_about_predicate_is_scoped() {
    let state_ttl = r#"
@prefix ex: <urn:test:obs:> .
@prefix cog: <urn:rena:cognition:> .
ex:alice a ex:Actor ; ex:stationedAt ex:hall .
ex:vault a ex:Vault ;
    ex:pin "1234" ;
    ex:alarmCode "9999" ;
    ex:label "SafeBox" .
ex:claimPin a cog:Claim ; cog:about ex:vault ; cog:aboutPredicate ex:pin .
"#;
    let bundle = MechanismBundle {
        observability: vec![
            ObservabilityRule {
                target_class: None,
                predicate: "ex:pin".into(),
                level: ObservabilityLevel::Private,
            },
            ObservabilityRule {
                target_class: None,
                predicate: "ex:alarmCode".into(),
                level: ObservabilityLevel::Private,
            },
        ],
        ..MechanismBundle::default()
    };
    let epi = DefaultEpistemicEngine;

    // 1. Truth4::False MUST NOT unlock ex:pin.
    let v_false = ObsTestView::from_ttl(
        state_ttl,
        "",
        bundle.clone(),
        vec![],
        BTreeMap::from([(
            "urn:test:obs:alice".into(),
            vec![CognitionAssertion {
                id: "c1".into(),
                holder: "urn:test:obs:alice".into(),
                kind: EpistemicKind::Knowledge,
                claim: "urn:test:obs:claimPin".into(),
                truth: Truth4::False,
                source: None,
                timestamp_key: None,
            }],
        )]),
    );
    let av_false = epi.project_view(&v_false, &"ex:alice".into()).unwrap();
    assert!(!has_fact(&av_false, "ex:vault", "ex:pin"));
    assert!(!has_fact(&av_false, "ex:vault", "ex:alarmCode"));
    assert!(has_fact(&av_false, "ex:vault", "ex:label"));

    // 2. Truth4::True unlocks ONLY (ex:vault, ex:pin), keeping (ex:vault, ex:alarmCode) hidden.
    for truth in [Truth4::True, Truth4::Conflict] {
        let v_ok = ObsTestView::from_ttl(
            state_ttl,
            "",
            bundle.clone(),
            vec![],
            BTreeMap::from([(
                "urn:test:obs:alice".into(),
                vec![CognitionAssertion {
                    id: "c2".into(),
                    holder: "urn:test:obs:alice".into(),
                    kind: EpistemicKind::Knowledge,
                    claim: "urn:test:obs:claimPin".into(),
                    truth,
                    source: None,
                    timestamp_key: None,
                }],
            )]),
        );
        let av_ok = epi.project_view(&v_ok, &"ex:alice".into()).unwrap();
        assert!(has_fact(&av_ok, "ex:vault", "ex:pin"));
        assert!(!has_fact(&av_ok, "ex:vault", "ex:alarmCode"));
    }
}

#[test]
fn static_located_most_restrictive_wins_subclass_and_dynamic_gates() {
    let state_ttl = r#"
@prefix ex: <urn:test:obs:> .
@prefix cog: <urn:rena:cognition:> .
ex:alice a ex:Actor ; ex:atLocation ex:dock .
ex:bob a ex:Actor ; ex:atLocation ex:hill .
ex:cargo a ex:CargoShip ;
    ex:atLocation ex:dock ;
    cog:visibility "public" ;
    ex:manifestPin "777" ;
    ex:badge "PublicLabel" .
"#;
    let schema_ttl = r#"
@prefix ex: <urn:test:obs:> .
@prefix cog: <urn:rena:cognition:> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
ex:atLocation rdfs:subPropertyOf rmeta:coPresence .
ex:CargoShip rdfs:subClassOf ex:Vessel .
ex:VesselShape a sh:NodeShape ;
    sh:targetClass ex:Vessel ;
    sh:property [
        sh:path ex:manifestPin ;
        cog:observability "private" ;
    ] .
ex:LocShape a sh:NodeShape ;
    sh:targetClass ex:CargoShip ;
    sh:property [
        sh:path ex:atLocation ;
        cog:observability "located" ;
    ] .
"#;
    // Also attach a located rule on ex:badge and a dynamic gate on ex:badge -> alice only.
    let bundle = MechanismBundle {
        observability: vec![
            ObservabilityRule {
                target_class: Some("ex:Vessel".into()),
                predicate: "ex:badge".into(),
                level: ObservabilityLevel::Located,
            },
            // Redundant weaker rule alongside Private in schema -> Private wins!
            ObservabilityRule {
                target_class: Some("ex:CargoShip".into()),
                predicate: "ex:manifestPin".into(),
                level: ObservabilityLevel::Public,
            },
        ],
        ..MechanismBundle::default()
    };
    let gate = WriteGate {
        subject: Term::NamedNode(NamedNode::new("urn:test:obs:cargo")),
        predicate: NamedNode::new("urn:test:obs:whisper"),
        object: Term::Literal(rena_rdf::term::Literal {
            lexical: "hidden-msg".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
        mode: WriteGateMode::Covert,
        observers: BTreeSet::from(["urn:test:obs:alice".into()]),
    };

    let mut view = ObsTestView::from_ttl(
        state_ttl,
        schema_ttl,
        bundle,
        vec![gate.clone()],
        BTreeMap::new(),
    );
    view.state_quads
        .push(Quad::triple(gate.subject, gate.predicate, gate.object));

    let epi = DefaultEpistemicEngine;
    let av_alice = epi.project_view(&view, &"ex:alice".into()).unwrap();
    let av_bob = epi.project_view(&view, &"ex:bob".into()).unwrap();

    // Most-restrictive-wins: Private on Vessel subclass overrides cog:visibility "public" AND bundle Public rule.
    assert!(!has_fact(&av_alice, "ex:cargo", "ex:manifestPin"));
    assert!(!has_fact(&av_bob, "ex:cargo", "ex:manifestPin"));

    // Static Located via Vessel subclass: colocated alice sees ex:badge, distant bob gets missing.
    assert!(has_fact(&av_alice, "ex:cargo", "ex:badge"));
    assert!(!has_fact(&av_bob, "ex:cargo", "ex:badge"));

    // Dynamic :gates: alice sees ex:whisper, bob does not.
    assert!(has_fact(&av_alice, "ex:cargo", "ex:whisper"));
    assert!(!has_fact(&av_bob, "ex:cargo", "ex:whisper"));
}
