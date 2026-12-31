use rena_lo_engine::{
    append_feed_events_in_tx, append_feed_events_in_tx_with_floor, execute_reconcile,
    prepare_open_and_facts_on_commit, query_feed_snapshot, BuiltInOpenLifecycleReconciler,
    FeedCatchupMemo, SchemaEpochService, SchemaLoadOptions,
};
use rena_lo_ops::{serialize_open_slot_record, DefaultConflictEliminator, MetaOntologyIndex};
use rena_lo_spi::{
    AblationSpec, AuthorityMode, JsonTerm, LoError, LoFeedEventDto, LoFeedEventPayload,
    OpenLifecycleStatus, OpenQuotaConfig, OpenSlotRecord, ReconcileMode, ReconcileRequestDto,
    LO_CONTROL_GRAPH, LO_FEED_GRAPH, LO_OPEN_SLOTS_GRAPH, LO_SYS_FEED_CURSOR,
    LO_SYS_FEED_EVENT_KIND, LO_SYS_FEED_GENERATION, LO_SYS_FEED_PAYLOAD_JSON, LO_SYS_FEED_TS_MS,
    LO_SYS_LAST_PERSISTED_FEED_GEN, LO_SYS_MIN_RETAINED_FEED_GEN, RMETA_BELIEF, RMETA_FALSE,
    RMETA_HOLDER, RMETA_WORLD_TRUTH,
};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{Literal, NamedNode, Quad, Term, XSD_STRING};
use rena_rdf::TripleTerm;
use rena_sparql::execute_update;
use rena_sparql::parser::parse_update;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

const WAVE35_EPOCH_SCHEMA_TTL: &str = r#"
@prefix ex: <https://example.org/w35#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .

ex:Actor a owl:Class ; rdfs:subClassOf rmeta:Perspective .
ex:Suspect a owl:Class .
ex:AlibiProven a owl:Class ; owl:disjointWith ex:Suspect .
ex:funcSlot a owl:FunctionalProperty .
ex:funcSlot2 a owl:FunctionalProperty .
ex:culprit a owl:FunctionalProperty ; rdfs:range ex:Suspect .
"#;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn plain(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn typed(s: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: Some(nn(dt)),
        lang: None,
        dir: None,
    })
}

fn uint_lit(n: u64) -> Term {
    typed(&n.to_string(), "http://www.w3.org/2001/XMLSchema#integer")
}

fn qg(g: Option<&str>, s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: g.map(nn),
        s,
        p: nn(p),
        o,
    }
}

fn count_slot_forced(events: &[LoFeedEventDto]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e.payload, LoFeedEventPayload::SlotForced { .. }))
        .count()
}

fn count_canonical_updated(events: &[LoFeedEventDto]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e.payload, LoFeedEventPayload::CanonicalUpdated { .. }))
        .count()
}

fn fresh_mode_u_dataset(graphs: &[&str]) -> (MemoryDataset, SchemaEpochService) {
    let ds = MemoryDataset::new(1);
    let svc = SchemaEpochService::new();
    svc.boot_self_check().unwrap();
    let opts = SchemaLoadOptions {
        authority_mode: Some(AuthorityMode::Upstream),
        canonical_graphs: Some(graphs.iter().map(|s| (*s).to_string()).collect()),
        require_precondition: false,
    };
    svc.publish_epoch_with_options(
        &ds,
        1,
        "w35",
        WAVE35_EPOCH_SCHEMA_TTL.as_bytes(),
        RdfFormat::Turtle,
        false,
        None,
        &opts,
    )
    .unwrap();
    (ds, svc)
}

fn insert_quads(ds: &MemoryDataset, quads: Vec<Quad>) {
    let mut tx = ds.begin_write().unwrap();
    for q in quads {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn t_final_01_no_slot_ten_scenarios_emit_zero_slot_forced() {
    let g1 = "https://example.org/g1";
    let g2 = "https://example.org/g2";
    let xsd_int = "http://www.w3.org/2001/XMLSchema#integer";
    let owl_same_as = "http://www.w3.org/2002/07/owl#sameAs";

    // S1: single graph functional property with two IRIs, NO rmeta:Open slot
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1, g2]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:1"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:a"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:1"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:b"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into(), g2.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S1 functional dual IRI without Open slot must emit 0 SlotForced"
        );
        assert!(count_canonical_updated(&page.events) >= 1);
    }

    // S2: two string literals on functional property without Open slot
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:2"),
                    "https://example.org/w35#funcSlot",
                    plain("alpha"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:2"),
                    "https://example.org/w35#funcSlot",
                    plain("beta"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S2 dual string literals must emit 0 SlotForced"
        );
    }

    // S3: equivalent numeric lexical forms "01"^^xsd:integer vs "1"^^xsd:integer
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:3"),
                    "https://example.org/w35#funcSlot",
                    typed("01", xsd_int),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:3"),
                    "https://example.org/w35#funcSlot",
                    typed("1", xsd_int),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S3 lexical 01 vs 1 must emit 0 SlotForced"
        );
    }

    // S4: owl:sameAs aliased dual IRIs on functional property
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:4"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:entity:A"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:4"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:entity:B"),
                ),
                qg(
                    Some(g1),
                    iri("urn:entity:A"),
                    owl_same_as,
                    iri("urn:entity:B"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S4 owl:sameAs dual IRIs must emit 0 SlotForced"
        );
    }

    // S5: dual values across g1 and g2 canonical named graphs
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1, g2]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:5"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:g1"),
                ),
                qg(
                    Some(g2),
                    iri("urn:s:5"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:g2"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into(), g2.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S5 cross-graph functional values must emit 0 SlotForced"
        );
    }

    // S6: non-functional multi-value property
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:6"),
                    "https://example.org/w35#nonFunc",
                    plain("x"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:6"),
                    "https://example.org/w35#nonFunc",
                    plain("y"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S6 non-functional property must emit 0 SlotForced"
        );
    }

    // S7: unrelated update after dual functional values already exist must NOT keep emitting SlotForced
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:7"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:1"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:7"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:2"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let p1 = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&p1.events),
            0,
            "S7 first poll must emit 0 SlotForced"
        );
        insert_quads(
            &ds,
            vec![qg(
                Some(g1),
                iri("urn:other"),
                "https://example.org/w35#note",
                plain("hi"),
            )],
        );
        let p2 = query_feed_snapshot(
            &ds,
            1,
            Some(p1.latest_generation),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            101,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&p2.events),
            0,
            "S7 subsequent unrelated poll must emit 0 SlotForced"
        );
    }

    // S8: default graph + named canonical graph split functional values
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        insert_quads(
            &ds,
            vec![
                qg(
                    None,
                    iri("urn:s:8"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:def"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:8"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v:named"),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S8 default+named functional values must emit 0 SlotForced"
        );
    }

    // S9: RDF 1.2 TripleTerm + plain literal typed vs simple ("x" vs "x"^^xsd:string) + BNode
    {
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        let tt1 = Term::Triple(Arc::new(TripleTerm::new(
            iri("urn:a"),
            nn("urn:p"),
            iri("urn:b"),
        )));
        insert_quads(
            &ds,
            vec![
                qg(
                    Some(g1),
                    iri("urn:s:9"),
                    "https://example.org/w35#funcSlot",
                    tt1,
                ),
                qg(
                    Some(g1),
                    iri("urn:s:9"),
                    "https://example.org/w35#funcSlot2",
                    plain("same"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:9"),
                    "https://example.org/w35#funcSlot2",
                    typed("same", XSD_STRING),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:9b"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:v1"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:9b"),
                    "https://example.org/w35#funcSlot",
                    Term::BlankNode("b1".into()),
                ),
            ],
        );
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S9 TripleTerm/BNode functional values must emit 0 SlotForced"
        );
    }

    // S10: persisted txid commit + canonical dual value without Open slot
    {
        let ds = MemoryDataset::new(1);
        let svc = SchemaEpochService::new();
        svc.boot_self_check().unwrap();
        let opts = SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            canonical_graphs: Some(vec![g1.into()]),
            require_precondition: false,
        };
        let ep = svc
            .publish_epoch_with_options(
                &ds,
                1,
                "w35",
                WAVE35_EPOCH_SCHEMA_TTL.as_bytes(),
                RdfFormat::Turtle,
                false,
                None,
                &opts,
            )
            .unwrap();
        {
            let mut tx = ds.begin_write().unwrap();
            let snap = ds.default_graph().unwrap();
            let txid = tx.pending_txid().unwrap_or(2);
            let delta = [
                qg(
                    Some(g1),
                    iri("urn:s:10"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:x"),
                ),
                qg(
                    Some(g1),
                    iri("urn:s:10"),
                    "https://example.org/w35#funcSlot",
                    iri("urn:y"),
                ),
            ];
            for q in &delta {
                tx.insert(q).unwrap();
            }
            let evs = prepare_open_and_facts_on_commit(
                tx.as_mut(),
                &snap,
                Some(&ep),
                &delta,
                &[],
                &OpenQuotaConfig::default(),
                1,
            )
            .unwrap();
            assert_eq!(
                evs.iter()
                    .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
                    .count(),
                0
            );
            append_feed_events_in_tx(
                tx.as_mut(),
                &snap,
                txid,
                None,
                100,
                &[LoFeedEventPayload::CanonicalUpdated {
                    touched_graphs: BTreeMap::from([(g1.to_string(), txid)]),
                }],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let memo = RwLock::new(FeedCatchupMemo::default());
        let page = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            128,
            None,
            &[g1.into()],
            Some(&ep),
            &memo,
            101,
        )
        .unwrap();
        assert_eq!(
            count_slot_forced(&page.events),
            0,
            "S10 persisted Mode R dual functional without Open slot must emit 0 SlotForced"
        );
    }
}

fn refute_quad(about: &str, prop: &str, cand: &str, reifier: &str) -> Vec<Quad> {
    let tt = Term::Triple(Arc::new(TripleTerm::new(iri(about), nn(prop), iri(cand))));
    vec![
        qg(
            None,
            iri(reifier),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
            iri(RMETA_BELIEF),
        ),
        qg(
            None,
            iri(reifier),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies",
            tt,
        ),
        qg(None, iri(reifier), RMETA_HOLDER, iri("urn:actor:judge")),
        qg(None, iri(reifier), RMETA_WORLD_TRUTH, iri(RMETA_FALSE)),
    ]
}

#[test]
fn t_final_01_real_open_slot_strict_crossing_and_exhausted() {
    let ds = MemoryDataset::new(1);
    let svc = SchemaEpochService::new();
    svc.boot_self_check().unwrap();
    let opts = SchemaLoadOptions {
        authority_mode: Some(AuthorityMode::Rena),
        canonical_graphs: None,
        require_precondition: false,
    };
    let ep = svc
        .publish_epoch_with_options(
            &ds,
            1,
            "w35",
            WAVE35_EPOCH_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &opts,
        )
        .unwrap();
    let idx: &MetaOntologyIndex = &ep.ontology_index;

    // 1. keep_open=0 with 1 remaining must stay Active (no .max(1))
    let k0_slot = OpenSlotRecord {
        slot_iri: "urn:slot:k0".into(),
        about: JsonTerm::Iri {
            value: "urn:case:0".into(),
        },
        on_property: "https://example.org/w35#culprit".into(),
        candidates: vec![JsonTerm::Iri {
            value: "urn:c:1".into(),
        }],
        keep_open: 0,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Active,
        created_cursor: 1,
        collapsed_value: None,
        collapsed_cursor: None,
        archived_cursor: None,
    };
    let (m0, s0) =
        DefaultConflictEliminator::evaluate_slot(&k0_slot, &[], idx, &AblationSpec::default());
    assert_eq!(
        s0,
        OpenLifecycleStatus::Active,
        "keep_open=0 with 1 remaining must stay Active (no .max(1))"
    );
    assert!(!m0.forced);
    assert!(!m0.exhausted);

    // 2. keep_open=2 crossing: 3->2 (Active, 0 SlotForced) -> 2->1 (Forced, exhausted=false, 1 SlotForced) -> 1->0 (Contradicted, exhausted=true, 0 dup SlotForced)
    let k2_slot = OpenSlotRecord {
        slot_iri: "urn:slot:k2".into(),
        about: JsonTerm::Iri {
            value: "urn:case:2".into(),
        },
        on_property: "https://example.org/w35#culprit".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "urn:c:1".into(),
            },
            JsonTerm::Iri {
                value: "urn:c:2".into(),
            },
            JsonTerm::Iri {
                value: "urn:c:3".into(),
            },
        ],
        keep_open: 2,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Active,
        created_cursor: 1,
        collapsed_value: None,
        collapsed_cursor: None,
        archived_cursor: None,
    };

    {
        let slot_quads = serialize_open_slot_record(&k2_slot);
        let mut tx = ds.begin_write().unwrap();
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &slot_quads,
            &[],
            &OpenQuotaConfig::default(),
            2,
        )
        .unwrap();
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
                .count(),
            0
        );
        tx.commit().unwrap();
    }

    // Prune c1 (3 -> 2): MUST remain Active and emit 0 SlotForced!
    {
        let r1 = refute_quad(
            "urn:case:2",
            "https://example.org/w35#culprit",
            "urn:c:1",
            "urn:ref:1",
        );
        let mut tx = ds.begin_write().unwrap();
        for q in &r1 {
            tx.insert(q).unwrap();
        }
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &r1,
            &[],
            &OpenQuotaConfig::default(),
            3,
        )
        .unwrap();
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
                .count(),
            0,
            "3->2 for keep_open=2 must stay Active and emit 0 SlotForced"
        );
        tx.commit().unwrap();
    }

    // Prune c2 (2 -> 1): first strict crossing before(2) >= keep_open(2) > after(1) -> emit 1 SlotForced { exhausted: false }
    {
        let r2 = refute_quad(
            "urn:case:2",
            "https://example.org/w35#culprit",
            "urn:c:2",
            "urn:ref:2",
        );
        let mut tx = ds.begin_write().unwrap();
        for q in &r2 {
            tx.insert(q).unwrap();
        }
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &r2,
            &[],
            &OpenQuotaConfig::default(),
            4,
        )
        .unwrap();
        let forced: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
            .collect();
        assert_eq!(forced.len(), 1, "2->1 must emit exactly 1 SlotForced");
        assert!(matches!(
            forced[0],
            LoFeedEventPayload::SlotForced { keep_open: 2, exhausted: false, remaining_candidates, .. }
                if remaining_candidates.len() == 1
        ));
        tx.commit().unwrap();
    }

    // Prune c3 (1 -> 0): Forced -> Contradicted must NOT emit a duplicate SlotForced!
    {
        let r3 = refute_quad(
            "urn:case:2",
            "https://example.org/w35#culprit",
            "urn:c:3",
            "urn:ref:3",
        );
        let mut tx = ds.begin_write().unwrap();
        for q in &r3 {
            tx.insert(q).unwrap();
        }
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &r3,
            &[],
            &OpenQuotaConfig::default(),
            5,
        )
        .unwrap();
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
                .count(),
            0,
            "1->0 after already Forced must NOT re-emit SlotForced"
        );
        tx.commit().unwrap();
    }

    // Direct 2->0 jump emits 1 SlotForced { exhausted: true }
    let direct_slot = OpenSlotRecord {
        slot_iri: "urn:slot:direct20".into(),
        about: JsonTerm::Iri {
            value: "urn:case:20".into(),
        },
        on_property: "https://example.org/w35#culprit".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "urn:c:a".into(),
            },
            JsonTerm::Iri {
                value: "urn:c:b".into(),
            },
        ],
        keep_open: 2,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Active,
        created_cursor: 2,
        collapsed_value: None,
        collapsed_cursor: None,
        archived_cursor: None,
    };
    {
        let sq = serialize_open_slot_record(&direct_slot);
        let mut tx = ds.begin_write().unwrap();
        let snap = ds.default_graph().unwrap();
        prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &sq,
            &[],
            &OpenQuotaConfig::default(),
            6,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    {
        let mut both = refute_quad(
            "urn:case:20",
            "https://example.org/w35#culprit",
            "urn:c:a",
            "urn:ref:20a",
        );
        both.extend(refute_quad(
            "urn:case:20",
            "https://example.org/w35#culprit",
            "urn:c:b",
            "urn:ref:20b",
        ));
        let mut tx = ds.begin_write().unwrap();
        for q in &both {
            tx.insert(q).unwrap();
        }
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &both,
            &[],
            &OpenQuotaConfig::default(),
            7,
        )
        .unwrap();
        let forced: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
            .collect();
        assert_eq!(forced.len(), 1, "direct 2->0 jump must emit 1 SlotForced");
        assert!(matches!(
            forced[0],
            LoFeedEventPayload::SlotForced { exhausted: true, remaining_candidates, .. }
                if remaining_candidates.is_empty()
        ));
        tx.commit().unwrap();
    }

    // Newly created slot already < keep_open(2) at creation must NOT emit SlotForced
    {
        let small_new = OpenSlotRecord {
            slot_iri: "urn:slot:smallnew".into(),
            about: JsonTerm::Iri {
                value: "urn:case:smallnew".into(),
            },
            on_property: "https://example.org/w35#culprit".into(),
            candidates: vec![JsonTerm::Iri {
                value: "urn:c:only".into(),
            }],
            keep_open: 2,
            collapse_guard: None,
            entangled_with: vec![],
            status: OpenLifecycleStatus::Active,
            created_cursor: 8,
            collapsed_value: None,
            collapsed_cursor: None,
            archived_cursor: None,
        };
        let sq = serialize_open_slot_record(&small_new);
        let mut tx = ds.begin_write().unwrap();
        let snap = ds.default_graph().unwrap();
        let ev = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep),
            &sq,
            &[],
            &OpenQuotaConfig::default(),
            8,
        )
        .unwrap();
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, LoFeedEventPayload::SlotForced { .. }))
                .count(),
            0,
            "newly created slot with initial candidates < keep_open must emit 0 SlotForced"
        );
        tx.commit().unwrap();
    }

    // Reconcile on pre-watermark Forced slot must NOT re-emit SlotForced
    let (ds_u, svc_u) = fresh_mode_u_dataset(&[]);
    let ep_u = svc_u.active_epoch(&ds_u, 1, "w35").unwrap().unwrap();
    let gate_u = rena_lo_spi::LoWriteGate::default();
    let pre_forced = OpenSlotRecord {
        slot_iri: "urn:slot:preforced".into(),
        about: JsonTerm::Iri {
            value: "urn:case:pf".into(),
        },
        on_property: "https://example.org/w35#culprit".into(),
        candidates: vec![JsonTerm::Iri {
            value: "urn:c:pf".into(),
        }],
        keep_open: 2,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Forced,
        created_cursor: 1,
        collapsed_value: None,
        collapsed_cursor: Some(3),
        archived_cursor: None,
    };
    {
        let mut tx = ds_u.begin_write().unwrap();
        for q in serialize_open_slot_record(&pre_forced) {
            tx.insert(&Quad {
                g: Some(nn(LO_OPEN_SLOTS_GRAPH)),
                s: q.s,
                p: q.p,
                o: q.o,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    execute_reconcile(
        &ds_u,
        &gate_u,
        &svc_u,
        &BuiltInOpenLifecycleReconciler,
        1,
        "w35",
        &ReconcileRequestDto {
            cursor_watermark: 5,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: Some("rec-preforced".into()),
        },
        None,
    )
    .unwrap();
    let memo_u = RwLock::new(FeedCatchupMemo::default());
    let page_u =
        query_feed_snapshot(&ds_u, 1, Some(0), 128, None, &[], Some(&ep_u), &memo_u, 200).unwrap();
    assert_eq!(
        count_slot_forced(&page_u.events),
        0,
        "reconcile must NOT re-emit SlotForced for pre-existing Forced slot before watermark"
    );
}

#[test]
fn t_final_02_single_tx_256_plus_never_swallows_next_tx_mode_u_and_mode_r() {
    let g1 = "https://example.org/g1";

    for n in [1usize, 254, 255, 256, 257, 1000] {
        // 1) Mode U SPARQL Update with n emergent predicates (3 facts each => n SchemaGrowthCandidate events)
        let (ds, svc) = fresh_mode_u_dataset(&[g1]);
        let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
        let memo = RwLock::new(FeedCatchupMemo::default());
        let p0 = query_feed_snapshot(
            &ds,
            1,
            Some(0),
            512,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            100,
        )
        .unwrap();
        let mut since = p0.latest_generation;

        let mut sparql1 = String::from("INSERT DATA { GRAPH <https://example.org/g1> {\n");
        for i in 0..n {
            let _ = writeln!(
                sparql1,
                "  <urn:s:{i}> <https://example.org/w35#em_{i}> \"a\", \"b\", \"c\" ."
            );
        }
        sparql1.push_str("} }");
        let upd1 = parse_update(&sparql1).unwrap();
        execute_update(&ds, &upd1).unwrap();

        let mut drained1 = Vec::new();
        for _ in 0..20 {
            let pg = query_feed_snapshot(
                &ds,
                1,
                Some(since),
                256,
                None,
                &[g1.into()],
                ep.as_deref(),
                &memo,
                101,
            )
            .unwrap();
            if pg.events.is_empty() {
                break;
            }
            since = pg.events.last().unwrap().generation;
            drained1.extend(pg.events);
        }
        assert!(
            drained1.len() > n,
            "n={n}: first tx expected at least {} events (CanonicalUpdated + {n} SchemaGrowthCandidate), got {}",
            n + 1,
            drained1.len()
        );

        let upd2 = parse_update("INSERT DATA { GRAPH <https://example.org/g1> { <urn:next> <https://example.org/w35#tag> \"after\" . } }").unwrap();
        execute_update(&ds, &upd2).unwrap();
        let pg2 = query_feed_snapshot(
            &ds,
            1,
            Some(since),
            512,
            None,
            &[g1.into()],
            ep.as_deref(),
            &memo,
            102,
        )
        .unwrap();
        assert!(
            pg2.events.iter().any(|e| matches!(e.payload, LoFeedEventPayload::CanonicalUpdated { .. })),
            "n={n}: next Mode U SPARQL Update after {n} events was SWALLOWED! since={since}, latest={}",
            pg2.latest_generation
        );

        // 2) Mode R persisted commit with n events followed by upstream SPARQL Update canonical write
        let (ds_r, svc_r) = fresh_mode_u_dataset(&[g1]);
        let ep_r = svc_r.active_epoch(&ds_r, 1, "w35").unwrap();
        let memo_r = RwLock::new(FeedCatchupMemo::default());
        {
            let mut tx = ds_r.begin_write().unwrap();
            let snap = ds_r.default_graph().unwrap();
            let txid = tx.pending_txid().unwrap_or(2);
            let payloads: Vec<LoFeedEventPayload> = (0..n)
                .map(|i| LoFeedEventPayload::SchemaGrowthCandidate {
                    predicate_iri: format!("https://example.org/w35#m_{i}"),
                    observed_count: 3,
                })
                .collect();
            append_feed_events_in_tx(tx.as_mut(), &snap, txid, None, 200, &payloads).unwrap();
            tx.commit().unwrap();
        }
        let mut since_r = 0u64;
        for _ in 0..20 {
            let pg = query_feed_snapshot(
                &ds_r,
                1,
                Some(since_r),
                256,
                None,
                &[g1.into()],
                ep_r.as_deref(),
                &memo_r,
                201,
            )
            .unwrap();
            if pg.events.is_empty() {
                break;
            }
            since_r = pg.events.last().unwrap().generation;
        }
        let upd_after_r = parse_update("INSERT DATA { GRAPH <https://example.org/g1> { <urn:after_r> <https://example.org/w35#tag> \"v\" . } }").unwrap();
        execute_update(&ds_r, &upd_after_r).unwrap();
        let pg_after_r = query_feed_snapshot(
            &ds_r,
            1,
            Some(since_r),
            512,
            None,
            &[g1.into()],
            ep_r.as_deref(),
            &memo_r,
            202,
        )
        .unwrap();
        assert!(
            pg_after_r.events.iter().any(|e| matches!(e.payload, LoFeedEventPayload::CanonicalUpdated { .. })),
            "n={n}: SPARQL Update after {n} persisted Mode R events was SWALLOWED! since={since_r}, latest={}",
            pg_after_r.latest_generation
        );
    }
}

#[test]
fn t_final_02_gap_compacted_limit_one_does_not_swallow_min_retained() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let feed_g = Some(LO_FEED_GRAPH);
    let ctrl_g = Some(LO_CONTROL_GRAPH);
    let ctrl_s = iri("urn:rena:lo:dataset");
    for g in [500u64, 501] {
        let subj = iri(&format!("urn:rena:lo:feed/event/{g:020}"));
        let json = serde_json::to_string(&LoFeedEventPayload::SchemaGrowthCandidate {
            predicate_iri: format!("urn:p:{g}"),
            observed_count: 3,
        })
        .unwrap();
        tx.insert(&qg(
            feed_g,
            subj.clone(),
            LO_SYS_FEED_GENERATION,
            uint_lit(g),
        ))
        .unwrap();
        tx.insert(&qg(
            feed_g,
            subj.clone(),
            LO_SYS_FEED_EVENT_KIND,
            plain("schema_growth_candidate"),
        ))
        .unwrap();
        tx.insert(&qg(
            feed_g,
            subj.clone(),
            LO_SYS_FEED_TS_MS,
            uint_lit(1000 + g),
        ))
        .unwrap();
        tx.insert(&qg(feed_g, subj.clone(), LO_SYS_FEED_CURSOR, uint_lit(1)))
            .unwrap();
        tx.insert(&qg(feed_g, subj, LO_SYS_FEED_PAYLOAD_JSON, plain(&json)))
            .unwrap();
    }
    tx.insert(&qg(
        ctrl_g,
        ctrl_s.clone(),
        LO_SYS_MIN_RETAINED_FEED_GEN,
        uint_lit(500),
    ))
    .unwrap();
    tx.insert(&qg(
        ctrl_g,
        ctrl_s,
        LO_SYS_LAST_PERSISTED_FEED_GEN,
        uint_lit(501),
    ))
    .unwrap();
    tx.commit().unwrap();

    let memo = RwLock::new(FeedCatchupMemo::default());
    let page1 = query_feed_snapshot(&ds, 1, Some(10), 1, None, &[], None, &memo, 2000).unwrap();
    assert!(page1.gap_compacted);
    assert!(page1.resync_required);
    assert_eq!(page1.resync_reason.as_deref(), Some("feed_gap_compacted"));
    assert!(page1.has_more);
    assert!(page1.next_cursor.is_some());
    assert_eq!(page1.events.len(), 1);
    assert!(matches!(
        page1.events[0].payload,
        LoFeedEventPayload::FeedGapCompacted {
            requested_since: 10,
            oldest_retained_generation: 500
        }
    ));
    let cursor_gen = page1.events[0].generation;
    assert_eq!(cursor_gen, 499);
    assert_eq!(page1.page_last_generation, 499);
    assert_eq!(page1.next_since, 499);

    let page2 = query_feed_snapshot(
        &ds,
        1,
        None,
        1,
        page1.next_cursor.as_deref(),
        &[],
        None,
        &memo,
        2001,
    )
    .unwrap();
    assert!(!page2.gap_compacted);
    assert!(!page2.resync_required);
    assert!(page2.has_more);
    let seen: BTreeSet<u64> = page2.events.iter().map(|e| e.generation).collect();
    assert!(
        seen.contains(&500),
        "page2 advancing from FeedGapCompacted skipped generation 500! got {seen:?}"
    );
    let page3 = query_feed_snapshot(
        &ds,
        1,
        None,
        1,
        page2.next_cursor.as_deref(),
        &[],
        None,
        &memo,
        2002,
    )
    .unwrap();
    assert!(!page3.has_more);
    assert!(page3.next_cursor.is_none());
    assert_eq!(
        page3
            .events
            .iter()
            .map(|e| e.generation)
            .collect::<Vec<_>>(),
        vec![501]
    );
}

#[test]
fn t_final_02_cursor_pagination_limit_one_resync_and_bad_cursor() {
    let g1 = "https://example.org/g1";
    let (ds, svc) = fresh_mode_u_dataset(&[g1]);
    let ep = svc.active_epoch(&ds, 1, "w35").unwrap();
    let memo = RwLock::new(FeedCatchupMemo::default());

    let upd = parse_update(
        "INSERT DATA { GRAPH <https://example.org/g1> {
            <urn:s:1> <https://example.org/w35#em_a> \"1\", \"2\", \"3\" .
            <urn:s:2> <https://example.org/w35#em_b> \"1\", \"2\", \"3\" .
        } }",
    )
    .unwrap();
    execute_update(&ds, &upd).unwrap();

    // Traverse every event 1-by-1 purely with next_cursor (since = None)
    let mut cursor: Option<String> = None;
    let mut all_gens = Vec::new();
    let mut mid_cursor = None;
    for step in 0..16 {
        let pg = query_feed_snapshot(
            &ds,
            1,
            None,
            1,
            cursor.as_deref(),
            &[g1.into()],
            ep.as_deref(),
            &memo,
            1000 + step,
        )
        .unwrap();
        assert!(!pg.resync_required);
        assert_eq!(pg.events.len(), 1);
        all_gens.push(pg.events[0].generation);
        assert_eq!(pg.page_last_generation, pg.events[0].generation);
        assert_eq!(pg.next_since, pg.page_last_generation);
        if step == 1 {
            mid_cursor = pg.next_cursor.clone();
        }
        if !pg.has_more {
            assert!(pg.next_cursor.is_none());
            break;
        }
        cursor = pg.next_cursor;
    }
    assert!(
        all_gens.len() >= 4,
        "expected EpochSwitched + CanonicalUpdated + 2 SchemaGrowthCandidate"
    );
    assert!(all_gens.windows(2).all(|w| w[0] < w[1]));

    let stale_tok = mid_cursor.expect("mid-stream next_cursor must exist");

    // Bad cursor syntax & conflicting since!=after_gen -> BadRequest("invalid_feed_cursor")
    for bad in [
        "not-a-cursor",
        "v2:1:0:0:0:0:0:0",
        "v1:xyz:0:0:0:0:0:0",
        "v1:1:abc:0:0:0:0:0",
    ] {
        let err = query_feed_snapshot(
            &ds,
            1,
            None,
            10,
            Some(bad),
            &[g1.into()],
            ep.as_deref(),
            &memo,
            1100,
        )
        .unwrap_err();
        assert!(
            matches!(err, LoError::BadRequest { ref code, .. } if code == "invalid_feed_cursor"),
            "bad='{bad}' -> {err:?}"
        );
    }
    let conflict = query_feed_snapshot(
        &ds,
        1,
        Some(999_999),
        1,
        Some(&stale_tok),
        &[g1.into()],
        ep.as_deref(),
        &memo,
        1101,
    )
    .unwrap_err();
    assert!(
        matches!(conflict, LoError::BadRequest { ref code, .. } if code == "invalid_feed_cursor")
    );

    // Incarnation change with existing cursor -> resync_required (incarnation_changed)
    let inc_resync = query_feed_snapshot(
        &ds,
        99,
        None,
        1,
        Some(&stale_tok),
        &[g1.into()],
        ep.as_deref(),
        &memo,
        1102,
    )
    .unwrap();
    assert!(inc_resync.resync_required);
    assert_eq!(
        inc_resync.resync_reason.as_deref(),
        Some("incarnation_changed")
    );
    assert!(inc_resync.gap_compacted);
    assert!(inc_resync.events.is_empty());

    // Ahead-of-head since (e.g., server restart resetting in-memory high_water) -> resync_required (cursor_ahead_of_head)
    let ahead = query_feed_snapshot(
        &ds,
        1,
        Some(inc_resync.latest_generation + 500),
        10,
        None,
        &[g1.into()],
        ep.as_deref(),
        &memo,
        1103,
    )
    .unwrap();
    assert!(ahead.resync_required);
    assert_eq!(ahead.resync_reason.as_deref(), Some("cursor_ahead_of_head"));
    assert!(ahead.gap_compacted);
    assert!(ahead.events.is_empty());

    // Snapshot advances mid-pagination -> old cursor triggers resync_required (snapshot_advanced)
    let upd_more = parse_update("INSERT DATA { GRAPH <https://example.org/g1> { <urn:s:3> <https://example.org/w35#new> \"v\" . } }").unwrap();
    execute_update(&ds, &upd_more).unwrap();
    let adv = query_feed_snapshot(
        &ds,
        1,
        None,
        1,
        Some(&stale_tok),
        &[g1.into()],
        ep.as_deref(),
        &memo,
        1104,
    )
    .unwrap();
    assert!(adv.resync_required);
    assert_eq!(adv.resync_reason.as_deref(), Some("snapshot_advanced"));
    assert!(!adv.gap_compacted);
    assert!(adv.events.is_empty());
    assert!(adv.next_cursor.is_none());
}

#[test]
fn t_final_02_schema_patch_does_not_suppress_unpolled_mode_u_and_floor_monotonic() {
    let g1 = "https://example.org/g1";
    let (ds, svc) = fresh_mode_u_dataset(&[g1]);
    let memo = RwLock::new(FeedCatchupMemo::default());
    let p0 = query_feed_snapshot(
        &ds,
        1,
        Some(0),
        50,
        None,
        &[g1.into()],
        svc.active_epoch(&ds, 1, "w35").unwrap().as_deref(),
        &memo,
        10,
    )
    .unwrap();
    let since0 = p0.latest_generation;

    // Upstream SPARQL Update writes g1 BEFORE polling feed
    let upd = parse_update("INSERT DATA { GRAPH <https://example.org/g1> { <urn:u> <https://example.org/w35#em> \"a\", \"b\", \"c\" . } }").unwrap();
    execute_update(&ds, &upd).unwrap();

    // Author executes PATCH /lo/schema BEFORE anyone polls feed -> must NOT clobber LO_SYS_LAST_PERSISTED_TXID
    let opts = SchemaLoadOptions {
        authority_mode: None,
        canonical_graphs: None,
        require_precondition: true,
    };
    svc.publish_epoch_with_floor(
        &ds,
        1,
        "w35",
        "@prefix ex: <https://example.org/w35#> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\nex:addedProp a owl:ObjectProperty .\n".as_bytes(),
        RdfFormat::Turtle,
        true,
        Some(1),
        &opts,
        memo.read().unwrap().high_water,
    )
    .unwrap();
    let ep2 = svc.active_epoch(&ds, 1, "w35").unwrap();
    let after_patch = query_feed_snapshot(
        &ds,
        1,
        Some(since0),
        100,
        None,
        &[g1.into()],
        ep2.as_deref(),
        &memo,
        20,
    )
    .unwrap();
    assert!(after_patch.events.iter().any(|e| matches!(
        e.payload,
        LoFeedEventPayload::EpochSwitched { new_epoch: 2, .. }
    )));
    assert!(
        after_patch
            .events
            .iter()
            .any(|e| matches!(e.payload, LoFeedEventPayload::CanonicalUpdated { .. })),
        "PATCH /lo/schema must not suppress earlier unpolled Mode U SPARQL Update!"
    );

    // Emit 300 synthetic events, then persist Mode R event respecting memo.high_water floor -> no collision!
    let mut bulk = String::from("INSERT DATA { GRAPH <https://example.org/g1> {\n");
    for i in 0..300usize {
        let _ = writeln!(
            bulk,
            "  <urn:b:{i}> <https://example.org/w35#bulk_{i}> \"1\", \"2\", \"3\" ."
        );
    }
    bulk.push_str("} }");
    execute_update(&ds, &parse_update(&bulk).unwrap()).unwrap();
    let bulk_pg1 = query_feed_snapshot(
        &ds,
        1,
        Some(after_patch.latest_generation),
        512,
        None,
        &[g1.into()],
        ep2.as_deref(),
        &memo,
        30,
    )
    .unwrap();
    assert!(bulk_pg1.events.len() >= 301);
    let floor = memo.read().unwrap().high_water;
    assert!(floor >= bulk_pg1.latest_generation);

    let persisted_gen = {
        let mut tx = ds.begin_write().unwrap();
        let snap = ds.default_graph().unwrap();
        let txid = tx.pending_txid().unwrap_or(99);
        let gens = append_feed_events_in_tx_with_floor(
            tx.as_mut(),
            &snap,
            txid,
            Some(9),
            40,
            &[LoFeedEventPayload::CursorReconciled {
                cursor_watermark: 9,
                truncated_open_slots: 0,
                truncated_open_facts: 0,
                reset_tension_entries: 0,
            }],
            floor,
        )
        .unwrap();
        tx.commit().unwrap();
        gens[0]
    };
    assert!(
        persisted_gen > floor,
        "persisted gen {persisted_gen} must exceed catchup floor {floor}"
    );
    let after_persisted = query_feed_snapshot(
        &ds,
        1,
        Some(floor),
        50,
        None,
        &[g1.into()],
        ep2.as_deref(),
        &memo,
        50,
    )
    .unwrap();
    assert!(after_persisted
        .events
        .iter()
        .any(|e| e.generation == persisted_gen
            && matches!(e.payload, LoFeedEventPayload::CursorReconciled { .. })));
}
