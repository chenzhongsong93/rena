use rena_lo_engine::{
    execute_reconcile, prepare_open_and_facts_on_commit, AwakenRequest, CanonicalSnapshotView,
    DefaultOpenCollapseOp, EpochOpenLifecycleReconciler, LoAwakenService, SchemaEpochService,
    SchemaLoadOptions,
};
use rena_lo_ops::{
    build_reclassify_to_belief_quads, lo_parse_uint, serialize_open_slot_record, LO_RDF_REIFIES,
};
use rena_lo_spi::{
    format_bp_decimal, AblateParam, AblationSpec, AuthorityMode, BeliefReclassifySpec, JsonTerm,
    JsonTripleTerm, LoError, LoFeedEventPayload, OpenLifecycleStatus, OpenQuotaConfig,
    OpenSlotRecord, OverlaySnapshotView, ReconcileMode, ReconcileRequestDto, LO_CONTROL_GRAPH,
    LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH, LO_SYS_ARCHIVED_SLOT_FLOOR, LO_SYS_FACT_PREDICATE,
    LO_SYS_FACT_PROMOTED_EPOCH, RMETA_CURSOR, RMETA_VALID_UNTIL, RMETA_WORLD_TRUTH,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::collections::BTreeSet;
use std::sync::Arc;

const W3_SCHEMA: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/w3#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:coPresence rdfs:subPropertyOf rmeta:coPresence ;
    rdfs:domain ex:Agent .

ex:wielder a owl:FunctionalProperty ;
    rdfs:range ex:Human .

ex:badgeHolder a owl:InverseFunctionalProperty ;
    rdfs:range ex:Human .

ex:Human a owl:Class .
ex:Spirit a owl:Class ;
    owl:disjointWith ex:Human .

ex:location a owl:FunctionalProperty ;
    rmeta:perspectival true .

ex:SuspectWindowShape a sh:NodeShape ;
    rmeta:validFrom 10 ;
    rmeta:perspectival true ;
    sh:targetClass ex:Suspect ;
    sh:property [
        sh:path ex:location ;
        sh:maxCount 1
    ] .
"#;

fn parse_ttl(ttl: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse turtle-star")
}

#[test]
fn op4_eliminator_three_tiers_carbon_c1_same_as_and_b3_open_facts_isolation() {
    let ds = MemoryDataset::new(1);
    let ep_svc = Arc::new(SchemaEpochService::new());
    ep_svc.boot_self_check().unwrap();
    ep_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "d1",
            W3_SCHEMA.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                canonical_graphs: None,
                require_precondition: false,
            },
        )
        .unwrap();

    // Seed canonical + owl:sameAs + disjoint type + worldTruth=False + :open_facts
    let data_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix ex:    <https://example.org/w3#> .

ex:Blade1 ex:wielder ex:Alice .
ex:AliceAlias owl:sameAs ex:Alice .
ex:GhostBob a ex:Spirit .
ex:Shield2 ex:badgeHolder ex:VillainChoice .
[ rdf:reifies <<( ex:Shield1 ex:badgeHolder ex:BannedDan )>> ; rmeta:worldTruth rmeta:False ] .
"#;
    let slot_func = OpenSlotRecord {
        slot_iri: "https://example.org/w3#SlotWielder".into(),
        about: JsonTerm::Iri {
            value: "https://example.org/w3#Blade1".into(),
        },
        on_property: "https://example.org/w3#wielder".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "https://example.org/w3#AliceAlias".into(), // C1: owl:sameAs 豁免保留
            },
            JsonTerm::Iri {
                value: "https://example.org/w3#RandomEve".into(), // T1 Functional conflict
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
    let slot_shield = OpenSlotRecord {
        slot_iri: "https://example.org/w3#SlotShield".into(),
        about: JsonTerm::Iri {
            value: "https://example.org/w3#Shield1".into(),
        },
        on_property: "https://example.org/w3#badgeHolder".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "https://example.org/w3#Alice".into(),
            },
            JsonTerm::Iri {
                value: "https://example.org/w3#GhostBob".into(), // T2 disjoint class
            },
            JsonTerm::Iri {
                value: "https://example.org/w3#VillainChoice".into(), // T1 InvFunctional conflict
            },
            JsonTerm::Iri {
                value: "https://example.org/w3#BannedDan".into(), // T3 worldTruth=False
            },
        ],
        keep_open: 1,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Active,
        created_cursor: 2,
        collapsed_value: None,
        collapsed_cursor: None,
        archived_cursor: None,
    };

    {
        let mut tx = ds.begin_write().unwrap();
        for q in parse_ttl(data_ttl) {
            tx.insert(&q).unwrap();
        }
        for q in serialize_open_slot_record(&slot_func)
            .into_iter()
            .chain(serialize_open_slot_record(&slot_shield))
        {
            tx.insert(&q).unwrap();
        }
        // Carbon B3：向 :open_facts 写入会推翻唯一性的野生事实，绝不能泄露至 OP4
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_OPEN_FACTS_GRAPH)),
            s: Term::NamedNode(NamedNode::new("https://example.org/w3#Blade1")),
            p: NamedNode::new("https://example.org/w3#wielder"),
            o: Term::NamedNode(NamedNode::new("https://example.org/w3#FakeWild")),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let hook = Arc::new(DefaultOpenCollapseOp::new(Arc::clone(&ep_svc)));
    let awaken = LoAwakenService::new(Arc::clone(&ep_svc)).with_open_collapse_hook(hook);
    let resp = awaken
        .awaken_dataset(
            &ds,
            1,
            "d1",
            &AwakenRequest {
                focus: vec!["https://example.org/w3#Blade1".into()],
                cursor: 6,
                include_open_facts: true,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();

    assert_eq!(resp.open_slots.len(), 2);
    let menu_w = resp
        .open_slots
        .iter()
        .find(|m| m["slot_iri"] == "https://example.org/w3#SlotWielder")
        .unwrap();
    assert_eq!(menu_w["status"], "forced");
    assert_eq!(menu_w["forced"], true);
    let rem_w = menu_w["remaining_candidates"].as_array().unwrap();
    assert_eq!(rem_w.len(), 1);
    assert_eq!(rem_w[0]["value"], "https://example.org/w3#AliceAlias");

    let menu_s = resp
        .open_slots
        .iter()
        .find(|m| m["slot_iri"] == "https://example.org/w3#SlotShield")
        .unwrap();
    let mut tiers = BTreeSet::new();
    for e in menu_w["eliminated_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .chain(menu_s["eliminated_candidates"].as_array().unwrap().iter())
    {
        tiers.insert(e["tier"].as_str().unwrap().to_string());
    }
    assert!(tiers.contains("T1_FUNCTIONAL"));
    assert!(tiers.contains("T1_INV_FUNCTIONAL"));
    assert!(tiers.contains("T2_DISJOINT_CLASS"));
    assert!(tiers.contains("T3_WORLD_FALSE"));
    assert_eq!(format_bp_decimal(7500), "0.7500");
    assert_eq!(menu_w["elimination_ratio_bp"], 5000);
    assert_eq!(menu_s["elimination_ratio_bp"], 7500);
}

#[test]
fn op3_scoped_shacl_carbon_a9_1_b1_skips_unscoped_mode_u_naked_triples() {
    let ds = MemoryDataset::new(1);
    let ep_svc = Arc::new(SchemaEpochService::new());
    ep_svc.boot_self_check().unwrap();
    let entry = ep_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "d_u",
            W3_SCHEMA.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Upstream),
                canonical_graphs: None,
                require_precondition: false,
            },
        )
        .unwrap();

    // ex:OldGuy 是 Mode U 历史裸三元组（无 rmeta:cursor 且有 2 个 location 冲突）；
    // ex:RecentGuy 带 rmeta:cursor 10 >= validFrom(10) 且有 2 个 location 冲突。
    let ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix ex:    <https://example.org/w3#> .

ex:OldGuy a ex:Suspect ;
    ex:location ex:Hall , ex:Garden .

ex:RecentGuy a ex:Suspect ;
    ex:location ex:Vault , ex:Study .
[ rdf:reifies <<( ex:RecentGuy ex:location ex:Study )>> ; rmeta:cursor 10 ] .
[ a rmeta:Belief ; rdf:reifies <<( ex:RecentGuy ex:location ex:Vault )>> ; rmeta:holder ex:Detective ; rmeta:truthValue rmeta:True ] .
"#;
    {
        let mut tx = ds.begin_write().unwrap();
        for q in parse_ttl(ttl) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }

    let awaken = LoAwakenService::new(Arc::clone(&ep_svc));
    let base_snap = CanonicalSnapshotView::capture(&ds, "d_u", 1, 12, None, None).unwrap();
    let resp = awaken
        .awaken_snapshot(
            &base_snap,
            Some(&entry),
            &AwakenRequest {
                cursor: 12,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();

    // Carbon A9-1 + B1: OldGuy 无 rmeta:cursor，绝不被 validFrom=10 形状反溯报错！
    assert!(resp.truncations.unscoped_naked_triples_skipped >= 1);
    assert_eq!(resp.shacl_violations.len(), 1);
    assert_eq!(
        resp.shacl_violations[0].focus_node,
        JsonTerm::Iri {
            value: "https://example.org/w3#RecentGuy".into()
        }
    );
    assert!(resp.shacl_violations[0].perspectival);
    assert_eq!(resp.reclassify_hints.len(), 1);
    assert!(resp.reclassify_hints[0]
        .remote_belief_holders
        .contains(&"https://example.org/w3#Detective".to_string()));

    // Overlay delta_adds 即使不带 Reifier rmeta:cursor 也在当轮 OP3 聚焦校验范围内
    let overlay_adds = parse_ttl(
        "@prefix ex: <https://example.org/w3#> .\n\
         ex:OverlayGuy a ex:Suspect ; ex:location ex:Inn , ex:Dock .\n",
    );
    let ov_view = OverlaySnapshotView::new(Arc::new(base_snap), "ov1", overlay_adds, &[], Some(12));
    let ov_resp = awaken
        .awaken_snapshot(
            &ov_view,
            Some(&entry),
            &AwakenRequest {
                cursor: 12,
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(ov_resp.shacl_violations.iter().any(|v| v.focus_node
        == JsonTerm::Iri {
            value: "https://example.org/w3#OverlayGuy".into()
        }));
    assert!(!ov_resp.shacl_violations.iter().any(|v| v.focus_node
        == JsonTerm::Iri {
            value: "https://example.org/w3#OldGuy".into()
        }));

    // 消融 disable_shacl_scope_window=true 作为对比基准会触发 OldGuy
    let abl_resp = awaken
        .awaken_dataset(
            &ds,
            1,
            "d_u",
            &AwakenRequest {
                cursor: 12,
                ablate: Some(AblateParam::Spec(AblationSpec {
                    disable_shacl_scope_window: true,
                    ..Default::default()
                })),
                ..Default::default()
            },
            true,
            None,
        )
        .unwrap();
    assert!(abl_resp.shacl_violations.iter().any(|v| v.focus_node
        == JsonTerm::Iri {
            value: "https://example.org/w3#OldGuy".into()
        }));
}

#[test]
fn reclassify_to_belief_quads_keep_world_false_without_valid_until() {
    let old_t = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: "https://example.org/w3#Lord".into(),
        },
        p: "https://example.org/w3#location".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/w3#Hall".into(),
        },
    };
    let new_t = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: "https://example.org/w3#Lord".into(),
        },
        p: "https://example.org/w3#location".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/w3#Crypt".into(),
        },
    };
    let spec = BeliefReclassifySpec {
        retract_triple: old_t,
        replacement_triple: Some(new_t),
        cursor: 9,
        belief_holders: vec!["https://example.org/w3#Witness1".into()],
        valid_from_cursor: Some(2),
    };
    let (adds, deletes) = build_reclassify_to_belief_quads(&spec, None, "rc_ok").unwrap();
    assert_eq!(deletes.len(), 1);
    let wt_subjects: Vec<Term> = adds
        .iter()
        .filter(|q| {
            q.p.0 == RMETA_WORLD_TRUTH
                && matches!(&q.o, Term::NamedNode(n) if n.0.ends_with("#False"))
        })
        .map(|q| q.s.clone())
        .collect();
    assert_eq!(wt_subjects.len(), 1);
    assert!(
        !adds
            .iter()
            .any(|q| q.s == wt_subjects[0] && q.p.0 == RMETA_VALID_UNTIL),
        "worldTruth=False node MUST NOT carry rmeta:validUntil"
    );
    let vu_on_belief = adds
        .iter()
        .filter(|q| q.s != wt_subjects[0] && q.p.0 == RMETA_VALID_UNTIL)
        .filter_map(|q| lo_parse_uint(&q.o))
        .collect::<Vec<_>>();
    assert_eq!(vu_on_belief, vec![9]);
}

#[test]
fn reconcile_carbon_b4_all_statuses_floor_compacted_and_open_facts_promotion() {
    let ds = MemoryDataset::new(1);
    let ep_svc = Arc::new(SchemaEpochService::new());
    ep_svc.boot_self_check().unwrap();
    let ep1 = ep_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "d_rec",
            W3_SCHEMA.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                canonical_graphs: None,
                require_precondition: false,
            },
        )
        .unwrap();

    // 提交 3 条野生三元组至 :open_facts -> 达阈值 3 发射 SchemaGrowthCandidate
    let wild_pred = "https://example.org/w3#wildClue";
    let wild_adds: Vec<Quad> = (1..=3)
        .map(|i| {
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("https://example.org/w3#N{i}"))),
                NamedNode::new(wild_pred),
                Term::Literal(Literal {
                    lexical: format!("clue_{i}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            )
        })
        .collect();
    {
        let mut tx = ds.begin_write().unwrap();
        let snap = ds.default_graph().unwrap();
        let evs = prepare_open_and_facts_on_commit(
            tx.as_mut(),
            &snap,
            Some(&ep1),
            &wild_adds,
            &[],
            &OpenQuotaConfig::default(),
            4,
        )
        .unwrap();
        assert!(evs.iter().any(
            |e| matches!(e, LoFeedEventPayload::SchemaGrowthCandidate { predicate_iri, observed_count: 3 } if predicate_iri == wild_pred)
        ));
        drop(snap);
        tx.commit().unwrap();
    }

    // Patch 新纪元正式声明 wildClue -> 零迁移在 :open_facts 打 LO_SYS_FACT_PROMOTED_EPOCH
    let patch_ttl = "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
        @prefix ex: <https://example.org/w3#> .\n\
        ex:wildClue a owl:DatatypeProperty .\n";
    ep_svc
        .publish_epoch_with_options(
            &ds,
            1,
            "d_rec",
            patch_ttl.as_bytes(),
            RdfFormat::Turtle,
            true,
            Some(1),
            &SchemaLoadOptions::default(),
        )
        .unwrap();
    let snap = ds.default_graph().unwrap();
    let promoted = snap
        .quads_in_graph(
            &NamedNode::new(LO_OPEN_FACTS_GRAPH),
            None,
            Some(&NamedNode::new(LO_SYS_FACT_PROMOTED_EPOCH)),
            None,
        )
        .count();
    assert_eq!(promoted, 3);
    assert_eq!(
        snap.quads_in_graph(
            &NamedNode::new(LO_OPEN_FACTS_GRAPH),
            None,
            Some(&NamedNode::new(LO_SYS_FACT_PREDICATE)),
            None
        )
        .count(),
        3
    );

    // 测 Carbon B4：写入 Contradicted + Collapsed (collapsed_at=8) 槽位，回滚到 watermark=5
    let s_contra = OpenSlotRecord {
        slot_iri: "https://example.org/w3#SlotContra".into(),
        about: JsonTerm::Iri {
            value: "https://example.org/w3#Blade1".into(),
        },
        on_property: "https://example.org/w3#wielder".into(),
        candidates: vec![JsonTerm::Iri {
            value: "https://example.org/w3#A1".into(),
        }],
        keep_open: 2,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Contradicted,
        created_cursor: 2,
        collapsed_value: None,
        collapsed_cursor: Some(8),
        archived_cursor: None,
    };
    let s_collapsed_future = OpenSlotRecord {
        slot_iri: "https://example.org/w3#SlotFutureCollapsed".into(),
        about: JsonTerm::Iri {
            value: "https://example.org/w3#Blade2".into(),
        },
        on_property: "https://example.org/w3#wielder".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "https://example.org/w3#A1".into(),
            },
            JsonTerm::Iri {
                value: "https://example.org/w3#A2".into(),
            },
        ],
        keep_open: 1,
        collapse_guard: None,
        entangled_with: vec![],
        status: OpenLifecycleStatus::Collapsed,
        created_cursor: 3,
        collapsed_value: Some(JsonTerm::Iri {
            value: "https://example.org/w3#A1".into(),
        }),
        collapsed_cursor: Some(8),
        archived_cursor: None,
    };
    {
        let mut tx = ds.begin_write().unwrap();
        for q in serialize_open_slot_record(&s_contra)
            .into_iter()
            .chain(serialize_open_slot_record(&s_collapsed_future))
        {
            tx.insert(&q).unwrap();
        }
        // 在 LO_OPEN_SLOTS_GRAPH 插入带 rmeta:cursor 的事实前避免 cursor > watermark，保持正典 cursor <= 5
        let dummy = Quad::triple(
            Term::NamedNode(NamedNode::new("urn:ex:dummy")),
            NamedNode::new(LO_RDF_REIFIES),
            Term::Triple(Arc::new(TripleTerm::new(
                Term::NamedNode(NamedNode::new("urn:ex:x")),
                NamedNode::new("urn:ex:p"),
                Term::NamedNode(NamedNode::new("urn:ex:y")),
            ))),
        );
        let _ = dummy;
        tx.commit().unwrap();
    }

    let gate = rena_lo_spi::LoWriteGate::default();
    let reconciler = EpochOpenLifecycleReconciler {
        epoch_service: Arc::clone(&ep_svc),
    };
    let rec_ok = execute_reconcile(
        &ds,
        &gate,
        &ep_svc,
        &reconciler,
        1,
        "d_rec",
        &ReconcileRequestDto {
            cursor_watermark: 5,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: Some("rec_b4_1".into()),
        },
        None,
    )
    .unwrap();
    assert_eq!(rec_ok.cursor_watermark, 5);
    let snap2 = ds.default_graph().unwrap();
    let slots_after = rena_lo_ops::parse_open_slot_records(
        &snap2
            .quads_in_graph(&NamedNode::new(LO_OPEN_SLOTS_GRAPH), None, None, None)
            .collect::<Vec<_>>(),
    );
    let fut = slots_after
        .iter()
        .find(|s| s.slot_iri == "https://example.org/w3#SlotFutureCollapsed")
        .unwrap();
    assert_eq!(fut.status, OpenLifecycleStatus::Active);
    assert!(fut.collapsed_value.is_none());
    let contra = slots_after
        .iter()
        .find(|s| s.slot_iri == "https://example.org/w3#SlotContra")
        .unwrap();
    assert_eq!(contra.status, OpenLifecycleStatus::Forced);

    // Carbon B4: cursor_watermark < LO_SYS_ARCHIVED_SLOT_FLOOR -> 409 RECONCILE_HISTORY_COMPACTED
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_CONTROL_GRAPH)),
            s: Term::NamedNode(NamedNode::new("urn:rena:lo:dataset")),
            p: NamedNode::new(LO_SYS_ARCHIVED_SLOT_FLOOR),
            o: Term::Literal(Literal {
                lexical: "5".into(),
                datatype: Some(NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
                )),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let err_409 = execute_reconcile(
        &ds,
        &gate,
        &ep_svc,
        &reconciler,
        1,
        "d_rec",
        &ReconcileRequestDto {
            cursor_watermark: 4,
            mode: ReconcileMode::TruncateAndRecompute,
            idempotency_key: None,
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err_409, LoError::Structured { status: 409, ref code, .. } if code == "RECONCILE_HISTORY_COMPACTED"),
        "expected 409 RECONCILE_HISTORY_COMPACTED, got {err_409:?}"
    );
    assert_eq!(OpenQuotaConfig::default().max_archived_open_slots, 8_192);
    let _ = RMETA_CURSOR;
}

#[test]
fn reclassify_quads_target_explicit_named_graph_or_default() {
    let old_t = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: "https://example.org/w3#Lord".into(),
        },
        p: "https://example.org/w3#location".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/w3#Hall".into(),
        },
    };
    let new_t = JsonTripleTerm {
        s: JsonTerm::Iri {
            value: "https://example.org/w3#Lord".into(),
        },
        p: "https://example.org/w3#location".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/w3#Crypt".into(),
        },
    };
    let state_nn = NamedNode::new("urn:g:state");
    let (adds, dels) = build_reclassify_to_belief_quads(
        &BeliefReclassifySpec {
            retract_triple: old_t.clone(),
            replacement_triple: Some(new_t),
            cursor: 5,
            belief_holders: vec!["https://example.org/w3#Witness1".into()],
            valid_from_cursor: None,
        },
        Some(&state_nn),
        "rc_named",
    )
    .unwrap();
    assert!(dels
        .iter()
        .all(|q| q.g.as_ref().map(|g| g.0.as_str()) == Some("urn:g:state")));
    assert!(adds
        .iter()
        .all(|q| q.g.as_ref().map(|g| g.0.as_str()) == Some("urn:g:state")));
    let (def_adds, def_dels) = build_reclassify_to_belief_quads(
        &BeliefReclassifySpec {
            retract_triple: old_t,
            replacement_triple: None,
            cursor: 7,
            belief_holders: vec![],
            valid_from_cursor: None,
        },
        None,
        "rc_def",
    )
    .unwrap();
    assert!(def_dels.iter().all(|q| q.g.is_none()));
    assert!(def_adds.iter().all(|q| q.g.is_none()));
}
