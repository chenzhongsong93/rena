//! Issue `#154` Phase 3 TDD 回归：冷段生命周期、防篡改双摘要预检、统一二次回退、只读零写删、
//! 双向 `cold_epoch` Rebase（含 `>1024` ops 大事务微冻结）与 RAII 锁外清理（T012–T013）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::format::{read_and_validate_rcic_meta, SectionKind};
use rena_storage::cold::region::ColdRegion;
use rena_storage::cold::{ColdReadMode, DEFAULT_COLD_FREEZE_THRESHOLD};
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::Duration;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn named_quad(g: &str, s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: Some(nn(g)),
        s: Term::NamedNode(nn(s)),
        p: nn(p),
        o,
    }
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for ent in std::fs::read_dir(dir).unwrap() {
        let ent = ent.unwrap();
        let p = ent.path();
        if p.is_file() {
            let mut f = std::fs::File::open(&p).unwrap();
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).unwrap();
            out.insert(ent.file_name().to_string_lossy().into_owned(), bytes);
        }
    }
    out
}

fn cold_files_with_prefix(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|ent| ent.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".rci"))
        })
        .collect();
    files.sort();
    files
}

fn collect_all_quads(ds: &DiskDataset) -> Result<HashSet<Quad>, StorageError> {
    let g = ds.default_graph()?;
    let mut out: HashSet<Quad> = g.quads(None, None, None).collect();
    if let Some(err) = g.take_scan_error() {
        return Err(err);
    }
    for ng in g.complete_named_graphs(usize::MAX)? {
        for q in g.quads_in_graph(&ng, None, None, None) {
            out.insert(q);
        }
        if let Some(err) = g.take_scan_error() {
            return Err(err);
        }
    }
    Ok(out)
}

#[test]
fn t012_checkpoint_mount_tamper_fallback_readonly_and_runtime_e_files() {
    let def = DiskOptions::default();
    assert!(def.cold_tier_enabled);
    assert_eq!(def.cold_read_mode, ColdReadMode::Auto);
    assert_eq!(def.cold_freeze_threshold, DEFAULT_COLD_FREEZE_THRESHOLD);

    #[cfg(not(unix))]
    {
        let dir_unsup = tempfile::tempdir().unwrap();
        let err = DiskDataset::open_with_options(
            dir_unsup.path(),
            1,
            DiskOptions {
                cold_read_mode: ColdReadMode::Mmap,
                ..DiskOptions::default()
            },
        );
        assert!(matches!(err, Err(StorageError::Unsupported)));
    }

    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 154).unwrap();
    let mut expected = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.create_graph(&nn("urn:g:empty")).unwrap();
        for i in 0..160u64 {
            let q1 = triple(
                &format!("urn:s:{i}"),
                "urn:p:rel",
                &format!("urn:o:{}", i % 37),
            );
            let q2 = named_quad(
                "urn:g:one",
                &format!("urn:ns:{i}"),
                "urn:p:num",
                int_lit(i as i64 - 40),
            );
            assert!(tx.insert(&q1).unwrap());
            assert!(tx.insert(&q2).unwrap());
            expected.insert(q1);
            expected.insert(q2);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let st = ds.cold_memory_stats();
    assert!(st.cold_tier_enabled);
    assert_eq!(st.default_cold_run_count, 1);
    assert_eq!(st.named_cold_run_count, 1);
    assert_eq!(st.default_cold_records, 160);
    assert_eq!(st.named_cold_records, 160);
    assert_eq!(st.hot_insert_records, 0);
    assert_eq!(st.hot_tombstone_records, 0);
    assert!(st.cold_file_bytes > 0);
    assert!(st.compression_ratio > 0.0);
    drop(ds);

    let c1_files = cold_files_with_prefix(dir.path(), "cold_ix_c1_");
    assert_eq!(
        c1_files.len(),
        1,
        "checkpoint gen 1 must produce one c1 rci: {c1_files:?}"
    );
    assert!(cold_files_with_prefix(dir.path(), "cold_ix_e").is_empty());

    // 1. 只读打开零堆挂载且不创建、改写或删除任何磁盘文件
    let before_ro = dir_snapshot(dir.path());
    {
        let ro = DiskDataset::open_readonly(dir.path(), 154).unwrap();
        let ro_stats = ro.cold_memory_stats();
        assert_eq!(ro_stats.default_cold_run_count, 1);
        assert_eq!(ro_stats.named_cold_run_count, 1);
        assert_eq!(collect_all_quads(&ro).unwrap(), expected);
    }
    assert_eq!(
        dir_snapshot(dir.path()),
        before_ro,
        "open_readonly must perform zero disk mutations"
    );

    // 2. `.rci` 非零保留位 / 头坏 CRC：v8 下 .rci 为权威数据并受 MANIFEST 校验，必 Fail-Closed 拒绝
    let saved_c1 = std::fs::read(&c1_files[0]).unwrap();
    {
        let mut corrupted = saved_c1.clone();
        corrupted[116] ^= 0xFF; // reserved u32 inside header
        std::fs::write(&c1_files[0], &corrupted).unwrap();
        assert!(
            matches!(
                DiskDataset::open(dir.path(), 154),
                Err(StorageError::Corruption(_))
            ),
            "v8 corrupted .rci header must fail closed"
        );
    }

    // 3. 构造有效 header+dir 但 SPO+GSPO 块体比特翻转，外加 WAL 新增未落盘事务，
    // 验证 Full 开库立即拦截、Fast 读取块时 Fail-Closed；恢复正确 .rci 后 WAL 正常补齐无冲突
    std::fs::write(&c1_files[0], &saved_c1).unwrap();
    {
        let ds_wal = DiskDataset::open(dir.path(), 154).unwrap();
        assert_eq!(ds_wal.cold_memory_stats().default_cold_run_count, 1);
        let mut tx = ds_wal.begin_write().unwrap();
        let q_new = triple("urn:wal:s0", "urn:wal:p", "urn:wal:o0");
        let q_del = triple("urn:s:0", "urn:p:rel", "urn:o:0");
        assert!(tx.insert(&q_new).unwrap());
        assert!(tx.remove(&q_del).unwrap());
        tx.commit().unwrap();
        expected.insert(q_new);
        expected.remove(&q_del);
        drop(ds_wal);
    }
    {
        let reg = ColdRegion::open(&c1_files[0], ColdReadMode::InMemory, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        drop(reg);
        let mut raw = std::fs::read(&c1_files[0]).unwrap();
        let spo_off = meta.sections[SectionKind::Spo as usize].data_off as usize;
        let gspo_off = meta.sections[SectionKind::Gspo as usize].data_off as usize;
        raw[spo_off + 2] ^= 0x55;
        raw[gspo_off + 2] ^= 0x55;
        std::fs::write(&c1_files[0], &raw).unwrap();

        assert!(
            matches!(
                DiskDataset::open_with_options(
                    dir.path(),
                    154,
                    DiskOptions {
                        verify_on_open: rena_storage::VerifyOnOpenMode::Full,
                        ..DiskOptions::default()
                    }
                ),
                Err(StorageError::Corruption(_))
            ),
            "verify_on_open=full must reject corrupted SPO/GSPO block on open"
        );
        assert!(
            matches!(
                DiskDataset::open(dir.path(), 154).and_then(|fast_ds| collect_all_quads(&fast_ds)),
                Err(StorageError::Corruption(_))
            ),
            "fast open/scan over corrupted SPO/GSPO block must fail closed"
        );

        std::fs::write(&c1_files[0], &saved_c1).unwrap();
        let restored = DiskDataset::open(dir.path(), 154).unwrap();
        assert_eq!(restored.cold_memory_stats().default_cold_run_count, 1);
        assert_eq!(collect_all_quads(&restored).unwrap(), expected);
        restored.checkpoint().unwrap();
        restored.compact().unwrap();
    }

    // 4. v8 已退役 spo.dat/gspo.dat；篡改权威 `graphs_c*.dat` 或 `manifest_c*.rmf` 均必报 Corruption
    assert!(!dir.path().join("spo.dat").exists() && !dir.path().join("gspo.dat").exists());
    let mut auth_targets: Vec<PathBuf> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                (n.starts_with("graphs_c") && n.ends_with(".dat"))
                    || (n.starts_with("manifest_c") && n.ends_with(".rmf"))
            })
        })
        .collect();
    auth_targets.sort();
    assert!(!auth_targets.is_empty());
    for auth_path in auth_targets {
        let saved_auth = std::fs::read(&auth_path).unwrap();
        let flip_off = if saved_auth.len() > 64 {
            64
        } else {
            saved_auth.len() - 4
        };
        let mut bad_auth = saved_auth.clone();
        bad_auth[flip_off] ^= 0xA5;
        std::fs::write(&auth_path, &bad_auth).unwrap();
        assert!(
            matches!(
                DiskDataset::open(dir.path(), 154),
                Err(StorageError::Corruption(_))
            ),
            "tampered {} must fail closed",
            auth_path.display()
        );
        std::fs::write(&auth_path, &saved_auth).unwrap();
    }

    // 4b. Stage-1 崩溃窗口（高代未激活孤儿 .rci/.rmf 残留）时只读打开按当前 superblock 挂载且零写盘
    {
        let orphan_rci = dir.path().join("cold_ix_c99_99.rci");
        let orphan_rmf = dir.path().join("manifest_c99_99.rmf");
        std::fs::write(&orphan_rci, b"ORPHAN_STAGE1_RCI").unwrap();
        std::fs::write(&orphan_rmf, b"ORPHAN_STAGE1_RMF").unwrap();

        let snap_intent_ro = dir_snapshot(dir.path());
        {
            let ro = DiskDataset::open_readonly(dir.path(), 154).unwrap();
            assert_eq!(ro.cold_memory_stats().default_cold_run_count, 1);
            assert_eq!(collect_all_quads(&ro).unwrap(), expected);
        }
        assert_eq!(
            dir_snapshot(dir.path()),
            snap_intent_ro,
            "open_readonly with Stage-1 orphans must zero-write"
        );
        std::fs::remove_file(&orphan_rci).unwrap();
        std::fs::remove_file(&orphan_rmf).unwrap();
    }

    // 5. 运行期自动 `minor_freeze` / `major_compact` 仅写 `cold_ix_e*.rci`，保留既有 `cold_ix_c2_*.rci`
    let rt_dir = tempfile::tempdir().unwrap();
    let ds_rt = DiskDataset::open_with_options(
        rt_dir.path(),
        154,
        DiskOptions {
            cold_freeze_threshold: 80,
            cold_cache_max_bytes: 128 * 1024,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let mut rt_exp = HashSet::new();
    {
        let mut tx = ds_rt.begin_write().unwrap();
        for i in 0..40u64 {
            let q = triple(&format!("urn:b:{i}"), "urn:p:init", "urn:v:init");
            assert!(tx.insert(&q).unwrap());
            rt_exp.insert(q);
        }
        tx.commit().unwrap();
    }
    ds_rt.checkpoint().unwrap();
    let rt_c1 = cold_files_with_prefix(rt_dir.path(), "cold_ix_c1_");
    assert_eq!(rt_c1.len(), 1);
    let rt_c1_bytes = std::fs::read(&rt_c1[0]).unwrap();

    // 连续触发 5 次冻结 + 删除，跨过 MAX_COLD_RUNS = 4 与墓碑合并阈值
    for round in 0..6u64 {
        let mut tx = ds_rt.begin_write().unwrap();
        for i in 0..85u64 {
            let q = triple(
                &format!("urn:r:{round}:{i}"),
                "urn:p:bulk",
                &format!("urn:o:{i}"),
            );
            assert!(tx.insert(&q).unwrap());
            rt_exp.insert(q);
        }
        if round == 2 {
            for i in 0..30u64 {
                let q = triple(&format!("urn:b:{i}"), "urn:p:init", "urn:v:init");
                assert!(tx.remove(&q).unwrap());
                rt_exp.remove(&q);
            }
        }
        tx.commit().unwrap();
    }
    let rt_stats = ds_rt.cold_memory_stats();
    assert!(
        rt_stats.minor_freeze_count >= 1,
        "expected minor_freeze_count >= 1, got {rt_stats:?}"
    );
    assert!(
        rt_stats.major_compact_count >= 1,
        "expected major_compact_count >= 1, got {rt_stats:?}"
    );
    assert!(rt_stats.default_cold_run_count <= 4);
    assert!(!cold_files_with_prefix(rt_dir.path(), "cold_ix_e").is_empty());
    assert_eq!(
        std::fs::read(&rt_c1[0]).unwrap(),
        rt_c1_bytes,
        "runtime freeze/compact must preserve checkpoint c<gen> file on disk"
    );
    assert_eq!(collect_all_quads(&ds_rt).unwrap(), rt_exp);

    // 显式 checkpoint + compact 后产出单基底 run，旧 e*.rci / c1 随快照释放清理
    ds_rt.checkpoint().unwrap();
    assert!(cold_files_with_prefix(rt_dir.path(), "cold_ix_e").is_empty());
    ds_rt.compact().unwrap();
    assert_eq!(cold_files_with_prefix(rt_dir.path(), "cold_ix_c").len(), 1);
    assert!(cold_files_with_prefix(rt_dir.path(), "cold_ix_c1_").is_empty());
    assert_eq!(collect_all_quads(&ds_rt).unwrap(), rt_exp);
}

#[test]
fn t013_concurrent_rebase_large_tx_floor_staged_guard_and_snapshot_roots() {
    // 1. 超过 COLD_REBASE_LOG_MAX_OPS (1024) 的大事务（cold_rebase_floor == last_txid）后
    // minor_freeze 必须满足 S_1.cold_rebase_floor <= S_0.last_txid 并成功生效
    let large_dir = tempfile::tempdir().unwrap();
    let ds_large = DiskDataset::open_with_options(
        large_dir.path(),
        7,
        DiskOptions {
            cold_freeze_threshold: 1_200,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let mut big_expected = HashSet::new();
    {
        let mut tx = ds_large.begin_write().unwrap();
        for i in 0..1_500u64 {
            let q = triple(
                &format!("urn:big:{i}"),
                "urn:p:big",
                &format!("urn:bo:{}", i % 101),
            );
            assert!(tx.insert(&q).unwrap());
            big_expected.insert(q);
        }
        tx.commit().unwrap();
    }
    let st_big = ds_large.cold_memory_stats();
    assert!(
        st_big.minor_freeze_count >= 1
            && st_big.default_cold_records >= 1_500
            && st_big.hot_insert_records == 0,
        "large tx >1024 ops sets floor == last_txid and minor_freeze MUST succeed: {st_big:?}"
    );
    assert_eq!(collect_all_quads(&ds_large).unwrap(), big_expected);

    // 2. 高并发写者 + 频繁 minor_freeze/major_compact + 并发 checkpoint + 长持 pin_snapshot +
    // open_with_read_root_tracking 锁外释放与旧 .rci 无占用清理
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(
        DiskDataset::open_with_options(
            dir.path(),
            154,
            DiskOptions {
                cold_freeze_threshold: 35,
                cold_cache_max_bytes: 64 * 1024,
                ..DiskOptions::default()
            },
        )
        .unwrap(),
    );

    // 初始化一批冷数据与命名图并钉扎一个老快照票
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..60u64 {
            let q = named_quad(
                "urn:g:pin",
                &format!("urn:ps:{i}"),
                "urn:p",
                int_lit(i as i64),
            );
            assert!(tx.insert(&q).unwrap());
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let ticket = ds.pin_snapshot().unwrap();
    let pinned_view = ds.read_pinned(ticket.id).unwrap();
    assert_eq!(
        pinned_view.count_graph_triples(Some(&nn("urn:g:pin"))),
        Some(60)
    );

    let start = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for wid in 0..4usize {
        let ds_w = Arc::clone(&ds);
        let bar = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            let mut written = Vec::new();
            for step in 0..45u64 {
                let g = format!("urn:g:w{wid}");
                loop {
                    match ds_w.begin_write() {
                        Ok(mut tx) => {
                            let q1 = named_quad(
                                &g,
                                &format!("urn:s:{wid}:{step}"),
                                "urn:p:step",
                                int_lit((wid as i64) * 1000 + step as i64),
                            );
                            let q2 = triple(
                                &format!("urn:ds:{wid}:{step}"),
                                "urn:p:def",
                                &format!("urn:do:{}", step % 7),
                            );
                            assert!(tx.insert(&q1).unwrap());
                            assert!(tx.insert(&q2).unwrap());
                            tx.commit().unwrap();
                            written.push(q1);
                            written.push(q2);
                            break;
                        }
                        Err(StorageError::WriteConflict) => std::thread::yield_now(),
                        Err(e) => panic!("unexpected writer error: {e:?}"),
                    }
                }
            }
            written
        }));
    }

    // 线程 5：并发周期触发 checkpoint
    let ds_c = Arc::clone(&ds);
    let bar_c = Arc::clone(&start);
    let ckpt_h = std::thread::spawn(move || {
        bar_c.wait();
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(8));
            ds_c.checkpoint().unwrap();
        }
    });

    start.wait();
    let mut all_expected: HashSet<Quad> = pinned_view.quads(None, None, None).collect();
    for ng in pinned_view.complete_named_graphs(usize::MAX).unwrap() {
        all_expected.extend(pinned_view.quads_in_graph(&ng, None, None, None));
    }
    for h in handles {
        all_expected.extend(h.join().unwrap());
    }
    ckpt_h.join().unwrap();

    // 校验老快照隔离、并发写无一丢失
    assert_eq!(
        pinned_view.count_graph_triples(Some(&nn("urn:g:pin"))),
        Some(60),
        "pinned snapshot must remain isolated during freezes & checkpoints"
    );
    assert_eq!(collect_all_quads(&ds).unwrap(), all_expected);

    // 释放钉扎与老视图后再做一次 checkpoint，验证所有旧 e*.rci / 旧 c<old_gen> 被彻底释放并清理（Windows 无占用锁死）
    drop(pinned_view);
    ds.release_pinned(ticket.id).unwrap();
    ds.checkpoint().unwrap();
    assert!(
        cold_files_with_prefix(dir.path(), "cold_ix_e").is_empty(),
        "stale runtime e-files must unlink once old snapshots release"
    );
    ds.compact().unwrap();
    let c_left = cold_files_with_prefix(dir.path(), "cold_ix_c");
    assert_eq!(
        c_left.len(),
        1,
        "only latest checkpoint gen rci should remain: {c_left:?}"
    );

    // 3. 验证 trusted read-root-tracking + 冷压缩段 Drop 不在 SnapshotRoots Mutex 内触发死锁或占用泄露
    let trk_dir = tempfile::tempdir().unwrap();
    let ds_trk = DiskDataset::open_with_read_root_tracking(trk_dir.path(), 9).unwrap();
    {
        let mut tx = ds_trk.begin_write().unwrap();
        for i in 0..50u64 {
            assert!(tx
                .insert(&triple(&format!("urn:t:{i}"), "urn:p:t", "urn:o:t"))
                .unwrap());
        }
        tx.commit().unwrap();
    }
    ds_trk.checkpoint().unwrap();
    let held_graph = ds_trk.default_graph().unwrap();
    {
        let mut tx = ds_trk.begin_write().unwrap();
        assert!(tx
            .insert(&triple("urn:t:extra", "urn:p:t", "urn:o:t"))
            .unwrap());
        tx.commit().unwrap();
    }
    ds_trk.checkpoint().unwrap();
    assert_eq!(held_graph.len(), 50);
    drop(held_graph);
    ds_trk.checkpoint().unwrap();
    ds_trk.compact().unwrap();
    let final_c = cold_files_with_prefix(trk_dir.path(), "cold_ix_c");
    assert_eq!(
        final_c.len(),
        1,
        "old tracked checkpoint rci must unlink cleanly outside mutex"
    );
}

#[test]
fn t014_partial_major_compact_preserves_checkpoint_base_run() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(
        dir.path(),
        192,
        DiskOptions {
            cold_freeze_threshold: 80,
            cold_cache_max_bytes: 128 * 1024,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let mut expected = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..160u64 {
            let q = triple(&format!("urn:base:{i}"), "urn:p:b", &format!("urn:v:{i}"));
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        for i in 0..40u64 {
            let q = named_quad(
                "urn:g:base",
                &format!("urn:nb:{i}"),
                "urn:p:nb",
                int_lit(i as i64),
            );
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let c1 = cold_files_with_prefix(dir.path(), "cold_ix_c1_");
    assert_eq!(c1.len(), 1);
    let c1_size = std::fs::metadata(&c1[0]).unwrap().len();
    let c1_bytes = std::fs::read(&c1[0]).unwrap();

    // 连续插入触发 >= 5 次冻结跨过 MAX_COLD_RUNS=4（且无超限墓碑），仅局部合并运行期 e*.rci，绝不重写 base_run
    for round in 0..5u64 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..85u64 {
            let q = triple(
                &format!("urn:rt:{round}:{i}"),
                "urn:p:rt",
                &format!("urn:rto:{i}"),
            );
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        if round == 4 {
            for i in 0..3u64 {
                let del_q = triple(&format!("urn:base:{i}"), "urn:p:b", &format!("urn:v:{i}"));
                assert!(tx.remove(&del_q).unwrap());
                expected.remove(&del_q);
            }
        }
        tx.commit().unwrap();
    }
    let st_partial = ds.cold_memory_stats();
    assert!(
        st_partial.major_compact_count >= 1,
        "partial major_compact must run: {st_partial:?}"
    );
    assert!(st_partial.default_cold_run_count <= 4);
    assert_eq!(st_partial.hot_tombstone_records, 3);
    assert_eq!(
        std::fs::read(&c1[0]).unwrap(),
        c1_bytes,
        "base_run checkpoint rci must remain untouched on disk"
    );
    // 确保运行期冷段总和仍保持原 c1 依然在位且没有额外重写出第二份等大 base_run
    let c1_plus_expected_e_min = c1_size;
    assert!(st_partial.cold_file_bytes >= c1_plus_expected_e_min);
    let e_files = cold_files_with_prefix(dir.path(), "cold_ix_e");
    assert!(!e_files.is_empty());
    let max_e_len = e_files
        .iter()
        .map(|p| std::fs::metadata(p).unwrap().len())
        .max()
        .unwrap_or(0);
    assert!(
        st_partial.default_cold_records >= 160 + 425,
        "cold records must include base_run + runtime segments: {st_partial:?}"
    );
    assert!(
        max_e_len < c1_size + 4096 || st_partial.default_cold_run_count >= 2,
        "runtime e*.rci should not absorb checkpoint base_run during !tomb_over_limit compact"
    );
    assert_eq!(ds.default_graph().unwrap().len(), 160 + 425 - 3);
    assert_eq!(collect_all_quads(&ds).unwrap(), expected);

    // 超过 tomb_over_limit (>= threshold / 4 = 20) 时仍执行全量清墓碑合并
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 3..28u64 {
            let del_q = triple(&format!("urn:base:{i}"), "urn:p:b", &format!("urn:v:{i}"));
            assert!(tx.remove(&del_q).unwrap());
            expected.remove(&del_q);
        }
        tx.commit().unwrap();
    }
    let st_full = ds.cold_memory_stats();
    assert_eq!(st_full.hot_tombstone_records, 0);
    assert_eq!(st_full.default_cold_run_count, 1);
    assert_eq!(collect_all_quads(&ds).unwrap(), expected);
}
