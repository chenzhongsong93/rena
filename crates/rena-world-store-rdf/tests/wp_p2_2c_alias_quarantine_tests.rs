use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::MemoryDataset;
use rena_world_spi::{
    BranchReplayLog, CommittedEvent, EventVisibility, IntentKind, IntentQuad, IntentRecord,
    PerspectiveSpec, PrefixMap, ScopedAliasEntry, StepReceiptMeta, WorldCommitEnvelope, WorldDelta,
    WorldStore,
};
use rena_world_store_rdf::{filter_scoped_aliases, RdfWorldStore};
use std::collections::BTreeSet;
use std::sync::Arc;

#[test]
fn rdf_scoped_aliases_genesis_fork_revert_and_cursor_roundtrip() {
    let ds = Arc::new(MemoryDataset::new(0));
    let store = RdfWorldStore::new(ds);
    let init_ttl = r#"
@prefix ex: <urn:test:rdf22c:> .
@prefix cog: <urn:rena:cognition:> .
ex:hero a ex:Actor ; ex:location ex:town .
ex:villain ex:secretIdentity "shadow_lord" ; cog:visibility "private" .
"#;
    let h0 = store
        .init_branch_from_turtle("w", "main", init_ttl.as_bytes(), None)
        .unwrap();

    // Register pure RDF 1.1 scoped alias (no bare unscoped leak!).
    let count = store
        .register_scoped_entity_aliases(
            "w",
            "main",
            &[
                ScopedAliasEntry {
                    canonical_iri: "urn:test:rdf22c:villain".into(),
                    alias_text: "蒙面刺客".into(),
                    min_reveal_cursor: Some(5),
                    event_id: Some("ev_unmask".into()),
                    visible_to: BTreeSet::new(),
                },
                ScopedAliasEntry {
                    canonical_iri: "urn:test:rdf22c:hero".into(),
                    alias_text: "白衣剑客".into(),
                    min_reveal_cursor: Some(1),
                    event_id: None,
                    visible_to: BTreeSet::from(["urn:test:rdf22c:hero".to_string()]),
                },
            ],
        )
        .unwrap();
    assert_eq!(count, 2);
    // Unscoped EntityAliasIndex does NOT expose scoped aliases globally.
    assert!(store.load_alias_index("w", "main").unwrap().is_empty());

    let scoped = store.read_scoped_aliases("w", "main").unwrap();
    assert_eq!(scoped.len(), 2);
    let prefixes = PrefixMap::with_standard_defaults();

    // Reader at cursor=2 (missing ev_unmask & visible_to=hero excluded):
    let (idx_r2, hid_r2) = filter_scoped_aliases(
        &scoped,
        &PerspectiveSpec::Reader {
            reveal_cursor: 2,
            revealed_events: BTreeSet::new(),
        },
        Some(&BTreeSet::new()),
        &prefixes,
    );
    assert!(idx_r2.is_empty());
    assert!(hid_r2.contains("蒙面刺客"));
    assert!(hid_r2.contains("白衣剑客"));

    // Reader at cursor=5 with ev_unmask in revealed events sees "蒙面刺客", still hides hero-only alias!
    let (idx_r5, hid_r5) = filter_scoped_aliases(
        &scoped,
        &PerspectiveSpec::Reader {
            reveal_cursor: 5,
            revealed_events: BTreeSet::from(["ev_unmask".into()]),
        },
        Some(&BTreeSet::from(["ev_unmask".into()])),
        &prefixes,
    );
    assert_eq!(
        idx_r5.resolve("蒙面刺客", &prefixes).as_deref(),
        Some("urn:test:rdf22c:villain")
    );
    assert!(idx_r5.resolve("白衣剑客", &prefixes).is_none());
    assert!(hid_r5.contains("白衣剑客"));

    // Commit event with explicit reveal_cursor=5 -> verify codec round-trip + revert sync!
    let s_town = Term::NamedNode(NamedNode::new("urn:test:rdf22c:town"));
    let p_note = NamedNode::new("urn:test:rdf22c:rumor");
    let o_note = Term::Literal(Literal {
        lexical: "unmask_clue".into(),
        datatype: None,
        lang: None,
        dir: None,
    });
    let d1 = WorldDelta {
        world_id: "w".into(),
        branch_id: "main".into(),
        new_time: Some(1.0),
        quad_inserts: vec![Quad::triple(s_town, p_note, o_note)],
        events: vec![CommittedEvent {
            event_id: "ev_unmask".into(),
            kind: "ex:Unmask".into(),
            time: 1.0,
            target_entity: "urn:test:rdf22c:villain".into(),
            cause_ref: Some("urn:test:rdf22c:hero".into()),
            summary: "unmasked".into(),
            head_digest: String::new(),
            visibility: EventVisibility::PublicByExposure,
            reveal_cursor: Some(5),
        }],
        reveal_cursor: Some(5),
        ..Default::default()
    };
    let meta1 = StepReceiptMeta {
        operation_id: "op-unmask".into(),
        actor: Some("urn:test:rdf22c:hero".into()),
        cause: "unmask".into(),
    };
    let mut rec1 = IntentRecord::new(
        0,
        "op-unmask",
        Some("urn:test:rdf22c:hero".into()),
        "unmask",
        IntentKind::Mutate {
            deletes: Vec::new(),
            inserts: d1.quad_inserts.iter().map(IntentQuad::from_quad).collect(),
            cognition_adds: Vec::new(),
        },
    );
    rec1.reveal_cursor = Some(5);
    let env1 = WorldCommitEnvelope::from_delta(d1, meta1).with_intent(rec1);
    let receipt1 = store.commit_envelope(&h0, &env1).unwrap();

    // Snapshot decoded event carries reveal_cursor=5!
    let snap = store.snapshot(&"w".into(), &"main".into()).unwrap();
    assert_eq!(snap.events()[0].reveal_cursor, Some(5));

    // Fork branch: forked child has branch_intents() empty (for Canonize), while branch_replay_log() preserves genesis + inherited entry!
    let _fh = store
        .fork_branch(&"w".into(), &"main".into(), &"whatif".into())
        .unwrap();
    assert!(store
        .branch_intents(&"w".into(), &"whatif".into())
        .unwrap()
        .is_empty());
    let child_log: BranchReplayLog = store
        .branch_replay_log(&"w".into(), &"whatif".into())
        .unwrap();
    assert!(child_log.genesis.is_some());
    assert_eq!(child_log.entries.len(), 1);
    assert!(child_log.entries[0].inherited);
    assert_eq!(child_log.entries[0].reveal_cursor, Some(5));

    // Fork preserves scoped aliases!
    assert_eq!(store.read_scoped_aliases("w", "whatif").unwrap().len(), 2);

    // Revert on main pops IntentRecord from replay log cleanly!
    store
        .revert_commit(
            &"w".into(),
            &"main".into(),
            receipt1.exec_id.as_deref().unwrap(),
            None,
            None,
        )
        .unwrap();
    let after_revert = store
        .branch_replay_log(&"w".into(), &"main".into())
        .unwrap();
    assert!(after_revert.genesis.is_some());
    assert!(after_revert.entries.is_empty());
}
