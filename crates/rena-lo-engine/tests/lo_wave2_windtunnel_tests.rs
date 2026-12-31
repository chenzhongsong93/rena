use rena_lo_engine::{
    diff_sparql_update_on_view, execute_reconcile, execute_ripple, query_feed_snapshot,
    AwakenRequest, BuiltInOpenLifecycleReconciler, CanonicalSnapshotView, FeedCatchupMemo,
    LoAwakenService, OverlaySnapshotView, RippleRequest, SchemaEpochService, SchemaLoadOptions,
};
use rena_lo_spi::{
    lo_branch_graph_iri, AuthorityMode, JsonTerm, LoError, LoFeedEventPayload, LoQuotaPolicy,
    LoRef, LoResult, LoSnapshotView, ReconcileMode, ReconcileRequestDto, RefResolverReadPort,
    RippleCandidateInput, RippleQuadJson, LO_CONTROL_GRAPH, LO_OPEN_FACTS_GRAPH,
    LO_OPEN_SLOTS_GRAPH, LO_SYS_FACT_CURSOR, LO_SYS_MIN_RETAINED_FEED_GEN, LO_SYS_SLOT_CURSOR,
    RMETA_CURSOR,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::execute_update;
use rena_sparql::parse_update;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, WriteTx};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}
fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}
fn uint(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#nonNegativeInteger")),
        lang: None,
        dir: None,
    })
}

struct TestCanonicalResolver<D: Dataset> {
    ds: Arc<D>,
}

impl<D: Dataset + Send + Sync + 'static> RefResolverReadPort for TestCanonicalResolver<D> {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Arc<dyn LoSnapshotView>> {
        let gens = match target_ref {
            LoRef::Canonical { generations } => generations.as_ref(),
            _ => None,
        };
        let snap = CanonicalSnapshotView::capture_with_options(
            self.ds.as_ref(),
            dataset,
            1,
            cursor_override.unwrap_or(0),
            gens,
            None,
            None,
            overlay_adds,
            overlay_deletes,
        )?;
        Ok(Arc::new(snap))
    }
}

const WIND_SCHEMA_TTL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/wind#> .

ex:DomainObserver rdfs:subClassOf rmeta:Perspective .
ex:signalDim rdfs:subPropertyOf rmeta:signal .
ex:riskAlert rdfs:subPropertyOf ex:signalDim ;
  rmeta:salience "0.75"^^xsd:decimal .
ex:allyNote rdfs:subPropertyOf ex:signalDim ;
  rmeta:salience "0.40"^^xsd:decimal .
ex:functionalSlot a owl:FunctionalProperty .

ex:RuleSetMain a rmeta:RuleSet ;
  rmeta:prologue "PREFIX ex: <https://example.org/wind#> PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n" .

ex:RiskRule a rmeta:Rule ;
  rmeta:inRuleSet ex:RuleSetMain ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:riskAlert ?b } WHERE {
  ?a ex:threat ?b .
  NOT { ?a ex:mitigated ?b }
}
""" .

ex:AllyRule a rmeta:Rule ;
  rmeta:inRuleSet ex:RuleSetMain ;
  rmeta:validFrom 1 ;
  rmeta:srl """
RULE { ?a ex:allyNote ?b } WHERE {
  ?a ex:assist ?b .
}
""" .
"#;

#[test]
fn mode_u_immutability_canonical_graphs_precondition_and_feed_catchup() {
    let tmp = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(tmp.path(), 1, DiskOptions::default()).unwrap();
    let epoch_svc = SchemaEpochService::new();
    epoch_svc.boot_self_check().unwrap();

    // 1. 拒绝 urn:rena:lo:* 写入 canonical_graphs（RFC 6901 pointer /canonical_graphs/0）
    let bad_cg = epoch_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "novels",
            WIND_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Upstream),
                canonical_graphs: Some(vec!["urn:rena:lo:control".into()]),
                require_precondition: false,
            },
        )
        .unwrap_err();
    assert!(
        matches!(bad_cg, LoError::BadRequest { ref pointer, .. } if pointer == "/canonical_graphs/0")
    );

    // 2. 初始化锁定 Mode U + 多命名图 g1/g2
    let g1 = "https://example.org/graphs/g1".to_string();
    let g2 = "https://example.org/graphs/g2".to_string();
    let ep1 = epoch_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "novels",
            WIND_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Upstream),
                canonical_graphs: Some(vec![g1.clone(), g2.clone()]),
                require_precondition: false,
            },
        )
        .unwrap();
    assert_eq!(ep1.snapshot.epoch, 1);

    // 3. 尝试翻转主权模式 Upstream -> Rena 返回 409 authority_mode_immutable
    let flip = epoch_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "novels",
            WIND_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                canonical_graphs: None,
                require_precondition: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        flip,
        LoError::Structured { status: 409, ref code, .. } if code == "authority_mode_immutable"
    ));

    // 4. PATCH 缺先决条件返回 428 PreconditionRequired
    let patch_no_pre = epoch_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "novels",
            b"",
            RdfFormat::Turtle,
            true,
            None,
            &SchemaLoadOptions {
                authority_mode: None,
                canonical_graphs: None,
                require_precondition: true,
            },
        )
        .unwrap_err();
    assert!(matches!(patch_no_pre, LoError::PreconditionRequired(_)));

    // 5. 原始 SPARQL Update 仅写 g1（含 functionalSlot 双值与 3 条未声明谓词），验证 /lo/feed 自动追赶
    let upd = parse_update(
        r#"
        PREFIX ex: <https://example.org/wind#>
        INSERT DATA {
          GRAPH <https://example.org/graphs/g1> {
            ex:NodeA ex:functionalSlot "v1", "v2" .
            ex:NodeA ex:emergentRel "r1", "r2", "r3" .
          }
        }
    "#,
    )
    .unwrap();
    execute_update(&ds, &upd).unwrap();

    // 写入无关分支图 urn:rena:lo:branch:wt 绝不能扰动 CanonicalSnapshotView::effective_state_generation
    let snap_before = CanonicalSnapshotView::capture(&ds, "novels", 1, 5, None, None).unwrap();
    let eff_before = snap_before.effective_state_generation();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(nn(&lo_branch_graph_iri("wt"))),
            s: iri("https://example.org/wind#Tmp"),
            p: nn("https://example.org/wind#tag"),
            o: uint(1),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let snap_after = CanonicalSnapshotView::capture(&ds, "novels", 1, 5, None, None).unwrap();
    assert_eq!(snap_after.effective_state_generation(), eff_before);
    assert_eq!(
        snap_after
            .graph_generations()
            .get(&g2)
            .copied()
            .unwrap_or(0),
        0,
        "untouched g2 generation remains 0"
    );

    // 预期世代不匹配校验返回 409 ref_generation_mismatch
    let mut wrong_exp = BTreeMap::new();
    wrong_exp.insert(g1.clone(), 999_999);
    let gen_err = CanonicalSnapshotView::capture_with_options(
        &ds,
        "novels",
        1,
        5,
        Some(&wrong_exp),
        None,
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(
        gen_err,
        LoError::Structured { status: 409, ref code, .. } if code == "ref_generation_mismatch"
    ));

    let memo = RwLock::new(FeedCatchupMemo::default());
    let page = query_feed_snapshot(
        &ds,
        1,
        Some(0),
        50,
        None,
        &[g1.clone(), g2],
        Some(&ep1),
        &memo,
        1000,
    )
    .unwrap();
    assert!(page
        .events
        .windows(2)
        .all(|w| w[0].generation < w[1].generation));
    assert!(page.events.iter().any(|e| matches!(
        e.payload,
        LoFeedEventPayload::EpochSwitched { new_epoch: 1, .. }
    )));
    assert!(page
        .events
        .iter()
        .any(|e| matches!(e.payload, LoFeedEventPayload::CanonicalUpdated { .. })));
    assert!(!page
        .events
        .iter()
        .any(|e| matches!(e.payload, LoFeedEventPayload::SlotForced { .. })));
    assert!(page.events.iter().any(|e| matches!(
        &e.payload,
        LoFeedEventPayload::SchemaGrowthCandidate { predicate_iri, observed_count }
            if predicate_iri == "https://example.org/wind#emergentRel" && *observed_count == 3
    )));

    // 模拟 minRetainedFeedGen > since 触发 FeedGapCompacted
    {
        let mut tx = ds.begin_write().unwrap();
        let ctrl_g = nn(LO_CONTROL_GRAPH);
        let ctrl_s = iri("urn:rena:lo:dataset");
        let p_min = nn(LO_SYS_MIN_RETAINED_FEED_GEN);
        let live = ds.default_graph().unwrap();
        for old in live.quads_in_graph(&ctrl_g, Some(&ctrl_s), Some(&p_min), None) {
            tx.remove(&Quad {
                g: Some(ctrl_g.clone()),
                s: old.s,
                p: old.p,
                o: old.o,
            })
            .unwrap();
        }
        tx.insert(&Quad {
            g: Some(ctrl_g),
            s: ctrl_s,
            p: p_min,
            o: uint(500),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let compacted_page: rena_lo_engine::FeedPageResult = query_feed_snapshot(
        &ds,
        1,
        Some(10),
        50,
        None,
        &[g1],
        Some(&ep1),
        &RwLock::new(FeedCatchupMemo::default()),
        1001,
    )
    .unwrap();
    assert!(compacted_page.gap_compacted);
    assert!(matches!(
        compacted_page.events.first().map(|e| &e.payload),
        Some(LoFeedEventPayload::FeedGapCompacted {
            requested_since: 10,
            oldest_retained_generation: 500
        })
    ));
}

#[test]
fn wind_tunnel_ripple_not_withdrawal_clustering_zero_cache_pollution_and_reconcile() {
    let ds = Arc::new(MemoryDataset::new(1));
    let epoch_svc = Arc::new(SchemaEpochService::new());
    epoch_svc.boot_self_check().unwrap();
    let ep1 = epoch_svc
        .publish_epoch(
            &*ds,
            1,
            "novels",
            WIND_SCHEMA_TTL.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap();

    // 基线正典包含 Node1 threat Node2 -> 触发 RiskRule，且 open_slots/open_facts 有 cursor=12 待回滚项
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#Node1"),
            nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            iri("https://example.org/wind#DomainObserver"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#Node1"),
            nn("https://example.org/wind#threat"),
            iri("https://example.org/wind#Node2"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#Node1"),
            nn(RMETA_CURSOR),
            uint(8),
        ))
        .unwrap();
        // 超游标 slot (cursor=12) 与保留 slot (cursor=6)
        tx.insert(&Quad {
            g: Some(nn(LO_OPEN_SLOTS_GRAPH)),
            s: iri("urn:slot:old"),
            p: nn(LO_SYS_SLOT_CURSOR),
            o: uint(6),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(nn(LO_OPEN_SLOTS_GRAPH)),
            s: iri("urn:slot:future"),
            p: nn(LO_SYS_SLOT_CURSOR),
            o: uint(12),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(nn(LO_OPEN_FACTS_GRAPH)),
            s: iri("urn:fact:future"),
            p: nn(LO_SYS_FACT_CURSOR),
            o: uint(12),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let awaken = LoAwakenService::new(Arc::clone(&epoch_svc));
    let resolver = TestCanonicalResolver {
        ds: Arc::clone(&ds),
    };

    // 预热 Canonical 读缓存：第一次 miss，第二次 hit
    let base_req = AwakenRequest {
        focus: vec!["https://example.org/wind#Node1".into()],
        cursor: 8,
        ..Default::default()
    };
    let r1 = awaken
        .awaken_dataset(&*ds, 1, "novels", &base_req, true, None)
        .unwrap();
    assert!(!r1.meta.cache_hit);
    let r2 = awaken
        .awaken_dataset(&*ds, 1, "novels", &base_req, true, None)
        .unwrap();
    assert!(r2.meta.cache_hit);

    // 验证 OverlaySnapshotView 不读写只读缓存（Carbon A4）
    let canon_view = CanonicalSnapshotView::capture(&*ds, "novels", 1, 8, None, None).unwrap();
    let ov_view = OverlaySnapshotView::new(
        Arc::new(canon_view.clone()),
        "ov-probe",
        Vec::new(),
        &[],
        None,
    );
    let r_ov1 = awaken
        .awaken_snapshot(&ov_view, Some(&ep1), &base_req, true, None)
        .unwrap();
    let r_ov2 = awaken
        .awaken_snapshot(&ov_view, Some(&ep1), &base_req, true, None)
        .unwrap();
    assert!(!r_ov1.meta.cache_hit && !r_ov2.meta.cache_hit);

    // 校验 diff_sparql_update_on_view 对分支视口算出精确 (adds, deletes)
    let (diff_adds, diff_dels) = diff_sparql_update_on_view(
        &canon_view,
        "PREFIX ex: <https://example.org/wind#> INSERT DATA { ex:Node1 ex:assist ex:Node3 . }",
    )
    .unwrap();
    assert_eq!(diff_adds.len(), 1);
    assert!(diff_dels.is_empty());

    // OP6 Wind Tunnel Ripple:
    // cand_a & cand_b 结构等价（均新增相同 assist 与不同 bnode 标签）-> 须聚入同一 cluster
    // cand_c 新增 ex:mitigated -> 触发分层 NOT 规则撤回基线 RiskRule 信号！
    let assist_q = |bn: &str| {
        vec![
            RippleQuadJson {
                s: JsonTerm::Iri {
                    value: "https://example.org/wind#Node1".into(),
                },
                p: "https://example.org/wind#assist".into(),
                o: JsonTerm::Iri {
                    value: "https://example.org/wind#Node3".into(),
                },
                g: None,
            },
            RippleQuadJson {
                s: JsonTerm::Bnode { id: bn.into() },
                p: "https://example.org/wind#note".into(),
                o: JsonTerm::Literal {
                    lexical: "memo".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                },
                g: None,
            },
        ]
    };
    let ripple_req = RippleRequest {
        focus: vec!["https://example.org/wind#Node1".into()],
        cursor: 8,
        candidates: vec![
            RippleCandidateInput {
                id: "cand_a".into(),
                label: Some("Plan Alpha".into()),
                adds: assist_q("b1"),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "cand_b".into(),
                label: Some("Plan Beta Renamed".into()),
                adds: assist_q("b999"),
                ..Default::default()
            },
            RippleCandidateInput {
                id: "cand_c".into(),
                label: Some("Mitigate threat".into()),
                adds_rdf: Some(
                    "@prefix ex: <https://example.org/wind#> .\nex:Node1 ex:mitigated ex:Node2 .\n"
                        .into(),
                ),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let ripple = execute_ripple(
        &resolver,
        &awaken,
        Some(&ep1),
        "novels",
        &ripple_req,
        &LoQuotaPolicy::default(),
        true,
        None,
    )
    .unwrap();
    let ripple_json = serde_json::to_value(&ripple).unwrap();
    assert!(
        ripple_json.get("recommended").is_none(),
        "OP6 must never output recommended"
    );

    let ca = ripple.candidates.iter().find(|c| c.id == "cand_a").unwrap();
    let cb = ripple.candidates.iter().find(|c| c.id == "cand_b").unwrap();
    let cc = ripple.candidates.iter().find(|c| c.id == "cand_c").unwrap();
    assert_eq!(
        ca.cluster_id, cb.cluster_id,
        "structurally identical deltas modulo label/bnode must cluster together"
    );
    assert_eq!(
        cc.withdrawn_signal_count, 1,
        "stratified NOT must withdraw riskAlert signal"
    );
    assert!(ripple.clusters.len() == 2);

    // 确认 Canonical 缓存未受风洞污染，正典读依然直接命中原先缓存版本
    let r3 = awaken
        .awaken_dataset(&*ds, 1, "novels", &base_req, true, None)
        .unwrap();
    assert!(r3.meta.cache_hit);

    // T-21 Reconcile: watermark=7 while canonical rmeta:cursor=8 -> 409 canonical_cursor_ahead_of_watermark
    let gate = rena_lo_spi::LoWriteGate::default();
    let rec_ahead = execute_reconcile(
        &*ds,
        &gate,
        &epoch_svc,
        &BuiltInOpenLifecycleReconciler,
        1,
        "novels",
        &ReconcileRequestDto {
            cursor_watermark: 7,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: Some("k-ahead".into()),
        },
        None,
    )
    .unwrap_err();
    assert!(matches!(
        rec_ahead,
        LoError::Structured { status: 409, ref code, .. } if code == "canonical_cursor_ahead_of_watermark"
    ));

    // watermark=8 合法执行 -> 裁剪 cursor=12 的 open_slot/open_fact，保留 cursor=6，写单调 CursorReconciled feed
    let rec_ok = execute_reconcile(
        &*ds,
        &gate,
        &epoch_svc,
        &BuiltInOpenLifecycleReconciler,
        1,
        "novels",
        &ReconcileRequestDto {
            cursor_watermark: 8,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: Some("k-rec-8".into()),
        },
        None,
    )
    .unwrap();
    assert!(!rec_ok.idempotent_replay);
    assert_eq!(rec_ok.truncated_open_slots, 1);
    assert_eq!(rec_ok.truncated_open_facts, 1);
    assert!(rec_ok.reconciled_generation >= 1);

    let post_snap = ds.default_graph().unwrap();
    assert_eq!(
        post_snap
            .quads_in_graph(&nn(LO_OPEN_SLOTS_GRAPH), None, None, None)
            .count(),
        1
    );
    assert_eq!(
        post_snap
            .quads_in_graph(&nn(LO_OPEN_FACTS_GRAPH), None, None, None)
            .count(),
        0
    );

    // 幂等重放相同 idempotency_key -> idempotent_replay == true 且不重复增代
    let rec_replay = execute_reconcile(
        &*ds,
        &gate,
        &epoch_svc,
        &BuiltInOpenLifecycleReconciler,
        1,
        "novels",
        &ReconcileRequestDto {
            cursor_watermark: 8,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: Some("k-rec-8".into()),
        },
        None,
    )
    .unwrap();
    assert!(rec_replay.idempotent_replay);
    assert_eq!(
        rec_replay.reconciled_generation,
        rec_ok.reconciled_generation
    );
    let _ = TurtleStarParser;
}

#[test]
fn build_candidate_quads_and_scoped_hidden_violation_equivalence() {
    use rena_lo_ops::build_candidate_quads;
    use rena_lo_spi::{LO_REDACTED_IRI, LO_REDACTED_SHAPE_IRI};

    let base_q = |i: usize| {
        Quad::triple(
            iri(&format!("https://example.org/wind#N{i}")),
            nn("https://example.org/wind#tag"),
            uint(i as u64),
        )
    };
    let base: Vec<Quad> = (0..50).map(base_q).collect();

    // Small (<= 32) linear path with dup add + override + delete
    let small_adds = vec![
        base_q(5),
        base_q(5),
        Quad::triple(
            iri("https://example.org/wind#NewSmall"),
            nn("https://example.org/wind#tag"),
            uint(999),
        ),
    ];
    let small_dels = vec![base_q(2), base_q(2)];
    let small_out = build_candidate_quads(&base, &small_adds, &small_dels);
    assert_eq!(small_out.len(), 50 - 1 + 1); // deleted N2, replaced N5 once, added NewSmall
    assert!(!small_out.iter().any(|q| q.s == base_q(2).s));
    assert_eq!(small_out.iter().filter(|q| q.s == base_q(5).s).count(), 1);

    // Large (> 32) HashSet path with dup adds + deletes + overrides
    let mut big_adds: Vec<Quad> = (0..40).map(|i| base_q(100 + i)).collect();
    big_adds.push(base_q(100));
    big_adds.push(base_q(10));
    let big_dels: Vec<Quad> = (0..35).map(base_q).collect();
    let big_out = build_candidate_quads(&base, &big_adds, &big_dels);
    assert_eq!(big_out.len(), 50 - 35 + 41); // deleted 0..35 (incl. 10), then added 100..140 + 10
    assert_eq!(big_out.iter().filter(|q| q.s == base_q(10).s).count(), 1);
    assert_eq!(big_out.iter().filter(|q| q.s == base_q(100).s).count(), 1);
    assert!(!big_out.iter().any(|q| q.s == base_q(0).s));

    // Scoped caller ripple hitting a hidden sh:Violation must redact details and veto frontier
    let schema_with_hidden_shacl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/wind#> .
ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:HiddenVaultShape a sh:NodeShape ;
  sh:targetNode ex:SecretVault ;
  rmeta:validFrom "0"^^xsd:nonNegativeInteger ;
  sh:property [
    sh:path ex:secretKey ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
  ] .
"#;
    let ds = Arc::new(MemoryDataset::new(1));
    let epoch_svc = Arc::new(SchemaEpochService::new());
    epoch_svc.boot_self_check().unwrap();
    let ep = epoch_svc
        .publish_epoch(
            &*ds,
            1,
            "scoped_wt",
            schema_with_hidden_shacl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#Alice"),
            nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            iri("https://example.org/wind#Actor"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#SecretVault"),
            nn("urn:rena:cognition:visibility"),
            Term::Literal(Literal {
                lexical: "private".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("https://example.org/wind#SecretVault"),
            nn("https://example.org/wind#secretKey"),
            Term::Literal(Literal {
                lexical: "TOP_SECRET_ALPHA".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let awaken = LoAwakenService::new(Arc::clone(&epoch_svc));
    let resolver = TestCanonicalResolver {
        ds: Arc::clone(&ds),
    };
    let mut big_viol_adds: Vec<RippleQuadJson> = (0..36)
        .map(|i| RippleQuadJson {
            s: JsonTerm::Iri {
                value: format!("https://example.org/wind#Pad{i}"),
            },
            p: "https://example.org/wind#note".into(),
            o: JsonTerm::Literal {
                lexical: format!("p{i}"),
                datatype: None,
                lang: None,
                dir: None,
            },
            g: None,
        })
        .collect();
    big_viol_adds.push(RippleQuadJson {
        s: JsonTerm::Iri {
            value: "https://example.org/wind#SecretVault".into(),
        },
        p: "https://example.org/wind#secretKey".into(),
        o: JsonTerm::Literal {
            lexical: "SECOND_SECRET_BETA".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
        g: None,
    });
    let r = execute_ripple(
        &resolver,
        &awaken,
        Some(&ep),
        "scoped_wt",
        &RippleRequest {
            focus: vec!["https://example.org/wind#Alice".into()],
            cursor: 1,
            caller_scope_actor: Some("https://example.org/wind#Alice".into()),
            candidates: vec![RippleCandidateInput {
                id: "viol".into(),
                adds: big_viol_adds,
                ..Default::default()
            }],
            ..Default::default()
        },
        &LoQuotaPolicy::default(),
        false,
        None,
    )
    .unwrap();
    let cand = &r.candidates[0];
    assert!(!cand.conforms);
    assert!(cand.hard_violation_count >= 1);
    assert!(r.pareto_frontier.is_empty());
    let json = serde_json::to_string(cand).unwrap();
    assert!(json.contains(LO_REDACTED_IRI) && json.contains(LO_REDACTED_SHAPE_IRI));
    assert!(!json.contains("TOP_SECRET_ALPHA") && !json.contains("SECOND_SECRET_BETA"));
}
