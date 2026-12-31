use rena_lo_spi::{
    is_rmeta_iri, AblateParam, AblationSpec, JsonTerm, JsonTripleTerm, LoFeedEventPayload,
    MetaBindings, ALL_RMETA_VOCAB_IRIS, DEFAULT_EXPOSURE_MAX_FANOUT,
    HARD_CEILING_EXPOSURE_MAX_FANOUT, LO_SYS_ACTIVE_EPOCH, LO_SYS_NS, RMETA_NS,
    RMETA_SHAPES_TTL_RAW, RMETA_TTL_RAW,
};
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::BTreeSet;
use std::sync::Arc;

#[test]
fn rmeta_ttl_and_rust_vocab_have_zero_symmetric_difference() {
    let parser = TurtleParser;
    let quads: Vec<_> = parser
        .parse(RMETA_TTL_RAW.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("rmeta.ttl must parse cleanly under RDF 1.2 Turtle");
    assert!(!quads.is_empty());

    let mut ttl_subjects = BTreeSet::new();
    for q in &quads {
        if let Term::NamedNode(n) = &q.s {
            if n.0.starts_with(RMETA_NS) {
                ttl_subjects.insert(n.0.clone());
            }
        }
    }

    let rust_subjects: BTreeSet<String> = ALL_RMETA_VOCAB_IRIS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(
        ALL_RMETA_VOCAB_IRIS.len(),
        36,
        "rmeta.ttl v2 must declare exactly 36 pure meta terms"
    );
    assert_eq!(
        ALL_RMETA_VOCAB_IRIS.len(),
        rust_subjects.len(),
        "ALL_RMETA_VOCAB_IRIS must not contain duplicates"
    );

    let missing_in_rust: Vec<_> = ttl_subjects.difference(&rust_subjects).cloned().collect();
    let missing_in_ttl: Vec<_> = rust_subjects.difference(&ttl_subjects).cloned().collect();
    assert!(
        missing_in_rust.is_empty() && missing_in_ttl.is_empty(),
        "S_ttl Δ S_rust must be empty; missing_in_rust={missing_in_rust:?}, missing_in_ttl={missing_in_ttl:?}"
    );
}

#[test]
fn rmeta_shapes_ttl_parses_and_lo_sys_namespace_is_isolated() {
    let parser = TurtleParser;
    let shapes_quads: Vec<_> = parser
        .parse(RMETA_SHAPES_TTL_RAW.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("rmeta-shapes.ttl must parse cleanly");
    assert!(!shapes_quads.is_empty());

    // 内部控制命名空间严禁与公共 rmeta: 交叉污染
    assert!(LO_SYS_ACTIVE_EPOCH.starts_with(LO_SYS_NS));
    assert!(!is_rmeta_iri(LO_SYS_ACTIVE_EPOCH));
    assert!(!ALL_RMETA_VOCAB_IRIS.contains(&LO_SYS_ACTIVE_EPOCH));
}

#[test]
fn ablation_spec_10_bit_order_is_locked() {
    assert_eq!(AblationSpec::default().ablation_mask_bits(), 0);
    let checks: Vec<(AblationSpec, u16)> = vec![
        (
            AblationSpec {
                disable_epistemic_mask: true,
                ..Default::default()
            },
            1 << 0,
        ),
        (
            AblationSpec {
                disable_srl_rules: true,
                ..Default::default()
            },
            1 << 1,
        ),
        (
            AblationSpec {
                disable_shacl_scope_window: true,
                ..Default::default()
            },
            1 << 2,
        ),
        (
            AblationSpec {
                disable_open_collapse: true,
                ..Default::default()
            },
            1 << 3,
        ),
        (
            AblationSpec {
                disable_default_conflict_eliminator: true,
                ..Default::default()
            },
            1 << 4,
        ),
        (
            AblationSpec {
                disable_ppr_awaken: true,
                ..Default::default()
            },
            1 << 5,
        ),
        (
            AblationSpec {
                disable_dual_focus_bridge: true,
                ..Default::default()
            },
            1 << 6,
        ),
        (
            AblationSpec {
                disable_salience_weighting: true,
                ..Default::default()
            },
            1 << 7,
        ),
        (
            AblationSpec {
                disable_open_facts_overlay: true,
                ..Default::default()
            },
            1 << 8,
        ),
        (
            AblationSpec {
                excluded_signal_facets: ["https://example.org/ns#f1".to_string()].into(),
                ..Default::default()
            },
            1 << 9,
        ),
    ];
    for (spec, expected_bit) in checks {
        assert_eq!(spec.ablation_mask_bits(), expected_bit);
    }

    let parsed_bool: AblateParam = serde_json::from_str("true").unwrap();
    assert_eq!(parsed_bool, AblateParam::Bool(true));
}

#[test]
fn json_term_roundtrips_nested_triple_term_and_dir_literal() {
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/s")),
        NamedNode::new("https://example.org/p"),
        Term::Literal(Literal {
            lexical: "secret".into(),
            datatype: None,
            lang: Some("zh".into()),
            dir: Some(BaseDir::Ltr),
        }),
    );
    let outer = Term::Triple(Arc::new(TripleTerm::new(
        Term::BlankNode("b1".into()),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        Term::Triple(Arc::new(inner)),
    )));

    let dto = JsonTerm::from_rdf_term(&outer);
    let json = serde_json::to_string(&dto).unwrap();
    assert!(json.contains("\"kind\":\"triple\""));
    assert!(json.contains("\"dir\":\"ltr\""));
    let back_dto: JsonTerm = serde_json::from_str(&json).unwrap();
    assert_eq!(back_dto, dto);
    assert_eq!(back_dto.to_rdf_term().unwrap(), outer);

    let feed = LoFeedEventPayload::FeedGapCompacted {
        requested_since: 5,
        oldest_retained_generation: 20,
    };
    let feed_json = serde_json::to_string(&feed).unwrap();
    assert!(feed_json.contains("\"requested_since\":5"));
    assert!(feed_json.contains("\"oldest_retained_generation\":20"));

    // Verify JsonTripleTerm nested subject JSON shape
    let jt = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: "https://example.org/a".into(),
        },
        p: "https://example.org/rel".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/b".into(),
        },
    };
    assert!(serde_json::to_string(&jt).unwrap().contains("\"value\""));
}

#[test]
fn meta_bindings_fanout_and_bridgeable_guards_work() {
    let mut mb = MetaBindings::default();
    assert_eq!(
        mb.effective_max_fanout("https://example.org/org", &[]),
        DEFAULT_EXPOSURE_MAX_FANOUT
    );
    mb.explicit_max_fanout
        .insert("https://example.org/org".into(), 999);
    assert_eq!(
        mb.effective_max_fanout("https://example.org/org", &[]),
        HARD_CEILING_EXPOSURE_MAX_FANOUT
    );
    mb.unbridgeable_iris
        .insert("https://example.org/PublicHall".into());
    assert!(!mb.is_bridgeable(
        "https://example.org/hall1",
        &["https://example.org/PublicHall".into()]
    ));
}

#[test]
fn carbon_bug2_bug3_lo_ref_branch_head_cache_key_cursor_and_7_feed_events() {
    use rena_lo_spi::{LoRef, SnapshotCacheKey};

    // Bug 2: LoRef::Branch.head uses String ("v2:...") matching ON-HDS HeadDigest
    let branch_ref = LoRef::Branch {
        name: "alt_chapter_5".into(),
        head: Some("v2:0123456789abcdef".into()),
    };
    let branch_json = serde_json::to_string(&branch_ref).unwrap();
    assert!(branch_json.contains("\"head\":\"v2:0123456789abcdef\""));
    let back: LoRef = serde_json::from_str(&branch_json).unwrap();
    assert_eq!(back, branch_ref);

    // Bug 3: SnapshotCacheKey includes cursor so replay at different chapters cannot collide
    let k1 = SnapshotCacheKey {
        dataset_incarnation: 1,
        state_generation: 42,
        schema_epoch: 2,
        cursor: 10,
        ablation_mask_bits: 0,
        delta_digest: None,
    };
    let mut k2 = k1.clone();
    k2.cursor = 25;
    assert_ne!(k1, k2);

    // All 7 domain-neutral LoFeedEventPayload variants carry `event_kind` tag and exact fields
    let events: Vec<(LoFeedEventPayload, &str)> = vec![
        (
            LoFeedEventPayload::CanonicalUpdated {
                touched_graphs: [("urn:default".to_string(), 7)].into_iter().collect(),
            },
            "canonical_updated",
        ),
        (
            LoFeedEventPayload::SlotForced {
                slot_iri: "https://example.org/slot1".into(),
                remaining_candidates: vec![JsonTerm::Iri {
                    value: "https://example.org/candA".into(),
                }],
                keep_open: 1,
                exhausted: false,
            },
            "slot_forced",
        ),
        (
            LoFeedEventPayload::SchemaGrowthCandidate {
                predicate_iri: "https://example.org/newProp".into(),
                observed_count: 12,
            },
            "schema_growth_candidate",
        ),
        (
            LoFeedEventPayload::CursorReconciled {
                cursor_watermark: 49,
                truncated_open_slots: 2,
                truncated_open_facts: 3,
                reset_tension_entries: 5,
            },
            "cursor_reconciled",
        ),
        (
            LoFeedEventPayload::EpochSwitched {
                new_epoch: 3,
                previous_epoch: 2,
                activated_at_state_gen: 100,
            },
            "epoch_switched",
        ),
        (
            LoFeedEventPayload::AssertionsReclassified {
                reclassify_tx_id: "rc-1".into(),
                cursor: 42,
                retracted_count: 1,
                belief_records_added: 2,
            },
            "assertions_reclassified",
        ),
        (
            LoFeedEventPayload::FeedGapCompacted {
                requested_since: 5,
                oldest_retained_generation: 20,
            },
            "feed_gap_compacted",
        ),
    ];
    for (ev, expected_kind) in events {
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["event_kind"], expected_kind);
        let roundtrip: LoFeedEventPayload = serde_json::from_value(v).unwrap();
        assert_eq!(roundtrip, ev);
    }
}
