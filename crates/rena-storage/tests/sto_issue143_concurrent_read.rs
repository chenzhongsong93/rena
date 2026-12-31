//! #143 存储并发读与原始 ID 探针回归锁：
//! - 覆盖 `PageStore`（`AtomicU64` + 锁外校验 + Unix `RwLock` 并发 `read_exact_at`）、
//!   64 路缓存行对齐 `NodeStore` / `ShardedDecodeMemo`（超 `8192` 上界）及 `DiskGraph`
//!   `resolve_graph_id` / `for_each_pred_object_by_id` / `for_each_subject_by_ids` / 连续同 ID 缓存。

use rena_rdf::encoded::tenant_salt;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::node::NodeStore;
use rena_storage::page::PageStore;
use rena_storage::{
    Dataset, DiskDataset, Graph, MemoryDataset, ResolvedGraphId, ResolvedGraphPred, WriteTx,
};
use std::sync::{Arc, Barrier};

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn term_iri(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lang_lit(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
}

fn quad_sort_key(q: &Quad) -> String {
    format!("{:?}|{:?}|{:?}|{:?}", q.g, q.s, q.p, q.o)
}

#[test]
fn sto_143_disk_concurrent_reads_and_id_probes_match_memory_after_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let disk = DiskDataset::open(dir.path(), 143).expect("open disk");
    let mem = MemoryDataset::new(143);

    let g1 = nn("urn:issue143:g1");
    let g2 = nn("urn:issue143:g2");
    let g_missing = nn("urn:issue143:missing");
    let p_type = nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let p_name = nn("https://ex.dev/name");
    let p_note = nn("https://ex.dev/note");
    let c_rel = term_iri("https://ex.dev/Rel");
    let c_char = term_iri("https://ex.dev/Char");

    let mut batch: Vec<Quad> = Vec::with_capacity(11_000);
    // 默认图 + 命名图 g1（含 >10,500 唯一字面量以压穿 8192 DecodeMemo 上限）+ 命名图 g2
    batch.push(Quad::triple(
        term_iri("https://ex.dev/def/s1"),
        p_type.clone(),
        c_char.clone(),
    ));
    batch.push(Quad::triple(
        term_iri("https://ex.dev/def/s1"),
        p_name.clone(),
        lang_lit("DefaultHero", "en"),
    ));
    for i in 0..500u32 {
        let subj = term_iri(&format!("https://ex.dev/g1/e{i}"));
        let ty = if i % 2 == 0 { &c_rel } else { &c_char };
        batch.push(Quad {
            g: Some(g1.clone()),
            s: subj.clone(),
            p: p_type.clone(),
            o: ty.clone(),
        });
        batch.push(Quad {
            g: Some(g1.clone()),
            s: subj.clone(),
            p: p_name.clone(),
            o: lit(&format!("实体-{i:04}")),
        });
        for k in 0..20u32 {
            batch.push(Quad {
                g: Some(g1.clone()),
                s: subj.clone(),
                p: p_note.clone(),
                o: lit(&format!("唯一注释-{i:04}-{k:02}")),
            });
        }
    }
    batch.push(Quad {
        g: Some(g2.clone()),
        s: term_iri("https://ex.dev/g2/x"),
        p: p_name.clone(),
        o: lang_lit("NamedTag", "EN"),
    });

    {
        let mut dtx = disk.begin_write().expect("disk tx");
        let mut mtx = mem.begin_write().expect("mem tx");
        for q in &batch {
            dtx.insert(q).expect("disk insert");
            mtx.insert(q).expect("mem insert");
        }
        dtx.commit().expect("disk commit");
        mtx.commit().expect("mem commit");
    }
    disk.checkpoint().expect("checkpoint");
    drop(disk);

    // 冷重开：强制所有节点页走 PageStore -> read_page_cached -> decode_memo 并发预热路径
    let reopened = Arc::new(DiskDataset::open(dir.path(), 143).expect("reopen disk"));
    let mg = mem.default_graph().expect("mem graph");
    let dg = reopened.default_graph().expect("disk graph");

    assert_eq!(dg.resolve_graph_id(None), ResolvedGraphId::Found(u64::MAX));
    assert_eq!(
        dg.resolve_graph_id(Some(&g_missing)),
        ResolvedGraphId::NotFound
    );
    let g1_id = match dg.resolve_graph_id(Some(&g1)) {
        ResolvedGraphId::Found(id) => id,
        other => panic!("expected Found graph id for g1, got {other:?}"),
    };
    let (g1_pred_gid, p_type_ord) = match dg.resolve_graph_pred_ids(Some(&g1), &p_type) {
        ResolvedGraphPred::Found(gid, pord) => (gid, pord),
        other => panic!("expected Found graph pred id, got {other:?}"),
    };
    assert_eq!(g1_id, g1_pred_gid);

    // 验证 quads / quads_in_graph 全量与 MemoryDataset 逐字一致
    let mut mem_def: Vec<String> = mg
        .quads(None, None, None)
        .map(|q| quad_sort_key(&q))
        .collect();
    let mut disk_def: Vec<String> = dg
        .quads(None, None, None)
        .map(|q| quad_sort_key(&q))
        .collect();
    mem_def.sort();
    disk_def.sort();
    assert_eq!(disk_def, mem_def);

    let mut mem_g1: Vec<String> = mg
        .quads_in_graph(&g1, None, None, None)
        .map(|q| quad_sort_key(&q))
        .collect();
    let mut disk_g1: Vec<String> = dg
        .quads_in_graph(&g1, None, None, None)
        .map(|q| quad_sort_key(&q))
        .collect();
    mem_g1.sort();
    disk_g1.sort();
    assert_eq!(disk_g1, mem_g1);
    assert_eq!(disk_g1.len(), 500 * 22);

    // 验证 for_each_pred_object_by_id（已知主语与缺失主语）及 for_each_subject_by_ids
    let target_s = term_iri("https://ex.dev/g1/e42");
    let mut expected_po: Vec<String> = mg
        .quads_in_graph(&g1, Some(&target_s), None, None)
        .map(|q| format!("{:?}|{:?}", q.p, q.o))
        .collect();
    expected_po.sort();
    let mut got_po = Vec::new();
    assert!(
        dg.for_each_pred_object_by_id(g1_id, &target_s, &mut |p, o| {
            got_po.push(format!("{p:?}|{o:?}"));
        })
    );
    got_po.sort();
    assert_eq!(got_po, expected_po);
    assert_eq!(got_po.len(), 22);

    let mut missing_po = Vec::new();
    assert!(dg.for_each_pred_object_by_id(
        g1_id,
        &term_iri("https://ex.dev/g1/missing"),
        &mut |p, o| missing_po.push((p, o))
    ));
    assert!(missing_po.is_empty());

    let mut expected_rel: Vec<String> = mg
        .quads_in_graph(&g1, None, Some(&p_type), Some(&c_rel))
        .map(|q| format!("{:?}", q.s))
        .collect();
    expected_rel.sort();
    let mut got_rel = Vec::new();
    assert!(
        dg.for_each_subject_by_ids(g1_id, p_type_ord, &c_rel, &mut |s| {
            got_rel.push(format!("{s:?}"));
        })
    );
    got_rel.sort();
    assert_eq!(got_rel, expected_rel);
    assert_eq!(got_rel.len(), 250);

    // 12 线程并发读压测（混合全扫描、开放谓语直查与反向主语直查）
    let threads = 12usize;
    let barrier = Arc::new(Barrier::new(threads));
    let expected_g1_ref = Arc::new(disk_g1);
    let expected_rel_ref = Arc::new(expected_rel);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let ds = Arc::clone(&reopened);
            let bar = Arc::clone(&barrier);
            let exp_g1 = Arc::clone(&expected_g1_ref);
            let exp_rel = Arc::clone(&expected_rel_ref);
            let g1 = g1.clone();
            let c_rel = c_rel.clone();
            handles.push(scope.spawn(move || {
                bar.wait();
                let g = ds.default_graph().expect("thread graph");
                let mut rows: Vec<String> = g
                    .quads_in_graph(&g1, None, None, None)
                    .map(|q| quad_sort_key(&q))
                    .collect();
                rows.sort();
                assert_eq!(&rows, exp_g1.as_ref(), "thread {tid} g1 mismatch");

                let gid = match g.resolve_graph_id(Some(&g1)) {
                    ResolvedGraphId::Found(id) => id,
                    other => panic!("thread {tid} missing g1 id: {other:?}"),
                };
                for idx in (0..500u32).step_by(5) {
                    let s = term_iri(&format!(
                        "https://ex.dev/g1/e{}",
                        (idx + tid as u32 * 7) % 500
                    ));
                    let mut cnt = 0usize;
                    assert!(g.for_each_pred_object_by_id(gid, &s, &mut |_, _| cnt += 1));
                    assert_eq!(cnt, 22);
                }

                let mut rels = Vec::new();
                assert!(
                    g.for_each_subject_by_ids(gid, p_type_ord, &c_rel, &mut |s| {
                        rels.push(format!("{s:?}"));
                    })
                );
                rels.sort();
                assert_eq!(
                    &rels,
                    exp_rel.as_ref(),
                    "thread {tid} reverse subj mismatch"
                );
            }));
        }
        for h in handles {
            h.join().expect("reader thread panicked");
        }
    });
}

#[test]
fn sto_143_concurrent_nodestore_memo_bounds_under_64_shards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let nodes = Arc::new(NodeStore::open(dir.path(), tenant_salt(143)).expect("open nodes"));
    let total = 10_200usize;
    let mut ids = Vec::with_capacity(total);
    let mut expected = Vec::with_capacity(total);
    for i in 0..total {
        let t = if i % 3 == 0 {
            lit(&format!("并发测试长字面量载荷-{i:05}-{}", "a".repeat(24)))
        } else {
            term_iri(&format!("https://ex.dev/node/{i:05}"))
        };
        let id = nodes.encode_term(&t).expect("encode");
        ids.push(id);
        expected.push(t);
    }
    nodes.flush().expect("flush");
    let ids = Arc::new(ids);
    let expected = Arc::new(expected);
    let threads = 12usize;
    let barrier = Arc::new(Barrier::new(threads));

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let n = Arc::clone(&nodes);
            let ids = Arc::clone(&ids);
            let exp = Arc::clone(&expected);
            let bar = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                bar.wait();
                for round in 0..2 {
                    for offset in 0..total {
                        let idx = (offset * 7 + tid * 31 + round) % total;
                        let got = n.decode_to_term(ids[idx]).expect("decode");
                        assert_eq!(got.as_ref(), Some(&exp[idx]), "id decode mismatch at {idx}");
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("nodestore reader thread panicked");
        }
    });

    let (entries, bytes, entry_cap, byte_cap) =
        nodes.debug_decode_memo_resources().expect("memo stats");
    assert_eq!(entry_cap, 8192);
    assert_eq!(byte_cap, 16 * 1024 * 1024);
    assert!(entries <= entry_cap, "entries {entries} > {entry_cap}");
    assert!(bytes <= byte_cap, "bytes {bytes} > {byte_cap}");
}

#[test]
fn sto_143_pagestore_concurrent_reads_verify_all_pages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let page_path = dir.path().join("concurrent.pages");
    let page_count = 256u64;
    {
        let ps = PageStore::create_or_open(&page_path).expect("create");
        for pid in 0..page_count {
            let mut body = vec![0u8; 4080];
            for (i, b) in body.iter_mut().enumerate() {
                *b = ((pid as usize + i * 13) & 0xff) as u8;
            }
            ps.write_page(pid, &body).expect("write page");
        }
        ps.sync().expect("sync");
    }

    let ro = Arc::new(PageStore::open_readonly(&page_path).expect("open readonly"));
    assert_eq!(ro.page_count().expect("page count"), page_count);
    let threads = 12usize;
    let barrier = Arc::new(Barrier::new(threads));

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let ps = Arc::clone(&ro);
            let bar = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                bar.wait();
                for step in 0..(page_count * 2) {
                    let pid = (step + tid as u64 * 19) % page_count;
                    let page = ps.read_page(pid).expect("read page");
                    assert_eq!(page[16], (pid & 0xff) as u8);
                    assert_eq!(page[17], ((pid as usize + 13) & 0xff) as u8);
                }
            }));
        }
        for h in handles {
            h.join().expect("page reader thread panicked");
        }
    });
}
