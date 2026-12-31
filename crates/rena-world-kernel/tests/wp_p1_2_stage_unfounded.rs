use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_epistemic::DefaultEpistemicEngine;
use rena_world_kernel::validate_stage_reveals;
use rena_world_spi::{
    ActorId, BranchId, CognitionAssertion, CommittedEvent, ContinuousSnapshot, EpistemicKind,
    HeadDigest, MechanismBundle, PerspectiveSpec, PrefixMap, StockKey, ThresholdState, Truth4,
    WorldId, WorldView, COG_VISIBILITY, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

struct StageTestView {
    world: WorldId,
    branch: BranchId,
    head: HeadDigest,
    prefixes: PrefixMap,
    quads: Vec<Quad>,
    cognition: BTreeMap<String, Vec<CognitionAssertion>>,
}

impl WorldView for StageTestView {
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
        None
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn entities_of_type(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
    fn object_values(&self, _: &str, _: &str) -> Vec<Term> {
        Vec::new()
    }
    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        self.cognition.get(actor).cloned().unwrap_or_default()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        Vec::new()
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        BTreeMap::new()
    }
    fn continuous_snapshot(&self, _: &[StockKey]) -> ContinuousSnapshot {
        ContinuousSnapshot::default()
    }
}

fn build_world_with_secret(secret_name: &str, truth: Truth4) -> StageTestView {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ex", "urn:test:stage:");
    let alice = "urn:test:stage:alice".to_string();
    let bob = "urn:test:stage:bob".to_string();
    let secret = format!("urn:test:stage:{secret_name}");

    let quads = vec![
        Quad::triple(
            Term::NamedNode(NamedNode::new(&alice)),
            NamedNode::new(RDF_TYPE),
            Term::NamedNode(NamedNode::new("urn:test:stage:Actor")),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(&secret)),
            NamedNode::new(COG_VISIBILITY),
            Term::Literal(rena_rdf::term::Literal {
                lexical: "private".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(&secret)),
            NamedNode::new("urn:test:stage:hint"),
            Term::Literal(rena_rdf::term::Literal {
                lexical: secret_name.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ),
    ];

    let mut cognition = BTreeMap::new();
    cognition.insert(
        bob.clone(),
        vec![CognitionAssertion {
            id: "urn:test:stage:assert_bob".into(),
            holder: bob,
            kind: EpistemicKind::Knowledge,
            claim: secret,
            truth,
            source: None,
            timestamp_key: None,
        }],
    );
    StageTestView {
        world: "w".into(),
        branch: "main".into(),
        head: "v2:0000".into(),
        prefixes,
        quads,
        cognition,
    }
}

#[test]
fn unfounded_reveal_intercepted_and_oracle_identical_across_secret_worlds() {
    let ep = DefaultEpistemicEngine;
    let world_a = build_world_with_secret("poison_vial", Truth4::True);
    let world_b = build_world_with_secret("silver_dagger", Truth4::False);
    let actor = PerspectiveSpec::Actor {
        actor: "ex:alice".into(),
    };

    let (diags_a, _) = validate_stage_reveals(
        &world_a,
        &ep,
        &actor,
        &["ex:poison_vial".into()],
        &BTreeSet::new(),
        &[],
    )
    .unwrap();
    let (diags_b, _) = validate_stage_reveals(
        &world_b,
        &ep,
        &actor,
        &["ex:silver_dagger".into()],
        &BTreeSet::new(),
        &[],
    )
    .unwrap();

    assert_eq!(diags_a.len(), 1);
    assert_eq!(diags_a[0].code, "UNFOUNDED_REVEAL");
    assert_eq!(diags_a[0].rule_id, "DEC-012.UNFOUNDED_REVEAL");
    assert_eq!(
        serde_json::to_vec(&diags_a).unwrap(),
        serde_json::to_vec(&diags_b).unwrap()
    );

    // Once Alice gains a non-Unknown Truth4 belief, reveal is permitted.
    let mut world_known = build_world_with_secret("poison_vial", Truth4::True);
    let alice = "urn:test:stage:alice".to_string();
    world_known.cognition.insert(
        alice.clone(),
        vec![CognitionAssertion {
            id: "urn:test:stage:assert_alice".into(),
            holder: alice,
            kind: EpistemicKind::Belief,
            claim: "urn:test:stage:poison_vial".into(),
            truth: Truth4::True,
            source: None,
            timestamp_key: None,
        }],
    );
    let (ok_diags, _) = validate_stage_reveals(
        &world_known,
        &ep,
        &actor,
        &["ex:poison_vial".into()],
        &BTreeSet::new(),
        &[],
    )
    .unwrap();
    assert!(ok_diags.is_empty());

    // Online Reader perspective fails closed in stage guard too.
    let (reader_diags, _) = validate_stage_reveals(
        &world_a,
        &ep,
        &PerspectiveSpec::Reader {
            reveal_cursor: 0,
            revealed_events: BTreeSet::new(),
        },
        &[],
        &BTreeSet::new(),
        &[],
    )
    .unwrap();
    assert_eq!(reader_diags[0].rule_id, "DEC-009.READER_WRITE_FORBIDDEN");
}
