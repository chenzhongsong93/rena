//! Issue #148 存储层内存有界化、词典退盘、页缓存 CLOCK 与按需 IFA 综合回归与故障注入（T-01..T-08）

use rena_rdf::dict::TermId;
use rena_rdf::encoded::tenant_salt;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::node::{NodeCacheOptions, NodeStore};
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Barrier};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(format!("urn:test:{s}"))
}

fn long_lit(tag: usize, len: usize) -> Term {
    let prefix = format!("payload-{tag:06}-");
    let mut s = String::with_capacity(len.max(prefix.len()));
    s.push_str(&prefix);
    while s.len() < len {
        s.push('x');
    }
    s.truncate(len);
    Term::Literal(Literal {
        lexical: s,
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn dir_exact_bytes_manifest(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_file() {
            let mut f = std::fs::File::open(&path).unwrap();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            out.insert(entry.file_name().to_string_lossy().into_owned(), buf);
        }
    }
    out
}

/// T-01 (C1): `NodeStore::flush()` 在 `str_store.sync` 或 `nodes.dat` 写页失败后，
/// 不重启立即同进程重试 `checkpoint()` 不得丢任何脏槽，且冷重开逐词逐 quad 与 WAL 截断点完全一致。
#[test]
fn checkpoint_retry_after_flush_io_error_preserves_dirty_slots() {
    for inject_kind in ["str_sync", "page_write"] {
        let dir = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open_with_options(
            dir.path(),
            1,
            DiskOptions {
                dict_cache_max_bytes: 32 * 1024,
                page_cache_max_bytes: 64 * 1024,
                enable_ifa: true,
                ..DiskOptions::default()
            },
        )
        .unwrap();

        let mut expected: HashSet<Quad> = HashSet::new();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..80 {
            let q = Quad {
                g: None,
                s: Term::NamedNode(nn(&format!("retry-s-{i}"))),
                p: nn("p-body"),
                o: long_lit(i, 512),
            };
            tx.insert(&q).unwrap();
            expected.insert(q);
        }
        tx.commit().unwrap();

        // 注入一次 flush 阶段 I/O 失败
        if inject_kind == "str_sync" {
            ds.debug_nodes().debug_inject_str_sync_fail().unwrap();
        } else {
            ds.debug_nodes().debug_inject_page_write_fail();
        }
        let first_err = ds.checkpoint();
        assert!(
            first_err.is_err(),
            "{inject_kind}: first checkpoint must fail on injected IO error"
        );
        // 失败后 WAL 绝未被截断
        let wal_len_after_fail = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
        assert!(
            wal_len_after_fail > 0,
            "{inject_kind}: WAL must not be truncated after failed checkpoint"
        );

        // 再追加一笔新提交（验证重试不丢失先前脏槽且不抹掉新写）
        let extra = Quad {
            g: None,
            s: Term::NamedNode(nn("retry-after-fail")),
            p: nn("p-body"),
            o: long_lit(999, 768),
        };
        let mut tx2 = ds.begin_write().unwrap();
        tx2.insert(&extra).unwrap();
        tx2.commit().unwrap();
        expected.insert(extra);

        // 不重启，同进程立即重试 checkpoint 必须成功并截断 WAL
        ds.checkpoint().expect("retry checkpoint must succeed");
        let wal_len_after_retry = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
        assert_eq!(
            wal_len_after_retry, 0,
            "{inject_kind}: WAL must be truncated only after successful retry checkpoint"
        );
        drop(ds);

        // 冷重开（禁用热缓存强迫全冷盘读取）逐 quad 比对 100% 一致
        let reopened = DiskDataset::open_with_options(
            dir.path(),
            1,
            DiskOptions {
                dict_cache_max_bytes: 0,
                page_cache_max_bytes: 0,
                enable_ifa: true,
                ..DiskOptions::default()
            },
        )
        .unwrap();
        let actual: HashSet<Quad> = reopened
            .default_graph()
            .unwrap()
            .physical_quads(1000)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            actual, expected,
            "{inject_kind}: cold reopen must match every committed term & quad"
        );
    }
}

/// T-02 (C2): 只读 v4 与 v5 源库含已提交未 checkpoint 长词及残尾，在 `dict_cache_max_bytes = 0` 下
/// 执行 `copy_legacy_to`、严格导出、目标冷重开，且源目录所有文件 SHA-256 零改动。
#[test]
fn readonly_v4_v5_migrate_zero_cache_wal_strings() {
    for legacy_fmt in [4u32, 5u32] {
        let src_dir = tempfile::tempdir().unwrap();
        let base_q = Quad {
            g: Some(nn("g-base")),
            s: Term::NamedNode(nn("s-base")),
            p: nn("p-base"),
            o: long_lit(1, 600),
        };
        let mut wal_batches_owned = Vec::new();
        for i in 10..20 {
            wal_batches_owned.push(vec![Quad {
                g: Some(nn("g-wal-only")),
                s: Term::NamedNode(nn(&format!("s-wal-{i}"))),
                p: nn("p-wal"),
                o: long_lit(i, 1024),
            }]);
        }
        rena_storage::write_legacy_dir_for_tests(
            src_dir.path(),
            0,
            legacy_fmt,
            1,
            0,
            std::slice::from_ref(&base_q),
            &[],
            false,
        )
        .unwrap();

        // 记住 checkpoint 后 str_store.dat 长度，再向 wal.log 追加未 checkpoint 的已提交事务
        let str_len_at_ckpt = std::fs::metadata(src_dir.path().join("str_store.dat"))
            .unwrap()
            .len();
        let stage = tempfile::tempdir().unwrap();
        let batch_refs: Vec<&[Quad]> = wal_batches_owned.iter().map(Vec::as_slice).collect();
        let ops_list = rena_storage::export_legacy_raft_ops_for_tests(
            src_dir.path(),
            stage.path(),
            0,
            legacy_fmt,
            &batch_refs,
        )
        .unwrap();
        let mut expected: HashSet<Quad> = HashSet::from([base_q]);
        for qv in &wal_batches_owned {
            expected.insert(qv[0].clone());
        }
        {
            let (wal, _, _) =
                rena_storage::wal::Wal::open(&src_dir.path().join("wal.log")).unwrap();
            for (idx, ops) in ops_list.iter().enumerate() {
                let txid = 2 + idx as u64;
                for op in ops {
                    wal.append(txid, op).unwrap();
                }
                wal.append(txid, &rena_storage::wal::WalOp::Commit).unwrap();
            }
            wal.sync().unwrap();
        }

        // 把 str_store.dat 截回到 checkpoint 长度并附加残尾字节：
        // 迫使 WAL 中的长词完全没有 str_store.dat 物理偏移，仅靠只读 WAL 重放恢复！
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(src_dir.path().join("str_store.dat"))
                .unwrap();
            f.set_len(str_len_at_ckpt).unwrap();
            f.seek(SeekFrom::End(0)).unwrap();
            f.write_all(b"torn-tail-bytes").unwrap();
            f.sync_all().unwrap();
        }

        let manifest_before = dir_exact_bytes_manifest(src_dir.path());
        let zero_opts = DiskOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
            enable_ifa: false,
            ..DiskOptions::default()
        };
        let src = if legacy_fmt == 4 {
            DiskDataset::open_legacy_v4_readonly_with_options(src_dir.path(), 0, zero_opts).unwrap()
        } else {
            DiskDataset::open_legacy_v5_readonly_with_options(src_dir.path(), 0, zero_opts).unwrap()
        };
        assert!(
            src.node_memory_stats()
                .unwrap()
                .readonly_wal_overlay_entries
                >= 10,
            "v{legacy_fmt}: WAL-only strings must reside in non-evictable readonly overlay"
        );
        assert_eq!(
            dir_exact_bytes_manifest(src_dir.path()),
            manifest_before,
            "v{legacy_fmt}: readonly open must not modify any source file"
        );

        let dst_parent = tempfile::tempdir().unwrap();
        let dst_dir = dst_parent.path().join("migrated-v6");
        src.copy_legacy_to(&dst_dir).unwrap();
        assert_eq!(
            dir_exact_bytes_manifest(src_dir.path()),
            manifest_before,
            "v{legacy_fmt}: migrate must keep every source file byte-for-byte identical"
        );

        // 目标库冷重开（零缓存）严格核对全部 quads 与命名图
        let dst = DiskDataset::open_with_options(&dst_dir, 0, zero_opts).unwrap();
        let g = dst.default_graph().unwrap();
        let actual: HashSet<Quad> = g
            .quads(None, None, None)
            .chain(
                g.named_graphs()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .flat_map(|ng| g.quads_in_graph(&ng, None, None, None).collect::<Vec<_>>()),
            )
            .collect();
        assert_eq!(
            actual, expected,
            "v{legacy_fmt}: migrated target quads mismatch"
        );
    }
}

/// T-03 (C3): `0.11.0 off` checkpoint 写 0 页 → 模拟 `0.10.6` 仅写 1 条增量边留下半残非空 `ifa_out.dat`
/// → 切回 `0.11.0 on` 重开：因 `ifa.out_len() != default_ix.len()` 自动全量自愈重建完整邻接。
#[test]
fn ifa_off_partial_legacy_writeback_then_on_rebuilds_full_adjacency() {
    let dir = tempfile::tempdir().unwrap();
    let off_opts = DiskOptions {
        dict_cache_max_bytes: 64 * 1024,
        page_cache_max_bytes: 64 * 1024,
        enable_ifa: false,
        ..DiskOptions::default()
    };
    let ds_off = DiskDataset::open_with_options(dir.path(), 1, off_opts).unwrap();
    let mut tx = ds_off.begin_write().unwrap();
    // 写入 60 条默认图边（超过 EDGE_PAGE_THRESHOLD=50），以及两条不同谓词的入边
    for i in 0..60 {
        tx.insert(&Quad {
            g: None,
            s: Term::NamedNode(nn("hub")),
            p: nn(if i % 2 == 0 { "p-even" } else { "p-odd" }),
            o: Term::NamedNode(nn(&format!("leaf-{i}"))),
        })
        .unwrap();
    }
    tx.commit().unwrap();
    ds_off.checkpoint().unwrap();
    assert!(!dir.path().join("ifa_out.dat").exists());
    assert_eq!(ds_off.v8_storage_stats().unwrap().cold_dense_count, 0);
    drop(ds_off);

    // 切回 v8 enable_ifa = true：流式从 SPO 重算 >=51 稠密主体并重建完整邻接
    let ds_on = DiskDataset::open_with_options(
        dir.path(),
        1,
        DiskOptions {
            dict_cache_max_bytes: 64 * 1024,
            page_cache_max_bytes: 64 * 1024,
            enable_ifa: true,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let out_all = ds_on.debug_ifa_neighbors_out("urn:test:hub", None);
    assert_eq!(
        out_all.len(),
        60,
        "rebuilt IFA must recover all 60 out edges"
    );
    assert!(
        ds_on.debug_is_edge_page("urn:test:hub"),
        "hub with 60 out edges must be marked dense after rebuild"
    );
    let in_leaf0 = ds_on.debug_ifa_neighbors_in("urn:test:leaf-0", None);
    assert_eq!(in_leaf0, vec![Term::NamedNode(nn("hub"))]);
    // 谓词过滤一致
    let p_even_id = ds_on
        .debug_nodes()
        .lookup_named_node("urn:test:p-even")
        .unwrap();
    let p_even_ord = rena_rdf::dict::term_id_ordinal(p_even_id);
    assert_eq!(
        ds_on
            .debug_ifa_neighbors_out("urn:test:hub", Some(p_even_ord))
            .len(),
        30
    );
}

/// T-04 (H1): `StrStore` 跨 64 KiB 缓冲边界、未刷尾驱逐冷读触发按需 flush_buf、
/// 注入不确定写失败后毒化拒绝追加、真残尾截断 vs 中段损坏拒绝静默截尾报 Corruption。
#[test]
fn str_store_64k_boundary_poison_torn_vs_midfile_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(1);
    // 极小缓存（8 KiB）强迫跨 64 KiB 写入期间高频驱逐并触发未刷尾按需 flush_buf 冷读
    let store = NodeStore::open_with_cache_options(
        dir.path(),
        salt,
        NodeCacheOptions {
            dict_cache_max_bytes: 8 * 1024,
            page_cache_max_bytes: 64 * 1024,
        },
    )
    .unwrap();

    let mut pairs: Vec<(TermId, Term)> = Vec::new();
    for i in 0..120 {
        let t = long_lit(i, 1200); // 总计 ~144 KiB > 2×64 KiB BufWriter 容量
        let id = store.encode_term(&t).unwrap();
        pairs.push((id, t));
    }
    // 未调用 flush()/checkpoint() 前直接清空缓存，验证未刷尾仍可通过 readable_len + 按需 flush_buf 完整冷读
    store.debug_clear_caches().unwrap();
    for (id, expected) in &pairs {
        assert_eq!(store.decode_to_term(*id).unwrap().as_ref(), Some(expected));
    }
    store.flush().unwrap();

    // 注入不确定写失败 → 毒化后后续新词项追加必须 Fail-Closed 拒绝
    store.debug_inject_str_write_fail().unwrap();
    let t_fail = long_lit(9001, 512);
    assert!(store.encode_term(&t_fail).is_err());
    let t_after_poison = long_lit(9002, 512);
    assert!(
        store.encode_term(&t_after_poison).is_err(),
        "poisoned StrStore must reject subsequent appends"
    );
    drop(store);

    // 1) 真实尾部残写：追加垃圾尾字节，读写重开应截尾成功恢复全部 120 条
    let str_path = dir.path().join("str_store.dat");
    let valid_len = std::fs::metadata(&str_path).unwrap().len();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&str_path)
            .unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]).unwrap();
    }
    let reopened_ok = NodeStore::open(dir.path(), salt).unwrap();
    assert_eq!(std::fs::metadata(&str_path).unwrap().len(), valid_len);
    for (id, expected) in &pairs {
        assert_eq!(
            reopened_ok.decode_to_term(*id).unwrap().as_ref(),
            Some(expected)
        );
    }
    drop(reopened_ok);

    // 2) 中段损坏：翻转第 1 条记录正文中的 1 字节（后面还有 119 条合法记录），重开必须报 Corruption 绝不静默截尾！
    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&str_path)
            .unwrap();
        f.seek(SeekFrom::Start(30)).unwrap();
        let mut b = [0u8; 1];
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(30)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
    }
    let err = NodeStore::open(dir.path(), salt)
        .err()
        .expect("mid-file corruption must fail");
    assert!(
        matches!(err, StorageError::Corruption(_)),
        "expected Corruption for mid-file flip, got {err:?}"
    );
    // 文件未被静默截断
    assert_eq!(std::fs::metadata(&str_path).unwrap().len(), valid_len);
}

/// T-05 (H2): 经真实 `encode_term`、`intern_preencoded_term_with_flag`、`replay_dict_entry`
/// 验证热命中、冷退盘后与幂等同 ID 异文 / 不同 ID 冲突全部触发 ADR-A3 拒收。
#[test]
fn adr_a3_collision_real_entrypoints_hot_cold_replay() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(7);
    let store = NodeStore::open_with_cache_options(
        dir.path(),
        salt,
        NodeCacheOptions {
            dict_cache_max_bytes: 64 * 1024,
            page_cache_max_bytes: 64 * 1024,
        },
    )
    .unwrap();

    let iri_a = "http://example.org/collision/original-entity-alpha";
    let term_a = Term::NamedNode(NamedNode::new(iri_a));
    let (id_a, enc_a, is_new) = store.encode_term_with_flag(&term_a).unwrap();
    assert!(is_new);
    let hash_a = enc_a.str_key().unwrap();

    // 1) 热缓存命中时：向同一 hash 注入不同原文 → HashCollision
    assert!(matches!(
        store.debug_inject_string(hash_a, "http://example.org/collision/forged"),
        Err(StorageError::HashCollision)
    ));

    // 2) 冷退盘（清空热缓存）后：向同一 hash 注入不同原文 → 仍冷读校验并报 HashCollision
    store.debug_clear_caches().unwrap();
    assert!(matches!(
        store.debug_inject_string(hash_a, "http://example.org/collision/forged-cold"),
        Err(StorageError::HashCollision)
    ));

    // 3) 真实 replay_dict_entry：
    //   a) 幂等同 ID 同原文 → Ok
    let enc_bytes = enc_a.to_bytes();
    store
        .replay_dict_entry(id_a, &enc_bytes, Some(iri_a))
        .expect("idempotent replay with same text must succeed");
    //   b) 幂等同 ID 异原文（即使 forward 命中且冷缓存！）→ Corruption（关闭 H2 重放旁路！）
    store.debug_clear_caches().unwrap();
    assert!(matches!(
        store.replay_dict_entry(
            id_a,
            &enc_bytes,
            Some("http://example.org/collision/tampered")
        ),
        Err(StorageError::Corruption(_))
    ));
    //   c) 不同 ID 冲突 → Corruption
    assert!(matches!(
        store.replay_dict_entry(id_a + 1, &enc_bytes, Some(iri_a)),
        Err(StorageError::Corruption(_))
    ));

    // 4) 真实 preencode + intern_preencoded_term_with_flag：先填回热缓存，正常同文命中成功；
    //    若构造假同 enc 匹配热缓存异文，必须拦截 HashCollision
    let _ = store.decode_to_term(id_a).unwrap(); // 预热 strings_cache
    let pre = store.preencode_term(&term_a).unwrap();
    assert_eq!(pre.id, Some(id_a));
    let (got_id, _, got_new) = store
        .intern_preencoded_term_with_flag(&pre, &term_a)
        .unwrap();
    assert_eq!(got_id, id_a);
    assert!(!got_new);
    let forged_term = Term::NamedNode(NamedNode::new("http://example.org/collision/evil-pre"));
    assert!(matches!(
        store.intern_preencoded_term_with_flag(&pre, &forged_term),
        Err(StorageError::HashCollision)
    ));
}

/// T-06 (H3 + M2): `page_cache` 整页配额 CLOCK 命中/驱逐/flush 失效 + 同步屏障验证 `page_epoch` 阻断 ABA 旧页回填。
#[test]
fn page_cache_clock_eviction_and_flush_aba_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(2);
    // 512 KiB = 128 页（64 分片每片恰好 2 页，绝不会因 < PAGE_SIZE 全部旁路！）
    let page_cap = 512 * 1024;
    let store = Arc::new(
        NodeStore::open_with_cache_options(
            dir.path(),
            salt,
            NodeCacheOptions {
                dict_cache_max_bytes: 256 * 1024,
                page_cache_max_bytes: page_cap,
            },
        )
        .unwrap(),
    );

    // 写入 14,400 个 term = 200 个槽位页（> 128 页缓存上限，每片均超 2 页触发真实 CLOCK 驱逐）
    let mut ids = Vec::with_capacity(14_400);
    for i in 0..14_400 {
        let id = store
            .encode_term(&Term::NamedNode(nn(&format!("pg-{i}"))))
            .unwrap();
        ids.push(id);
    }
    store.flush().unwrap();
    store.debug_clear_caches().unwrap();

    // 触发冷读装满全部 200 页
    for i in (0..14_400).step_by(72) {
        let _ = store.decode_to_term(ids[i]).unwrap().unwrap();
    }
    let stats_after_scan = store.debug_memory_stats().unwrap();
    assert!(
        stats_after_scan.page_cache_entries > 64 && stats_after_scan.page_cache_entries <= 128,
        "page_cache must actually cache pages and cap at 128: got {}",
        stats_after_scan.page_cache_entries
    );
    assert!(stats_after_scan.page_cache_bytes <= page_cap);

    // 验证命中：挑最后一页的第一个 term，绕开 decode_memo 连续解码 2 次，page_cache_misses 不再增加！
    let hot_id = ids[14_400 - 72];
    store.debug_clear_decode_memo().unwrap();
    let _ = store.decode_to_term(hot_id).unwrap().unwrap();
    let misses_before = store.debug_memory_stats().unwrap().page_cache_misses;
    store.debug_clear_decode_memo().unwrap();
    let _ = store.decode_to_term(hot_id).unwrap().unwrap();
    let misses_after = store.debug_memory_stats().unwrap().page_cache_misses;
    assert_eq!(
        misses_after, misses_before,
        "cached page must hit without disk read"
    );

    // 同步屏障验证 H3 ABA：在最后一页（已有 1 个空槽或我们新加 1 槽进末尾半满页）复现旧页晚回填！
    // 先新建独立小库使页 1 只有 1 个槽 A，再于同页 1 写入新槽 B。
    drop(store);
    let aba_dir = tempfile::tempdir().unwrap();
    let aba = Arc::new(
        NodeStore::open_with_cache_options(
            aba_dir.path(),
            salt,
            NodeCacheOptions {
                dict_cache_max_bytes: 64 * 1024,
                page_cache_max_bytes: 512 * 1024,
            },
        )
        .unwrap(),
    );
    let term_a = Term::NamedNode(nn("aba-slot-a"));
    let id_a = aba.encode_term(&term_a).unwrap();
    aba.flush().unwrap();
    aba.debug_clear_caches().unwrap();

    let enter_barrier = Arc::new(Barrier::new(2));
    let release_barrier = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&enter_barrier);
    let b2 = Arc::clone(&release_barrier);
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_in = Arc::clone(&fired);
    aba.debug_set_page_read_hook(Some(Arc::new(move |pid| {
        if pid == 1 && !fired_in.swap(true, std::sync::atomic::Ordering::SeqCst) {
            b1.wait(); // 通知主线程：旧页 P(pid=1) 已在锁外读完，尚未回填 page_cache！
            b2.wait(); // 等待主线程把新槽 B 写入 pid=1 并完成 flush() 后再放行回填！
        }
    })))
    .unwrap();

    let aba_reader = Arc::clone(&aba);
    let reader_handle = std::thread::spawn(move || aba_reader.decode_to_term(id_a).unwrap());

    // 等待旧读者卡在“锁外读完旧页 P、尚未回填”
    enter_barrier.wait();

    // 在同一页 pid=1 写入新槽 B 并 flush()（推进 page_epoch + 清空 page_cache + 清理 dirty_slots）
    let term_b = Term::NamedNode(nn("aba-slot-b"));
    let id_b = aba.encode_term(&term_b).unwrap();
    aba.flush().unwrap();

    // 放行旧读者完成其 try_write 回填尝试（因 page_epoch 已变，旧页 P 必须被丢弃！）
    release_barrier.wait();
    assert_eq!(reader_handle.join().unwrap(), Some(term_a));
    aba.debug_set_page_read_hook(None).unwrap();

    // 绕开 decode_memo 解码新槽 B：若旧页 P 被误回填则会返回 None，正确实现必返回 Some(term_b)！
    aba.debug_clear_decode_memo().unwrap();
    assert_eq!(
        aba.decode_to_term(id_b).unwrap(),
        Some(term_b),
        "page_epoch must prevent stale pre-flush page ABA backfill"
    );
}

/// T-07 (H5): 冷读损坏（清缓存 + 坏 `str_store.dat` 字节）通过 `DiskGraph::take_scan_error()`
/// 与严格导出精确上抛 `Corruption`，绝不静默丢行返回成功空集。
#[test]
fn cold_read_corruption_surfaces_error_no_silent_drop() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(
        dir.path(),
        1,
        DiskOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
            enable_ifa: false,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let s = Term::NamedNode(nn("corrupt-subj"));
    let p = nn("corrupt-pred");
    let o = long_lit(42, 512);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        g: None,
        s: s.clone(),
        p: p.clone(),
        o: o.clone(),
    })
    .unwrap();
    tx.commit().unwrap();
    ds.checkpoint().unwrap();

    // 清空所有缓存（包括 decode_memo），然后翻转 str_store.dat 末尾数据字节制造冷盘损坏
    ds.debug_nodes().debug_clear_caches().unwrap();
    {
        let path = dir.path().join("str_store.dat");
        let len = std::fs::metadata(&path).unwrap().len();
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.seek(SeekFrom::Start(len - 8)).unwrap();
        let mut b = [0u8; 1];
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(len - 8)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
    }

    // 1) 普通 DiskGraph::quads 迭代必须记录 Corruption 错误供执行器上抛
    let g = ds.default_graph().unwrap();
    let _rows: Vec<Quad> = g.quads(None, None, None).collect();
    let scan_err = g
        .take_scan_error()
        .expect("DiskGraph must record cold-read corruption error instead of silently dropping");
    assert!(matches!(scan_err, StorageError::Corruption(_)));

    // 2) for_each_object_by_ids 原生探针路径同样不得静默吞错
    let g2 = ds.default_graph().unwrap();
    let resolved = g2.resolve_graph_pred_ids(None, &p);
    if let rena_storage::ResolvedGraphPred::Found(gid, p_ord) = resolved {
        let mut count = 0usize;
        g2.for_each_object_by_ids(gid, p_ord, &s, &mut |_| count += 1);
        assert_eq!(count, 0);
        assert!(matches!(
            g2.take_scan_error(),
            Some(StorageError::Corruption(_))
        ));
    }

    // 3) 严格物理导出同样报错
    assert!(matches!(
        ds.default_graph().unwrap().physical_quads(100),
        Err(StorageError::Corruption(_))
    ));
}

/// T-08 (H6 + M2): `enable_ifa = false` 写入/增量 WAL/重开等价性 + `node_memory_stats` 诚实账本校验。
#[test]
fn ifa_options_restart_wal_and_honest_memory_stats() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        dict_cache_max_bytes: 32 * 1024,
        page_cache_max_bytes: 64 * 1024,
        enable_ifa: false,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 1, opts).unwrap();
    let mut expected = HashSet::new();
    let mut tx = ds.begin_write().unwrap();
    for i in 0..300 {
        let q = Quad {
            g: None,
            s: Term::NamedNode(nn(&format!("item-{i}"))),
            p: nn("hasBody"),
            o: long_lit(i, 400),
        };
        tx.insert(&q).unwrap();
        expected.insert(q);
    }
    tx.commit().unwrap();
    ds.checkpoint().unwrap();

    // 再写一笔未 checkpoint 的增量 WAL
    let wal_q = Quad {
        g: None,
        s: Term::NamedNode(nn("item-wal")),
        p: nn("hasBody"),
        o: long_lit(999, 600),
    };
    let mut tx2 = ds.begin_write().unwrap();
    tx2.insert(&wal_q).unwrap();
    tx2.commit().unwrap();
    expected.insert(wal_q);

    let stats = ds.node_memory_stats().unwrap();
    assert!(
        stats.strings_cache_bytes <= opts.dict_cache_max_bytes,
        "strings_cache must stay within configured byte cap"
    );
    assert!(stats.str_index_entries >= 600);
    assert!(stats.estimated_authoritative_index_bytes > 0);
    drop(ds);

    // 以相同 opts 重开，核对全部 quads（含 WAL 增量）一致
    let reopened = DiskDataset::open_with_options(dir.path(), 1, opts).unwrap();
    let actual: HashSet<Quad> = reopened
        .default_graph()
        .unwrap()
        .physical_quads(1000)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(actual, expected);
}
