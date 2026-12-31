//! Issue #147 存储层原生 TermId 分块游标、含空具名图清单与严格代次映射测试

use rena_rdf::dict::{make_dict_term_id, term_id_generation, term_id_ordinal, term_id_top_nibble};
use rena_rdf::encoded::{tenant_salt, TAG_NAMED_NODE};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::node::NodeStore;
use rena_storage::page::PAGE_SIZE;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, ResolvedGraphId, ResolvedGraphPred, ResolvedTermId,
    StorageError, WriteTx, DEFAULT_GRAPH,
};
use std::collections::{BTreeSet, HashSet};

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn decode_triple_set<G: Graph>(
    g: &G,
    graph_iri: Option<&NamedNode>,
    raw: Vec<(u64, u32, u64)>,
) -> HashSet<Quad> {
    let mut out = HashSet::new();
    for (s_id, p_ord, o_id) in raw {
        let s = g.decode_term_id(s_id).unwrap().expect("subject term");
        let p_id = g.pred_ord_to_term_id(p_ord).unwrap().expect("predicate id");
        let Term::NamedNode(p) = g.decode_term_id(p_id).unwrap().expect("pred term") else {
            panic!("predicate must be NamedNode");
        };
        let o = g.decode_term_id(o_id).unwrap().expect("object term");
        out.insert(Quad {
            g: graph_iri.cloned(),
            s,
            p,
            o,
        });
    }
    out
}

#[test]
fn t02_eight_pattern_raw_cursors_default_and_named_cross_chunk_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 147).unwrap();

    let g1 = nn("urn:test:g1");
    let s_hot = Term::NamedNode(nn("urn:test:s_hot"));
    let s_other = Term::NamedNode(nn("urn:test:s_other"));
    let o_hot = Term::NamedNode(nn("urn:test:o_hot"));
    let o_pair = Term::NamedNode(nn("urn:test:o_pair"));
    let p_main = nn("urn:test:p_main");
    let p_alt = nn("urn:test:p_alt");

    {
        let mut tx = ds.begin_write().unwrap();
        // 高扇出主语 s_hot 配 220 个谓语（跨越 CHUNK=64 三轮），其中仅 p_main & p_alt 指向 o_hot
        for i in 0..220usize {
            let p = if i == 17 {
                p_main.clone()
            } else if i == 150 {
                p_alt.clone()
            } else {
                nn(&format!("urn:test:p_fanout_{i:03}"))
            };
            let o = if i == 17 || i == 150 {
                o_hot.clone()
            } else {
                Term::NamedNode(nn(&format!("urn:test:o_fanout_{i:03}")))
            };
            for target_g in [None, Some(g1.clone())] {
                tx.insert(&Quad {
                    g: target_g,
                    s: s_hot.clone(),
                    p: p.clone(),
                    o: o.clone(),
                })
                .unwrap();
            }
        }
        // 多主语共享 (p_main, o_pair) 跨越 CHUNK=64，及 s_hot 在 p_main 下多客体跨越 CHUNK=64
        for i in 0..160usize {
            let si = Term::NamedNode(nn(&format!("urn:test:s_sub_{i:03}")));
            let oi = Term::NamedNode(nn(&format!("urn:test:o_sub_{i:03}")));
            for target_g in [None, Some(g1.clone())] {
                tx.insert(&Quad {
                    g: target_g.clone(),
                    s: si.clone(),
                    p: p_main.clone(),
                    o: o_pair.clone(),
                })
                .unwrap();
                tx.insert(&Quad {
                    g: target_g,
                    s: s_hot.clone(),
                    p: p_main.clone(),
                    o: oi.clone(),
                })
                .unwrap();
            }
        }
        // 插入混合非词典内联整数对象，核对原生 raw_id 游标透传
        for i in 0..75i64 {
            for target_g in [None, Some(g1.clone())] {
                tx.insert(&Quad {
                    g: target_g,
                    s: s_other.clone(),
                    p: p_alt.clone(),
                    o: lit(&format!("val_{i}")),
                })
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    let g = ds.default_graph().unwrap();
    assert!(g.supports_native_term_ids());

    let ResolvedGraphId::Found(g1_id) = g.resolve_graph_id(Some(&g1)) else {
        panic!("g1 must resolve");
    };
    let ResolvedTermId::Found(s_hot_id) = g.resolve_term_id(&s_hot) else {
        panic!("s_hot must resolve");
    };
    let ResolvedTermId::Found(o_hot_id) = g.resolve_term_id(&o_hot) else {
        panic!("o_hot must resolve");
    };
    let ResolvedTermId::Found(o_pair_id) = g.resolve_term_id(&o_pair) else {
        panic!("o_pair must resolve");
    };
    let ResolvedGraphPred::Found(_, p_main_ord) = g.resolve_graph_pred_ids(None, &p_main) else {
        panic!("p_main must resolve");
    };

    type RawScanExpectation<'a> = (
        Option<u64>,
        Option<u32>,
        Option<u64>,
        Option<&'a Term>,
        Option<&'a NamedNode>,
        Option<&'a Term>,
    );
    let cases: Vec<RawScanExpectation<'_>> = vec![
        (
            Some(s_hot_id),
            Some(p_main_ord),
            Some(o_hot_id),
            Some(&s_hot),
            Some(&p_main),
            Some(&o_hot),
        ),
        (
            Some(s_hot_id),
            Some(p_main_ord),
            None,
            Some(&s_hot),
            Some(&p_main),
            None,
        ),
        // 高扇出 (Some(s), None, Some(o))：直走 osp/gosp 零后过滤
        (
            Some(s_hot_id),
            None,
            Some(o_hot_id),
            Some(&s_hot),
            None,
            Some(&o_hot),
        ),
        (Some(s_hot_id), None, None, Some(&s_hot), None, None),
        (
            None,
            Some(p_main_ord),
            Some(o_pair_id),
            None,
            Some(&p_main),
            Some(&o_pair),
        ),
        (None, Some(p_main_ord), None, None, Some(&p_main), None),
        (None, None, Some(o_hot_id), None, None, Some(&o_hot)),
        (None, None, None, None, None, None),
    ];

    for (g_opt, g_id) in [(None, DEFAULT_GRAPH), (Some(&g1), g1_id)] {
        for &(s_raw, p_raw, o_raw, s_ref, p_ref, o_ref) in &cases {
            let cursor = g
                .open_id_scan_cursor(g_id, s_raw, p_raw, o_raw)
                .expect("native scan cursor supported");
            let raw_rows: Vec<(u64, u32, u64)> = cursor.map(Result::unwrap).collect();
            let got = decode_triple_set(&g, g_opt, raw_rows.clone());
            let expected: HashSet<Quad> = match g_opt {
                None => g.quads(s_ref, p_ref, o_ref).collect(),
                Some(gn) => g.quads_in_graph(gn, s_ref, p_ref, o_ref).collect(),
            };
            assert_eq!(raw_rows.len(), expected.len(), "no duplicates in raw scan");
            assert_eq!(
                got, expected,
                "mismatch for g={g_opt:?} pattern=({s_raw:?},{p_raw:?},{o_raw:?})"
            );
        }

        // 双槽游标、开放谓词对游标与精确存在性探测
        let obj_ids: Vec<u64> = g
            .open_subject_pred_object_id_cursor(g_id, p_main_ord, s_hot_id)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(obj_ids.len(), 161, "160 o_sub + o_hot across chunks");

        let subj_ids: Vec<u64> = g
            .open_object_pred_subject_id_cursor(g_id, p_main_ord, o_pair_id)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(subj_ids.len(), 160, "160 subjects across chunks");

        let po_pairs: Vec<(u32, u64)> = g
            .open_subject_pred_object_pair_id_cursor(g_id, s_hot_id)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(po_pairs.len(), 220 + 160);

        assert_eq!(
            g.contains_raw_ids(g_id, s_hot_id, p_main_ord, o_hot_id),
            Some(true)
        );
        assert_eq!(
            g.contains_raw_ids(g_id, s_hot_id, p_main_ord, o_pair_id),
            Some(false)
        );

        // 0xF 临时查询句柄必须 O(1) 安全返回空游标 / Some(false)
        let eph_id = 0xF000_0000_0000_0001u64;
        assert_eq!(
            g.contains_raw_ids(g_id, eph_id, p_main_ord, o_hot_id),
            Some(false)
        );
        assert_eq!(
            g.contains_raw_ids(g_id, s_hot_id, p_main_ord, eph_id),
            Some(false)
        );
        assert_eq!(
            g.contains_raw_ids(eph_id, s_hot_id, p_main_ord, o_hot_id),
            Some(false)
        );
        assert_eq!(
            g.open_subject_pred_object_id_cursor(g_id, p_main_ord, eph_id)
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            g.open_object_pred_subject_id_cursor(g_id, p_main_ord, eph_id)
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            g.open_subject_pred_object_pair_id_cursor(g_id, eph_id)
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            g.open_id_scan_cursor(g_id, Some(eph_id), None, Some(o_hot_id))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            g.open_id_scan_cursor(eph_id, None, None, None)
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn t02_named_graph_ids_include_empty_graphs_matching_named_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let g_empty = nn("urn:graph:created_empty");
    let g_cleared = nn("urn:graph:cleared_empty");
    let g_live = nn("urn:graph:non_empty");

    {
        let ds = DiskDataset::open(dir.path(), 147).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.create_graph(&g_empty).unwrap();
        tx.insert(&Quad {
            g: Some(g_cleared.clone()),
            s: Term::NamedNode(nn("urn:s")),
            p: nn("urn:p"),
            o: lit("gone"),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(g_live.clone()),
            s: Term::NamedNode(nn("urn:s")),
            p: nn("urn:p"),
            o: lit("stay"),
        })
        .unwrap();
        tx.commit().unwrap();

        let mut tx2 = ds.begin_write().unwrap();
        assert!(tx2
            .remove(&Quad {
                g: Some(g_cleared.clone()),
                s: Term::NamedNode(nn("urn:s")),
                p: nn("urn:p"),
                o: lit("gone"),
            })
            .unwrap());
        tx2.commit().unwrap();

        let snap = ds.default_graph().unwrap();
        let ids = snap
            .named_graph_ids()
            .expect("DiskGraph must expose named_graph_ids");
        let expected_names: BTreeSet<NamedNode> = snap.named_graphs().collect();
        let mut decoded_names = BTreeSet::new();
        for id in &ids {
            let Term::NamedNode(n) = snap.decode_term_id(*id).unwrap().unwrap() else {
                panic!("graph id must decode to NamedNode");
            };
            decoded_names.insert(n);
        }
        assert_eq!(decoded_names, expected_names);
        assert!(decoded_names.contains(&g_empty));
        assert!(decoded_names.contains(&g_cleared));
        assert!(decoded_names.contains(&g_live));

        ds.checkpoint().unwrap();
    }

    // 重开恢复后同样完整包含空具名图
    let ds = DiskDataset::open(dir.path(), 147).unwrap();
    let snap = ds.default_graph().unwrap();
    let ids = snap.named_graph_ids().unwrap();
    let decoded_names: BTreeSet<NamedNode> = ids
        .into_iter()
        .map(|id| match snap.decode_term_id(id).unwrap().unwrap() {
            Term::NamedNode(n) => n,
            other => panic!("unexpected term {other:?}"),
        })
        .collect();
    let expected_names: BTreeSet<NamedNode> = snap.named_graphs().collect();
    assert_eq!(decoded_names, expected_names);
    assert_eq!(decoded_names.len(), 3);
}

#[test]
fn t02b_pred_ord_generation_fidelity_tombstone_and_cold_crc_error() {
    let dir = tempfile::tempdir().unwrap();

    // 第 1 阶段：写足够多词条确保 nodes.dat 至少跨到页 1（每页 72 槽），并制造墓碑以提升 NodeStore generation >= 1
    let tomb_nn = nn("urn:gen:tombstone_term");
    {
        let ds = DiskDataset::open(dir.path(), 147).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..90usize {
            tx.insert(&Quad {
                g: None,
                s: Term::NamedNode(nn(&format!("urn:gen:s_{i}"))),
                p: nn("urn:gen:base_p"),
                o: lit(&format!("gen_lit_{i}")),
            })
            .unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let tomb_id;
    {
        let ns = NodeStore::open_v8(dir.path(), tenant_salt(147)).unwrap();
        tomb_id = ns.encode_term(&Term::NamedNode(tomb_nn.clone())).unwrap();
        assert!(ns.remove_term(&Term::NamedNode(tomb_nn)).unwrap());
        ns.flush().unwrap();
    }

    let ds = DiskDataset::open_with_options(
        dir.path(),
        147,
        DiskOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
            enable_ifa: true,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let pred_gen = nn("urn:gen:pred_gen1");
    let lit_term = lit("not_a_predicate");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: Term::NamedNode(nn("urn:gen:s_new")),
            p: pred_gen.clone(),
            o: lit_term.clone(),
        })
        .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }

    let g = ds.default_graph().unwrap();
    let ResolvedGraphPred::Found(_, pred_ord) = g.resolve_graph_pred_ids(None, &pred_gen) else {
        panic!("pred_gen must resolve");
    };
    let ResolvedTermId::Found(lit_id) = g.resolve_term_id(&lit_term) else {
        panic!("lit_term must resolve");
    };

    // 1. 非零 generation 严格保真往返
    let roundtrip_id = g.pred_ord_to_term_id(pred_ord).unwrap().expect("live pred");
    assert!(
        term_id_generation(roundtrip_id) >= 1,
        "must preserve real non-zero generation, got {roundtrip_id:#x}"
    );
    assert_eq!(term_id_ordinal(roundtrip_id), pred_ord);
    assert_eq!(g.term_id_to_pred_ord(roundtrip_id).unwrap(), Some(pred_ord));

    // 2. 错代次 TermId 必拒
    let stale_id = make_dict_term_id(TAG_NAMED_NODE, 0, pred_ord).unwrap();
    assert_ne!(stale_id, roundtrip_id);
    assert_eq!(g.term_id_to_pred_ord(stale_id).unwrap(), None);

    // 3. 墓碑 ordinal / 墓碑 TermId / 非 NamedNode / 0xA..=0xF 内联句柄均返回 Ok(None)
    assert_eq!(
        g.pred_ord_to_term_id(term_id_ordinal(tomb_id)).unwrap(),
        None
    );
    assert_eq!(g.term_id_to_pred_ord(tomb_id).unwrap(), None);
    assert_eq!(
        g.pred_ord_to_term_id(term_id_ordinal(lit_id)).unwrap(),
        None
    );
    assert_eq!(g.term_id_to_pred_ord(lit_id).unwrap(), None);
    let inline_int = 0xB800_0000_0000_0001u64;
    assert_eq!(term_id_top_nibble(inline_int), 0xB);
    assert_eq!(g.term_id_to_pred_ord(inline_int).unwrap(), None);
    assert_eq!(
        g.term_id_to_pred_ord(0xF000_0000_0000_0001u64).unwrap(),
        None
    );

    // 4. 损坏 nodes.dat 对应 pred_ord 所在槽位页，无页缓存下必上抛 StorageError::Corruption
    let nodes_path = dir.path().join("nodes.dat");
    let mut bytes = std::fs::read(&nodes_path).unwrap();
    let pid = (1 + ((pred_ord as u64 - 1) / rena_storage::node::SLOTS_PER_PAGE_V2)) as usize;
    assert!(
        bytes.len() > pid * PAGE_SIZE + 32,
        "expected page {pid} in nodes.dat"
    );
    bytes[pid * PAGE_SIZE + 32] ^= 0xFF;
    std::fs::write(&nodes_path, &bytes).unwrap();

    assert!(matches!(
        g.pred_ord_to_term_id(pred_ord),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        g.term_id_to_pred_ord(roundtrip_id),
        Err(StorageError::Corruption(_))
    ));
}
