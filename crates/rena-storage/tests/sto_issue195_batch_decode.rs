//! Issue `#195`（`RENA-STORE-I195-03`）`NodeStore` / `DiskGraph` / `NativeReadHandle`
//! 批量偏移排序与冷盘页/字符串窗口合并延迟解码 TDD 回归测试。

use rena_rdf::dict::{make_dict_term_id, term_id_generation, term_id_ordinal};
use rena_rdf::encoded::{
    frame_text, tenant_salt, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE,
};
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::node::NodeStore;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, NodeId, StorageError, WriteTx};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_BOOL: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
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

fn lit_dt(s: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: Some(nn(dt)),
        lang: None,
        dir: None,
    })
}

fn lit_lang(s: &str, lang: &str, dir: Option<BaseDir>) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir,
    })
}

fn triple(s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s: iri(s),
        p: nn(p),
        o,
    }
}

fn flip_file_byte(path: &std::path::Path, off: u64, mask: u8) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&[b[0] ^ mask]).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn disk_graph_and_native_handle_batch_decode_parity_and_outliers() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 1951, opts).unwrap();

    let tt = Term::Triple(Arc::new(TripleTerm::new(
        iri("http://example.org/tt/subject/alpha_long_segment_001"),
        nn("http://example.org/tt/predicate/relation_long"),
        lit_lang("Bonjour", "fr-Latn", Some(BaseDir::Ltr)),
    )));
    let terms = vec![
        iri("http://example.org/entity/zero_prefix/00001_very_long_segment_alpha"),
        Term::BlankNode("bn_batch_001".into()),
        plain("tiny"),
        plain("a\u{0000}b_with_nul_payload"),
        lit_dt("42", XSD_INT),
        lit_dt("042", XSD_INT),
        lit_dt("true", XSD_BOOL),
        lit_dt("3.5", XSD_DEC),
        lit_lang("Hello", "en-US", None),
        tt,
    ];

    {
        let mut tx = ds.begin_write().unwrap();
        for (i, o) in terms.iter().take(6).enumerate() {
            tx.insert(&triple(
                &format!("http://example.org/subj/cold_{i:04}"),
                "http://example.org/pred/val",
                o.clone(),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // 再提交一批未做 checkpoint 的增量（命中未冻结 dirty_slots 与 ColdRuns 混合）
    {
        let mut tx = ds.begin_write().unwrap();
        for (i, o) in terms.iter().skip(6).enumerate() {
            tx.insert(&triple(
                &format!("http://example.org/subj/hot_{i:04}"),
                "http://example.org/pred/val",
                o.clone(),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let g = ds.default_graph().unwrap();
    let h = g.parallel_read_handle().expect("native handle");

    let mut ids: Vec<NodeId> = Vec::new();
    let cursor = g
        .open_id_scan_cursor(rena_storage::DEFAULT_GRAPH, None, None, None)
        .expect("id scan cursor");
    for res in cursor {
        let (s_id, p_ord, o_id) = res.unwrap();
        let p_id = h.pred_ord_to_term_id(p_ord).unwrap().unwrap();
        ids.push(s_id);
        ids.push(p_id);
        ids.push(o_id);
    }

    // 追加异常值：0、非法 tag 5、未分配高 ordinal、错 generation、重复与乱序
    let sample_dict = *ids
        .iter()
        .find(|&&id| rena_rdf::dict::is_dict_term_id(id) && term_id_ordinal(id) > 0)
        .unwrap();
    let wrong_gen_id = make_dict_term_id(
        rena_rdf::dict::term_id_type(sample_dict),
        term_id_generation(sample_dict).wrapping_add(1),
        term_id_ordinal(sample_dict),
    )
    .unwrap();
    let bad_tag_id: NodeId = (0xFu64 << 60) | 1;
    let missing_ord_id = make_dict_term_id(TAG_NAMED_NODE, 0, 9_999_999).unwrap();

    ids.push(0);
    ids.push(bad_tag_id);
    ids.push(missing_ord_id);
    ids.push(wrong_gen_id);
    ids.extend(ids.clone());
    ids.reverse();

    // 空切片与长度不匹配检查
    let mut empty_out = Vec::new();
    g.decode_term_ids_batch(&[], &mut empty_out).unwrap();
    h.decode_term_ids_batch(&[], &mut empty_out).unwrap();

    let mut bad_out = vec![None; ids.len() - 1];
    assert!(matches!(
        g.decode_term_ids_batch(&ids, &mut bad_out),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        h.decode_term_ids_batch(&ids, &mut bad_out),
        Err(StorageError::Corruption(_))
    ));

    let mut g_out = vec![Some(plain("stale_poison")); ids.len()];
    let mut h_out = vec![Some(plain("stale_poison")); ids.len()];
    g.decode_term_ids_batch(&ids, &mut g_out).unwrap();
    h.decode_term_ids_batch(&ids, &mut h_out).unwrap();
    assert_eq!(g_out, h_out);

    for (idx, &id) in ids.iter().enumerate() {
        let single = g.decode_term_id(id).unwrap();
        assert_eq!(
            g_out[idx], single,
            "mismatch at idx={idx}, id={id:#018x}, single={single:?}"
        );
    }
    // 验证非法槽均精确返回 None
    let pos_zero = ids.iter().position(|&id| id == 0).unwrap();
    let pos_bad = ids.iter().position(|&id| id == bad_tag_id).unwrap();
    let pos_miss = ids.iter().position(|&id| id == missing_ord_id).unwrap();
    let pos_gen = ids.iter().position(|&id| id == wrong_gen_id).unwrap();
    assert_eq!(g_out[pos_zero], None);
    assert_eq!(g_out[pos_bad], None);
    assert_eq!(g_out[pos_miss], None);
    assert_eq!(g_out[pos_gen], None);
}

#[test]
fn v8_reopen_zero_cache_shuffled_coalescing_and_v7_parity() {
    let dir = tempfile::tempdir().unwrap();
    let build_opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let mut expected_terms = Vec::new();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 1952, build_opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        // > 400 条保证 nodes.dat 至少跨 3 个 4 KiB 页（每页 151 槽），且字符串跨 > 64 KiB RST8
        for i in 0..420u32 {
            let s = format!(
                "http://coalesce.example.org/ns/grp_{:02}/item_{:04}_padding_{}",
                i % 7,
                i,
                "x".repeat(160)
            );
            let o_str = format!("payload_{:04}_{}", i, "y".repeat(140));
            let q = triple(
                &s,
                "http://coalesce.example.org/pred/attr_long_name",
                if i % 3 == 0 {
                    lit_lang(&o_str, "en-GB", None)
                } else {
                    plain(&o_str)
                },
            );
            expected_terms.push(q.s.clone());
            expected_terms.push(q.o.clone());
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }

    // 禁用全部词典与页缓存重开，强制批解码真实读冷盘
    let zero_cache_opts = DiskOptions {
        dict_cache_max_bytes: 0,
        page_cache_max_bytes: 0,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 1952, zero_cache_opts).unwrap();
    assert_eq!(ds.v8_storage_stats().unwrap().storage_format, 8);
    let g = ds.default_graph().unwrap();

    let mut ids: Vec<NodeId> = expected_terms
        .iter()
        .map(|t| match g.resolve_term_id(t) {
            rena_storage::ResolvedTermId::Found(id) => id,
            other => panic!("expected term id for {t:?}, got {other:?}"),
        })
        .collect();
    // 打乱顺序验证按 ordinal / str_off 排序与散射正确性
    let n = ids.len();
    for i in 0..n {
        let j = (i * 37 + 13) % n;
        ids.swap(i, j);
        expected_terms.swap(i, j);
    }

    let mut out1 = vec![None; ids.len()];
    g.decode_term_ids_batch(&ids, &mut out1).unwrap();
    for (idx, exp) in expected_terms.iter().enumerate() {
        assert_eq!(out1[idx].as_ref(), Some(exp), "cold batch idx={idx}");
    }
    // 复读同一批（验证 decode_memo 命中与一致性）
    let mut out2 = vec![None; ids.len()];
    g.decode_term_ids_batch(&ids, &mut out2).unwrap();
    assert_eq!(out2, out1);

    let _ = (TAG_LITERAL_HASH, TAG_LITERAL_INLINE, frame_text);
}

#[test]
fn v7_node_store_batch_decode_parity_and_tombstones() {
    // v7 回退路径对拍（含 inline_scalars=true 常规标量与 remove_term 墓碑）
    let v7_dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(77);
    let ns7 = NodeStore::open_v7(v7_dir.path(), salt).unwrap();
    let v7_terms = vec![
        iri("http://v7.example.org/a/long_name_for_v7_test"),
        plain("v7_short"),
        plain("v7_long_string_payload_for_str_store_verification"),
        lit_dt("99", XSD_INT),
        lit_dt("099", XSD_INT),
        Term::BlankNode("v7bnode".into()),
    ];
    let mut v7_ids = Vec::new();
    for t in &v7_terms {
        v7_ids.push(ns7.encode_term(t).unwrap());
    }
    let removed_id = ns7
        .encode_term(&iri("http://v7.example.org/tombstone"))
        .unwrap();
    ns7.remove_term(&iri("http://v7.example.org/tombstone"))
        .unwrap();
    ns7.flush().unwrap();
    ns7.debug_clear_caches().unwrap();

    let mut q_ids = v7_ids.clone();
    q_ids.push(removed_id);
    q_ids.push(0);
    let mut v7_out = vec![None; q_ids.len()];
    ns7.decode_term_ids_batch(&q_ids, &mut v7_out).unwrap();
    for (idx, exp) in v7_terms.iter().enumerate() {
        assert_eq!(v7_out[idx].as_ref(), Some(exp));
    }
    assert_eq!(v7_out[v7_terms.len()], None);
    assert_eq!(v7_out[v7_terms.len() + 1], None);
}

#[test]
fn v8_batch_decode_propagates_corrupt_node_page_and_str_frame() {
    // 1. 损坏 nodes.dat 第 1 页内容触发 CRC Corruption
    let dir1 = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        dict_cache_max_bytes: 0,
        page_cache_max_bytes: 0,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let target_term = iri("http://corrupt.example.org/entity/one_long_enough_for_str_store");
    {
        let ds = DiskDataset::open_with_options(dir1.path(), 1953, opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: target_term.clone(),
            p: nn("http://corrupt.example.org/p"),
            o: plain("long_object_payload_to_force_str_store_read_0123456789abcdef"),
        })
        .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    flip_file_byte(&dir1.path().join("nodes.dat"), 4096 + 20, 0xFF);
    let full_opts = DiskOptions {
        verify_on_open: rena_storage::v8::VerifyOnOpenMode::Full,
        ..opts
    };
    let reopen_err = DiskDataset::open_with_options(dir1.path(), 1953, full_opts);
    assert!(matches!(reopen_err, Err(StorageError::Corruption(_))));

    // 打开零缓存只读/读写实例后，在打开后再篡改 nodes.dat 页体，验证 batch_decode 直抓页 CRC 损坏
    let dir1b = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open_with_options(dir1b.path(), 1953, opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: target_term.clone(),
            p: nn("http://corrupt.example.org/p"),
            o: plain("long_object_payload_to_force_str_store_read_0123456789abcdef"),
        })
        .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let ds_open_nodes = DiskDataset::open_with_options(dir1b.path(), 1953, opts).unwrap();
    let g_bad_nodes = ds_open_nodes.default_graph().unwrap();
    let bad_node_id = match g_bad_nodes.resolve_term_id(&target_term) {
        rena_storage::ResolvedTermId::Found(id) => id,
        other => panic!("expected term id via rdic, got {other:?}"),
    };
    flip_file_byte(&dir1b.path().join("nodes.dat"), 4096 + 20, 0xFF);
    let mut out = vec![None; 1];
    assert!(matches!(
        g_bad_nodes.decode_term_ids_batch(&[bad_node_id], &mut out),
        Err(StorageError::Corruption(_))
    ));

    // 2. 损坏 str_store.dat 尾帧触发 RST8 帧校验 Corruption（打开零缓存后篡改以直测批解码）
    let dir2 = tempfile::tempdir().unwrap();
    let target_obj = plain("corrupt_str_payload_long_enough_to_miss_inline_0123456789abcdef");
    {
        let ds = DiskDataset::open_with_options(dir2.path(), 1954, opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: None,
            s: target_term.clone(),
            p: nn("http://corrupt.example.org/p"),
            o: target_obj.clone(),
        })
        .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let ds_bad_str = DiskDataset::open_with_options(dir2.path(), 1954, opts).unwrap();
    let g_bad_str = ds_bad_str.default_graph().unwrap();
    let obj_id = match g_bad_str.resolve_term_id(&target_obj) {
        rena_storage::ResolvedTermId::Found(id) => id,
        other => panic!("expected term id for obj, got {other:?}"),
    };
    let str_path = dir2.path().join("str_store.dat");
    let str_len = std::fs::metadata(&str_path).unwrap().len();
    assert!(str_len > 20);
    flip_file_byte(&str_path, str_len - 2, 0x5A);
    let mut out_str = vec![None; 1];
    assert!(matches!(
        g_bad_str.decode_term_ids_batch(&[obj_id], &mut out_str),
        Err(StorageError::Corruption(_))
    ));
}
