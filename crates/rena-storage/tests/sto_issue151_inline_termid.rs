//! Issue #151 存储层整合回归测试（V7-F01..F05, V6-B02..B09, Major-1, T-14/T-15, v6 集群迁移）

use rena_rdf::dict::{is_dict_term_id, term_id_top_nibble};
use rena_rdf::inline_term::encode_inline_term_id;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_storage::page::PAGE_SIZE;
use rena_storage::wal::{Wal, WalOp};
use rena_storage::{Dataset, DiskDataset, Graph, GraphTarget, StorageError, WriteTx};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Barrier};

const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_DATE_TIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

fn simple_lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn typed_lit(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn spo_quad(g: Option<&str>, s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: g.map(nn),
        s: Term::NamedNode(nn(s)),
        p: nn(p),
        o,
    }
}

fn directory_bytes(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let meta = entry.metadata().unwrap();
        if meta.is_file() {
            out.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).unwrap(),
            );
        }
    }
    out
}

#[test]
fn v7_f01_authoritative_page_loss_and_ghost_ifa_rejected() {
    // 1. 真实 legacy v7 目录缺页缩页与非整页破坏在 open_readonly 下必须 fail-closed 拒开
    let dir_v7 = tempfile::tempdir().unwrap();
    let mut base_quads = Vec::new();
    for i in 0..300u64 {
        base_quads.push(spo_quad(
            None,
            &format!("urn:f01:s{i}"),
            "urn:f01:p",
            Term::NamedNode(nn(&format!("urn:f01:o{i}"))),
        ));
    }
    rena_storage::write_legacy_dir_for_tests(dir_v7.path(), 151, 7, 1, 1, &base_quads, &[], true)
        .unwrap();
    let orig_spo = std::fs::read(dir_v7.path().join("spo.dat")).unwrap();
    assert!(
        orig_spo.len() >= 2 * PAGE_SIZE,
        "spo.dat 须至少 2 页以测缩页防御，实长 {}",
        orig_spo.len()
    );
    std::fs::write(
        dir_v7.path().join("spo.dat"),
        &orig_spo[..orig_spo.len() - PAGE_SIZE],
    )
    .unwrap();
    assert!(matches!(
        DiskDataset::open_readonly(dir_v7.path(), 151),
        Err(StorageError::Corruption(_))
    ));
    let mut bad_tail = orig_spo.clone();
    bad_tail.push(0xAA);
    std::fs::write(dir_v7.path().join("spo.dat"), &bad_tail).unwrap();
    assert!(matches!(
        DiskDataset::open_readonly(dir_v7.path(), 151),
        Err(StorageError::Corruption(_))
    ));

    // 2. v8 权威目录：WAL 仅含无关/增量写入时，权威 .rci 段截断或超级块清单篡改必须 fail-closed 拒开
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for q in &base_quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let rci_path = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("rci"))
        .unwrap();
    let orig_rci = std::fs::read(&rci_path).unwrap();
    std::fs::write(&rci_path, &orig_rci[..orig_rci.len() - 64]).unwrap();
    {
        let (wal, _, _) = Wal::open(&dir.path().join("wal.log")).unwrap();
        wal.append(
            2,
            &WalOp::GraphState {
                graph: 9999,
                exists: true,
            },
        )
        .unwrap();
        wal.append(2, &WalOp::Commit).unwrap();
        wal.sync().unwrap();
    }
    assert!(matches!(
        DiskDataset::open(dir.path(), 151),
        Err(StorageError::Corruption(_))
    ));
    std::fs::write(&rci_path, &orig_rci).unwrap();
    {
        let (wal, _, _) = Wal::open(&dir.path().join("wal.log")).unwrap();
        wal.truncate().unwrap();
    }
    assert!(DiskDataset::open(dir.path(), 151).is_ok());
}

#[test]
fn v7_f03_named_graph_registry_ge_6_and_v6_readonly_zero_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let empty_g = nn("urn:f03:empty");
    let missing_g = nn("urn:f03:missing");
    {
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        let g = ds.default_graph().unwrap();
        assert!(
            g.has_named_graph_registry(),
            "v7 须返回 has_named_graph_registry() == true"
        );
        let mut tx = ds.begin_write().unwrap();
        tx.create_graph(&empty_g).unwrap();
        tx.insert(&spo_quad(
            Some("urn:f03:data"),
            "urn:f03:s",
            "urn:f03:p",
            Term::NamedNode(nn("urn:f03:o")),
        ))
        .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();

        assert_eq!(
            ds.default_graph().unwrap().named_graph_exists(&empty_g),
            Some(true)
        );
        assert_eq!(
            ds.default_graph().unwrap().named_graph_exists(&missing_g),
            Some(false)
        );
    }

    // 只读打开 v7
    {
        let ro = DiskDataset::open_readonly(dir.path(), 151).unwrap();
        let g = ro.default_graph().unwrap();
        assert!(g.has_named_graph_registry());
        let complete = g.complete_named_graphs(10).unwrap();
        assert!(complete.contains(&empty_g));
        assert!(complete.contains(&nn("urn:f03:data")));
    }

    // 构造真实 v6 目录并保留完整字节快照：v6 只读与 legacy_v6 打开零修改任何文件且 has_named_graph_registry == true
    let dir_v6 = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(
        dir_v6.path(),
        151,
        6,
        1,
        0,
        &[spo_quad(
            Some("urn:f03:data"),
            "urn:f03:s",
            "urn:f03:p",
            Term::NamedNode(nn("urn:f03:o")),
        )],
        std::slice::from_ref(&empty_g),
        true,
    )
    .unwrap();
    assert_eq!(
        DiskDataset::probe_storage_format_readonly(dir_v6.path(), 151).unwrap(),
        Some(6)
    );
    let before = directory_bytes(dir_v6.path());
    {
        let ro_v6 = DiskDataset::open_readonly(dir_v6.path(), 151).unwrap();
        let g = ro_v6.default_graph().unwrap();
        assert!(g.has_named_graph_registry(), "v6 能力开关须为 >= 6");
        assert_eq!(g.named_graph_exists(&empty_g), Some(true));
        assert_eq!(
            g.quads_in_graph(&nn("urn:f03:data"), None, None, None)
                .count(),
            1
        );
    }
    assert_eq!(
        directory_bytes(dir_v6.path()),
        before,
        "v6 open_readonly 不得改写任何磁盘字节"
    );
    {
        let leg_v6 = DiskDataset::open_legacy_v6_readonly(dir_v6.path(), 151).unwrap();
        assert!(leg_v6.default_graph().unwrap().has_named_graph_registry());
    }
    assert_eq!(
        directory_bytes(dir_v6.path()),
        before,
        "v6 open_legacy_v6_readonly 不得改写任何磁盘字节"
    );
}

#[test]
fn v7_f05_graph_target_nonempty_trig_nul_inline_scalar_and_cross_instance() {
    let dir_a = tempfile::tempdir().unwrap();
    let ds_a = Arc::new(DiskDataset::open(dir_a.path(), 151).unwrap());
    let g1 = nn("urn:G1");
    let g2 = nn("urn:G2");

    // 1. 忙/闲写门与 1/256/257 批次下使用 GraphTarget::Fixed(None) + 非空 TriG 载荷 <urn:G1> { ... }
    for (idx, count) in [1usize, 256, 257].into_iter().enumerate() {
        let mut quads = Vec::with_capacity(count);
        for i in 0..count {
            quads.push(spo_quad(
                Some("urn:G1"),
                &format!("urn:trig:s_{idx}_{i}"),
                "urn:trig:p",
                Term::Literal(Literal {
                    lexical: i.to_string(),
                    datatype: Some(nn(XSD_INTEGER)),
                    lang: None,
                    dir: None,
                }),
            ));
        }
        let prep = ds_a
            .prepare_write_batch(GraphTarget::Fixed(None), &[], &quads)
            .unwrap();
        let mut tx = ds_a.begin_write().unwrap();
        assert!(tx.apply_prepared_batch(&prep).unwrap());
        tx.commit().unwrap();
    }
    let total_default: usize = 1 + 256 + 257;
    {
        let g = ds_a.default_graph().unwrap();
        assert_eq!(g.quads(None, None, None).count(), total_default);
        assert_eq!(g.quads_in_graph(&g1, None, None, None).count(), 0);
        assert_eq!(g.named_graph_exists(&g1), Some(false));
    }

    // 验证全部规范 xsd:integer 标量未占用任何 str_store.dat 字节（仅 IRI 在 str_store/nodes）
    ds_a.checkpoint().unwrap();
    let str_len_before_scalars = std::fs::metadata(dir_a.path().join("str_store.dat"))
        .unwrap()
        .len();
    let nodes_len_before_scalars = std::fs::metadata(dir_a.path().join("nodes.dat"))
        .unwrap()
        .len();
    {
        let g = ds_a.default_graph().unwrap();
        assert_eq!(g.quads(None, None, None).count(), total_default);
    }
    // 使用已有主体、谓词插入各类规范标量（boolean/integer/decimal/double/dateTime）：零 str_store 增量
    {
        let existing_s = "urn:trig:s_0_0";
        let existing_p = "urn:trig:p";
        let scalars = [
            typed_lit("true", XSD_BOOLEAN),
            typed_lit("-987654321", XSD_INTEGER),
            typed_lit("12.345", XSD_DECIMAL),
            typed_lit("2.5E1", XSD_DOUBLE),
            typed_lit("2026-12-13T10:20:30Z", XSD_DATE_TIME),
        ];
        let mut tx = ds_a.begin_write().unwrap();
        for lit in &scalars {
            let inline_id = encode_inline_term_id(lit).expect("must be inline scalar");
            assert!(
                !is_dict_term_id(inline_id) && (0xA..=0xE).contains(&term_id_top_nibble(inline_id))
            );
            tx.insert(&spo_quad(None, existing_s, existing_p, lit.clone()))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    ds_a.checkpoint().unwrap();
    assert_eq!(
        std::fs::metadata(dir_a.path().join("str_store.dat"))
            .unwrap()
            .len(),
        str_len_before_scalars,
        "规范内联标量不得写入 str_store.dat"
    );
    assert_eq!(
        std::fs::metadata(dir_a.path().join("nodes.dat"))
            .unwrap()
            .len(),
        nodes_len_before_scalars,
        "规范内联标量不得扩页写入 nodes.dat"
    );

    // 2. GraphTarget::Fixed(Some(G2)) 与 PreserveQuadGraph
    let q_g1 = spo_quad(
        Some("urn:G1"),
        "urn:gt:s",
        "urn:gt:p",
        simple_lit("v_in_g2"),
    );
    let prep_g2 = ds_a
        .prepare_write_batch(
            GraphTarget::Fixed(Some(g2.clone())),
            &[],
            std::slice::from_ref(&q_g1),
        )
        .unwrap();
    {
        let mut tx = ds_a.begin_write().unwrap();
        assert!(tx.apply_prepared_batch(&prep_g2).unwrap());
        tx.commit().unwrap();
    }
    assert_eq!(
        ds_a.default_graph()
            .unwrap()
            .quads_in_graph(&g2, None, None, None)
            .count(),
        1
    );
    assert_eq!(
        ds_a.default_graph()
            .unwrap()
            .quads_in_graph(&g1, None, None, None)
            .count(),
        0
    );
    assert_eq!(
        ds_a.default_graph().unwrap().named_graph_exists(&g1),
        Some(false)
    );

    let prep_pres = ds_a
        .prepare_write_batch(
            GraphTarget::PreserveQuadGraph,
            &[],
            std::slice::from_ref(&q_g1),
        )
        .unwrap();
    {
        let mut tx = ds_a.begin_write().unwrap();
        assert!(tx.apply_prepared_batch(&prep_pres).unwrap());
        tx.commit().unwrap();
    }
    assert_eq!(
        ds_a.default_graph()
            .unwrap()
            .quads_in_graph(&g1, None, None, None)
            .count(),
        1
    );

    // 3. 含 \u0000 简单字面量无损往返不冲突 ("a", "a\u0000", "a\u0000b")
    {
        let mut tx = ds_a.begin_write().unwrap();
        for lex in ["a", "a\u{0000}", "a\u{0000}b"] {
            tx.insert(&spo_quad(None, "urn:nul:s", "urn:nul:p", simple_lit(lex)))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    ds_a.checkpoint().unwrap();

    // 4. 并发忙写门下的 Fixed(None) + 跨实例 PreparedWriteBatch 拒绝
    let barrier = Arc::new(Barrier::new(4));
    std::thread::scope(|scope| {
        for t in 0..4usize {
            let ds = Arc::clone(&ds_a);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                let batch: Vec<Quad> = (0..10usize)
                    .map(|i| {
                        spo_quad(
                            Some("urn:G1"),
                            &format!("urn:conc:s_{t}_{i}"),
                            "urn:conc:p",
                            typed_lit(&i.to_string(), XSD_INTEGER),
                        )
                    })
                    .collect();
                let prep = ds
                    .prepare_write_batch(GraphTarget::Fixed(None), &[], &batch)
                    .unwrap();
                let mut tx = ds
                    .begin_write_wait(std::time::Duration::from_secs(10))
                    .unwrap();
                assert!(tx.apply_prepared_batch(&prep).unwrap());
                tx.commit().unwrap();
            });
        }
    });
    assert_eq!(
        ds_a.default_graph()
            .unwrap()
            .quads_in_graph(&g1, None, None, None)
            .count(),
        1
    );

    let dir_b = tempfile::tempdir().unwrap();
    let ds_b = DiskDataset::open(dir_b.path(), 151).unwrap();
    let prep_on_a = ds_a
        .prepare_write_batch(GraphTarget::Fixed(None), &[], &[q_g1])
        .unwrap();
    let mut tx_b = ds_b.begin_write().unwrap();
    assert!(matches!(
        tx_b.apply_prepared_batch(&prep_on_a),
        Err(StorageError::Corruption(_))
    ));
    drop(tx_b);
    drop(ds_a);

    // 冷重开核验 NUL 三兄弟全保留
    let ds_re = DiskDataset::open(dir_a.path(), 151).unwrap();
    let nuls: Vec<String> = ds_re
        .default_graph()
        .unwrap()
        .quads(
            Some(&Term::NamedNode(nn("urn:nul:s"))),
            Some(&nn("urn:nul:p")),
            None,
        )
        .filter_map(|q| match q.o {
            Term::Literal(l) => Some(l.lexical),
            _ => None,
        })
        .collect();
    assert_eq!(nuls.len(), 3);
    assert!(nuls.contains(&"a".to_string()));
    assert!(nuls.contains(&"a\u{0000}".to_string()));
    assert!(nuls.contains(&"a\u{0000}b".to_string()));
}

#[test]
fn t14_t15_cross_graph_rix_drop_graph_and_non_destructive_tt() {
    let dir = tempfile::tempdir().unwrap();
    let reifies = nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let reifier = Term::NamedNode(nn("urn:rix:r1"));
    let tt = Term::Triple(Arc::new(TripleTerm {
        s: Box::new(Term::NamedNode(nn("urn:rix:s"))),
        p: nn("urn:rix:p"),
        o: Box::new(typed_lit("99", XSD_INTEGER)),
    }));
    let q1 = Quad {
        g: Some(nn("urn:rix:G1")),
        s: reifier.clone(),
        p: reifies.clone(),
        o: tt.clone(),
    };
    let q2 = Quad {
        g: Some(nn("urn:rix:G2")),
        s: reifier.clone(),
        p: reifies.clone(),
        o: tt.clone(),
    };
    {
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        {
            let mut tx = ds.begin_write().unwrap();
            tx.insert(&q1).unwrap();
            tx.insert(&q2).unwrap();
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap();
    }
    // 冷重开后从 G1 删除，断言 G2 跨图 rix 依然存活（跨越 WAL / checkpoint / 冷开）
    {
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        assert_eq!(
            ds.try_reifiers_of(&tt).unwrap(),
            Some(vec![reifier.clone()])
        );
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.remove(&q1).unwrap());
        tx.commit().unwrap();
        assert_eq!(
            ds.try_reifiers_of(&tt).unwrap(),
            Some(vec![reifier.clone()])
        );
        ds.checkpoint().unwrap();
    }
    {
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        assert_eq!(
            ds.try_reifiers_of(&tt).unwrap(),
            Some(vec![reifier.clone()])
        );
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.drop_graph(&nn("urn:rix:G2")).unwrap());
        tx.commit().unwrap();
        assert_eq!(ds.try_reifiers_of(&tt).unwrap(), Some(vec![]));
        ds.checkpoint().unwrap();
    }
    let ds_final = DiskDataset::open(dir.path(), 151).unwrap();
    assert_eq!(ds_final.try_reifiers_of(&tt).unwrap(), Some(vec![]));
    drop(ds_final);

    // 非破坏 tt.dat：写入 TT1/TT2/TT3 后篡改中段 TT2 字节，重开必拒 Corruption 且保留完整文件长（不截毁 TT3）
    let dir_tt = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir_tt.path(), 151).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 1..=3u64 {
            let tt_i = Term::Triple(Arc::new(TripleTerm {
                s: Box::new(Term::NamedNode(nn(&format!("urn:tt:s{i}")))),
                p: nn("urn:tt:p"),
                o: Box::new(typed_lit(&i.to_string(), XSD_INTEGER)),
            }));
            tx.insert(&Quad {
                g: None,
                s: Term::NamedNode(nn(&format!("urn:tt:holder{i}"))),
                p: reifies.clone(),
                o: tt_i,
            })
            .unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let tt_path = dir_tt.path().join("tt.dat");
    let mut tt_bytes = std::fs::read(&tt_path).unwrap();
    let orig_len = tt_bytes.len();
    assert!(
        orig_len >= 76 * 3,
        "tt.dat 3 条记录应 >= 228B，实得 {orig_len}"
    );
    // 篡改第 2 条记录（76..152）的中段载荷/CRC，第 3 条保持完好
    tt_bytes[76 + 10] ^= 0xff;
    std::fs::write(&tt_path, &tt_bytes).unwrap();
    assert!(matches!(
        DiskDataset::open(dir_tt.path(), 151),
        Err(StorageError::Corruption(_))
    ));
    assert_eq!(
        std::fs::read(&tt_path).unwrap().len(),
        orig_len,
        "中段损坏后仍有 TT3 合法帧，严禁 set_len 销毁现场"
    );
}

#[cfg(feature = "raft")]
#[test]
fn cluster_copy_legacy_raft_rejected_and_quiesced_v6_migration() {
    use rena_storage::backup::backup_to_file;
    use rena_storage::disk::migrate_quiesced_v6_cluster_dir;
    use rena_storage::raft::codec::{encode_txn_entry, TxnEntryDecoder};
    use rena_storage::raft::{RaftLogStore, RAFT_DIR};
    use rena_storage::restore_from_file;

    // 1. copy_legacy_to 拒绝含 raft/ 的目录
    let dir_guard = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(dir_guard.path(), 1, 6, 1, 0, &[], &[], false)
        .unwrap();
    let _log_guard = RaftLogStore::open(&dir_guard.path().join(RAFT_DIR), &[1]).unwrap();
    let ro_guard = DiskDataset::open_readonly(dir_guard.path(), 1).unwrap();
    let dst_unused = tempfile::tempdir().unwrap().path().join("nope");
    assert!(matches!(
        ro_guard.copy_legacy_to(&dst_unused),
        Err(StorageError::Corruption(_))
    ));
    drop(ro_guard);
    drop(_log_guard);

    // 2. 停写 v6 集群目录 -> 只读无损迁移到 v7（含 sb_last_ckpt=100、已提交 [99,101,102]、未提交 103）
    let src = tempfile::tempdir().unwrap();
    let base_q = spo_quad(
        None,
        "urn:v6:base_s",
        "urn:v6:p",
        Term::NamedNode(nn("urn:v6:base_o")),
    );
    let empty_g = nn("urn:v6:empty_g");
    let q_99 = spo_quad(
        None,
        "urn:v6:s99",
        "urn:v6:p",
        Term::NamedNode(nn("urn:v6:o99")),
    );
    let q_101 = spo_quad(
        None,
        "urn:v6:s101",
        "urn:v6:p",
        Term::NamedNode(nn("urn:v6:o101")),
    );
    let q_102 = spo_quad(
        Some("urn:v6:g_inc"),
        "urn:v6:s102",
        "urn:v6:p",
        Term::NamedNode(nn("urn:v6:o102")),
    );
    let q_103 = spo_quad(
        None,
        "urn:v6:s103",
        "urn:v6:p",
        Term::NamedNode(nn("urn:v6:o103")),
    );

    rena_storage::write_legacy_dir_for_tests(
        src.path(),
        1,
        6,
        100,
        0,
        std::slice::from_ref(&base_q),
        std::slice::from_ref(&empty_g),
        true,
    )
    .unwrap();
    let exp_stage = tempfile::tempdir().unwrap();
    let b1 = [q_99.clone()];
    let b2 = [q_101.clone()];
    let b3 = [q_102.clone()];
    let b4 = [q_103.clone()];
    let ops_list = rena_storage::export_legacy_raft_ops_for_tests(
        src.path(),
        exp_stage.path(),
        1,
        6,
        &[&b1, &b2, &b3, &b4],
    )
    .unwrap();
    {
        let store = RaftLogStore::open(&src.path().join(RAFT_DIR), &[1]).unwrap();
        let make_raft_e = |idx: u64, txid: u64, ops: &[WalOp]| {
            let mut e = raft::prelude::Entry::default();
            e.set_term(1);
            e.set_index(idx);
            e.set_data(encode_txn_entry(txid, ops).unwrap().into());
            e
        };
        store
            .append_entries(&[
                make_raft_e(1, 99, &ops_list[0]),
                make_raft_e(2, 101, &ops_list[1]),
                make_raft_e(3, 102, &ops_list[2]),
                make_raft_e(4, 103, &ops_list[3]),
            ])
            .unwrap();
        let _ = TxnEntryDecoder::header(&encode_txn_entry(99, &ops_list[0]).unwrap()).unwrap();
        let mut hs = raft::eraftpb::HardState::default();
        hs.set_term(1);
        hs.set_vote(1);
        hs.set_commit(3); // commit index=3 (txid=102); index=4 (txid=103) uncommitted!
        store.save_hard_state(hs).unwrap();
    }

    let src_root_before = directory_bytes(src.path());
    let src_raft_before = directory_bytes(&src.path().join(RAFT_DIR));
    let target_parent = tempfile::tempdir().unwrap();
    let target = target_parent.path().join("migrated_v7");
    let final_txid = migrate_quiesced_v6_cluster_dir(src.path(), &target, 1).unwrap();
    assert_eq!(final_txid, 102);
    assert_eq!(
        directory_bytes(src.path()),
        src_root_before,
        "v6 源目录根不得改动"
    );
    assert_eq!(
        directory_bytes(&src.path().join(RAFT_DIR)),
        src_raft_before,
        "v6 源目录 raft/ 不得改动"
    );
    assert_eq!(
        DiskDataset::probe_storage_format_readonly(&target, 1).unwrap(),
        Some(8)
    );

    // 验证全量迁移状态、空图、排除 txid=99/103 及 backup -> restore -> 冷重开一致
    {
        let mig = DiskDataset::open(&target, 1).unwrap();
        assert_eq!(mig.committed_txid(), 102);
        assert_eq!(mig.alloc_floor(), 102);
        let g = mig.default_graph().unwrap();
        assert_eq!(g.named_graph_exists(&empty_g), Some(true));
        let quads: Vec<Quad> = g.quads(None, None, None).collect();
        let named_inc: Vec<Quad> = g
            .quads_in_graph(&nn("urn:v6:g_inc"), None, None, None)
            .collect();
        assert!(quads.contains(&base_q));
        assert!(quads.contains(&q_101));
        assert!(named_inc.contains(&q_102));
        assert!(
            !quads.contains(&q_99),
            "txid=99 <= sb_last_ckpt(100) 不得重放"
        );
        assert!(!quads.contains(&q_103), "未提交 txid=103 不得重放");
    }
    let bak = target_parent.path().join("migrated.rnbk");
    backup_to_file(&target, &bak, false, 102).unwrap();
    let restored_dir = target_parent.path().join("restored_v7");
    let info = restore_from_file(&bak, &restored_dir, None).unwrap();
    assert_eq!(info.max_txid, 102);
    let reopened = DiskDataset::open(&restored_dir, 1).unwrap();
    assert_eq!(reopened.committed_txid(), 102);
    let rg = reopened.default_graph().unwrap();
    assert_eq!(rg.quads(None, None, None).count(), 2);
    assert_eq!(
        rg.quads_in_graph(&nn("urn:v6:g_inc"), None, None, None)
            .count(),
        1
    );

    // 3. 零业务写入停写集群边界：snap_base == backup.max_txid == 100 -> backup -> restore -> 冷开
    let src_noop = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(
        src_noop.path(),
        1,
        6,
        100,
        0,
        std::slice::from_ref(&base_q),
        &[],
        true,
    )
    .unwrap();
    let _noop_raft = RaftLogStore::open(&src_noop.path().join(RAFT_DIR), &[1]).unwrap();
    let target_noop = target_parent.path().join("migrated_noop_v7");
    let final_noop = migrate_quiesced_v6_cluster_dir(src_noop.path(), &target_noop, 1).unwrap();
    assert_eq!(final_noop, 100);
    let bak_noop = target_parent.path().join("noop.rnbk");
    let binfo = backup_to_file(&target_noop, &bak_noop, false, 100).unwrap();
    assert_eq!(binfo.max_txid, 100);
    let restored_noop = target_parent.path().join("restored_noop");
    let rinfo = restore_from_file(&bak_noop, &restored_noop, None).unwrap();
    assert_eq!(rinfo.max_txid, 100);
    assert_eq!(
        DiskDataset::open(&restored_noop, 1)
            .unwrap()
            .committed_txid(),
        100
    );
}
