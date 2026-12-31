use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{SpiError, StepReceiptMeta, WorldDelta, WorldStore};
use rena_world_store_mem::MemoryWorldStore;

#[test]
fn loads_turtle_partitions_cognition_and_enforces_cas_and_cow_isolation() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix gd: <urn:rena:benchmark:guandu:> .
@prefix cog: <urn:rena:cognition:> .

gd:CampA a gd:MilitaryCamp ;
    gd:grainStock "18000.0"^^xsd:double .

gd:Claim1 a cog:Claim ;
    cog:about gd:Depot1 ;
    cog:worldTruth "T" .

gd:EpXu a cog:Assertion ;
    cog:holder gd:Xu ;
    cog:kind "Knowledge" ;
    cog:claim gd:Claim1 ;
    cog:truth "T" .
"#;

    let store = MemoryWorldStore::new();
    let head0 = store
        .init_branch_from_turtle("w1", "main", ttl, None)
        .expect("init main branch");

    let snap_main = store.snapshot(&"w1".into(), &"main".into()).unwrap();
    assert!(snap_main.cognition_for(&"gd:Xu".into()).len() == 1);
    assert!(snap_main.cognition_for(&"gd:Cao".into()).is_empty());

    // Scratch mutation leaves main branch completely untouched.
    let mut scratch = store.fork_scratch(snap_main.as_ref()).unwrap();
    let delta = WorldDelta {
        world_id: "w1".into(),
        branch_id: "main".into(),
        new_time: Some(1.0),
        quad_deletes: vec![],
        quad_inserts: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:CampA")),
            NamedNode::new("urn:rena:benchmark:guandu:tag"),
            Term::NamedNode(NamedNode::new("urn:rena:benchmark:guandu:Panicking")),
        )],
        cognition_adds: vec![],
        threshold_updates: Default::default(),
        events: vec![],
        ..WorldDelta::default()
    };
    scratch.apply_delta(&delta).unwrap();
    assert_eq!(scratch.view().current_time(), 1.0);
    assert_eq!(
        store
            .snapshot(&"w1".into(), &"main".into())
            .unwrap()
            .current_time(),
        0.0
    );

    // Parallel branch fork + CAS commit on fork leaves main at head0.
    let fork_head = store
        .fork_branch(&"w1".into(), &"main".into(), &"alt".into())
        .unwrap();
    let mut alt_delta = delta.clone();
    alt_delta.branch_id = "alt".into();
    let receipt = store
        .commit_cas(
            &fork_head,
            &alt_delta,
            &StepReceiptMeta {
                operation_id: "op-1".into(),
                actor: None,
                cause: "test".into(),
            },
        )
        .unwrap();
    assert_ne!(receipt.new_head, fork_head);

    // Stale CAS must fail with CasConflict.
    let stale_err = store
        .commit_cas(
            &fork_head,
            &alt_delta,
            &StepReceiptMeta {
                operation_id: "op-2".into(),
                actor: None,
                cause: "stale".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(stale_err, SpiError::CasConflict { .. }));

    // Main branch remains completely untouched.
    assert!(head0.starts_with("v2:"));
    assert_eq!(
        store
            .snapshot(&"w1".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &head0
    );
}

#[test]
fn memory_store_branch_mechanism_isolation_and_head_digest_update() {
    use rena_world_spi::{ClockSpec, DimensionsSpec, MechanismBundle};
    let ttl = br#"
@prefix gd: <urn:rena:benchmark:guandu:> .
gd:CampA a gd:MilitaryCamp .
"#;
    let mk_bundle = |id: &str| MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: id.into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    let h_main = store
        .init_branch_from_turtle("w_mem", "main", ttl, Some(mk_bundle("v1")))
        .unwrap();
    let h_fork = store
        .fork_branch(&"w_mem".into(), &"main".into(), &"whatif".into())
        .unwrap();
    let receipt = store
        .commit_cas(
            &h_fork,
            &WorldDelta {
                world_id: "w_mem".into(),
                branch_id: "whatif".into(),
                updated_mechanisms: Some(mk_bundle("v2")),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-mem-mech".into(),
                actor: None,
                cause: "tier2".into(),
            },
        )
        .unwrap();
    assert!(h_main.starts_with("v2:"));
    assert!(h_fork.starts_with("v2:"));
    assert!(receipt.new_head.starts_with("v2:"));
    assert_ne!(receipt.new_head, h_fork);
    let main_snap = store.snapshot(&"w_mem".into(), &"main".into()).unwrap();
    assert_eq!(main_snap.head_digest(), &h_main);
    assert_eq!(
        main_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v1")
    );
    let whatif_snap = store.snapshot(&"w_mem".into(), &"whatif".into()).unwrap();
    assert_eq!(
        whatif_snap.mechanisms().map(|m| m.benchmark_id.as_str()),
        Some("v2")
    );
    assert!(whatif_snap.schema_digest().is_some());
    assert_ne!(main_snap.schema_digest(), whatif_snap.schema_digest());
    let whatif_scratch = store.fork_scratch(whatif_snap.as_ref()).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &whatif_snap.mechanisms_arc().unwrap(),
        &whatif_scratch.view().mechanisms_arc().unwrap(),
    ));
}

#[test]
fn memory_store_enforces_monotonic_branch_time_allows_equal_rejects_regression() {
    let store = MemoryWorldStore::new();
    let h0 = store
        .init_branch_from_turtle(
            "wm",
            "main",
            b"@prefix ex: <urn:test:> .\nex:a ex:p \"1\" .\n",
            None,
        )
        .unwrap();
    let r1 = store
        .commit_cas(
            &h0,
            &WorldDelta {
                world_id: "wm".into(),
                branch_id: "main".into(),
                new_time: Some(3.0),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-1".into(),
                actor: None,
                cause: "adv".into(),
            },
        )
        .unwrap();
    let r2 = store
        .commit_cas(
            &r1.new_head,
            &WorldDelta {
                world_id: "wm".into(),
                branch_id: "main".into(),
                new_time: Some(3.0),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-2".into(),
                actor: None,
                cause: "eq".into(),
            },
        )
        .unwrap();
    let back = store
        .commit_cas(
            &r2.new_head,
            &WorldDelta {
                world_id: "wm".into(),
                branch_id: "main".into(),
                new_time: Some(2.5),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "op-3".into(),
                actor: None,
                cause: "back".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(back, SpiError::PolicyError(_)));
}

#[test]
fn issue_119_nonascii_prefix_and_unknown_prefix_do_not_panic() {
    use rena_world_store_mem::{extract_turtle_prefixes, parse_turtle_world};

    // Exact run2 ch13 sample lines including `绳:窖底引绳` where byte index 6 splits `'窖'`.
    let bad_ttl = concat!(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n",
        "@prefix bp: <http://example.org/bellpact_ext#> .\n",
        "bp:CryptVault bp:lantern_oil 12.0 .\n",
        "prefix_foo:bar rdfs:label \"ascii curie starting with prefix\"@zh .\n",
        "碑文:癸水归槽 rdfs:comment \"沈砚在窖底反砌青石碑末发现浅刻八字听钟九响癸水归槽\"@zh .\n",
        "机关:九凹石匣 rdfs:comment \"碑座下石匣有九个北斗浅凹\"@zh .\n",
        "绳:窖底引绳 rdfs:comment \"钟绳带窖泥腥穿过地板从窖底引上已沉七寸\"@zh .\n",
        "萧循:正堂念油数 rdfs:comment \"萧循在正堂朗声念油数封条交割日期未下过窖\"@zh .\n",
    );

    let extracted = extract_turtle_prefixes(bad_ttl);
    assert!(
        !extracted.prefixes.contains_key("prefix_foo"),
        "prefix_foo:bar must not be misparsed as PREFIX directive"
    );

    let err = parse_turtle_world(bad_ttl.as_bytes()).unwrap_err();
    assert!(
        matches!(err, SpiError::ParseError(_)),
        "expected ParseError for undeclared non-ASCII prefix, got {err:?}"
    );

    // Declared non-ASCII prefix (both `@prefix` and `PREFIX`) parses cleanly.
    let ok_ttl = concat!(
        "@prefix 碑文: <http://example.org/stele#> .\n",
        "PREFIX 机关: <http://example.org/mech#>\n",
        "碑文:癸水归槽 机关:触发 \"九响\"@zh .\n",
    );
    let ok_prefixes = extract_turtle_prefixes(ok_ttl);
    assert_eq!(
        ok_prefixes.prefixes.get("碑文").map(String::as_str),
        Some("http://example.org/stele#")
    );
    assert_eq!(
        ok_prefixes.prefixes.get("机关").map(String::as_str),
        Some("http://example.org/mech#")
    );
    let parsed = parse_turtle_world(ok_ttl.as_bytes()).unwrap();
    assert_eq!(parsed.state_triples.len(), 1);
}

#[test]
fn t03_mem_apply_delta_and_commit_cas_reject_empty_or_duplicate_event_id_atomically() {
    use rena_world_spi::CommittedEvent;
    let store = MemoryWorldStore::new();
    let h0 = store
        .init_branch_from_turtle(
            "w_ev",
            "main",
            b"@prefix ex: <urn:test:ev:> .\nex:a ex:p ex:v0 .\n",
            None,
        )
        .unwrap();

    let mk_ev = |id: &str| CommittedEvent {
        event_id: id.into(),
        kind: "action:Ping".into(),
        time: 0.0,
        target_entity: "urn:test:ev:a".into(),
        ..Default::default()
    };
    let d1 = WorldDelta {
        world_id: "w_ev".into(),
        branch_id: "main".into(),
        quad_inserts: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("urn:test:ev:a")),
            NamedNode::new("urn:test:ev:step"),
            Term::NamedNode(NamedNode::new("urn:test:ev:one")),
        )],
        events: vec![mk_ev("ev-a")],
        ..Default::default()
    };
    let h1 = store
        .commit_cas(
            &h0,
            &d1,
            &StepReceiptMeta {
                operation_id: "op1".into(),
                actor: None,
                cause: "first".into(),
            },
        )
        .unwrap()
        .new_head;

    for (label, evs) in [
        ("dup-existing", vec![mk_ev("ev-a")]),
        ("empty-id", vec![mk_ev("")]),
        ("intra-dup", vec![mk_ev("ev-b"), mk_ev("ev-b")]),
    ] {
        let bad = WorldDelta {
            world_id: "w_ev".into(),
            branch_id: "main".into(),
            new_time: Some(2.0),
            quad_inserts: vec![Quad::triple(
                Term::NamedNode(NamedNode::new("urn:test:ev:a")),
                NamedNode::new("urn:test:ev:poison"),
                Term::NamedNode(NamedNode::new("urn:test:ev:bad")),
            )],
            events: evs,
            ..Default::default()
        };
        let err = store
            .commit_cas(
                &h1,
                &bad,
                &StepReceiptMeta {
                    operation_id: label.into(),
                    actor: None,
                    cause: label.into(),
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, SpiError::PolicyError(_)),
            "case {label} expected PolicyError, got {err:?}"
        );
        let mut scratch = store
            .fork_scratch(
                store
                    .snapshot(&"w_ev".into(), &"main".into())
                    .unwrap()
                    .as_ref(),
            )
            .unwrap();
        assert!(matches!(
            scratch.apply_delta(&bad),
            Err(SpiError::PolicyError(_))
        ));
        assert_eq!(scratch.view().head_digest(), &h1);
        assert_eq!(scratch.view().current_time(), 0.0);
        assert_eq!(scratch.view().events().len(), 1);
    }
    let final_snap = store.snapshot(&"w_ev".into(), &"main".into()).unwrap();
    assert_eq!(final_snap.head_digest(), &h1);
    assert_eq!(final_snap.events().len(), 1);
}
