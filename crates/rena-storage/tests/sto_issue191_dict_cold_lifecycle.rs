//! Issue `#191` Phase 4 TDD：伴生冷词典零堆重开、WAL 尾增量扫描、双摘要防篡改、崩溃重试、
//! 只读零写删、RNBK v2 备份恢复与并发 Freeze/Checkpoint Cut 压力测试（T011）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn long_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: format!("{s}-{}", "L".repeat(48)),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn triple_long(i: u64, prefix: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("urn:{prefix}:s:{i}"))),
        nn("urn:p:val"),
        long_lit(&format!("{prefix}-obj-{i}")),
    )
}

fn opts_lifecycle(freeze_threshold: usize) -> DiskOptions {
    DiskOptions {
        dict_cache_max_bytes: 16 * 1024,
        dict_forward_cache_max_bytes: 32 * 1024,
        dict_str_index_cache_max_bytes: 16 * 1024,
        dict_freeze_threshold: freeze_threshold,
        cold_freeze_threshold: 0,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 1024 * 1024,
        ..DiskOptions::default()
    }
}

fn rdi_files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".rdi"))
        })
        .collect();
    out.sort();
    out
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for ent in std::fs::read_dir(dir).unwrap() {
        let ent = ent.unwrap();
        let p = ent.path();
        if p.is_file() {
            let mut f = std::fs::File::open(&p).unwrap();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            out.insert(ent.file_name().to_string_lossy().into_owned(), buf);
        }
    }
    out
}

fn collect_all_quads(ds: &DiskDataset) -> HashSet<Quad> {
    let g = ds.default_graph().unwrap();
    g.quads(None, None, None).collect()
}

fn flip_file_byte(path: &Path, off: u64, mask: u8) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= mask;
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn cold_reopen_zero_heap_and_initial_hot_seq0_checkpoint_preservation() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();

    // 1. 先关闭 cold_tier 写入并 checkpoint：`v8` 下 checkpoint 仍生成权威 `cold_dict_c*`，
    //    随后以 `cold_tier_enabled = false` 重开必须全量解包回热表 (`!cold_dict_mounted` 且 `forward_hot_entries >= 160`)
    {
        let mut no_cold_opts = opts_lifecycle(0);
        no_cold_opts.cold_tier_enabled = false;
        let ds = DiskDataset::open_with_options(dir.path(), 191, no_cold_opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..80u64 {
            let q = triple_long(i, "seq0");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
        assert!(!rdi_files(dir.path(), "cold_dict_c").is_empty());
    }
    {
        let mut no_cold_opts = opts_lifecycle(0);
        no_cold_opts.cold_tier_enabled = false;
        let ds = DiskDataset::open_with_options(dir.path(), 191, no_cold_opts).unwrap();
        let st_open = ds.node_memory_stats().unwrap();
        assert!(!st_open.cold_dict_mounted);
        assert!(st_open.forward_hot_entries >= 160);
        assert_eq!(collect_all_quads(&ds), expected);
        ds.checkpoint().unwrap();
        let st_ckpt = ds.node_memory_stats().unwrap();
        assert!(!st_ckpt.cold_dict_mounted);
        assert!(!rdi_files(dir.path(), "cold_dict_c").is_empty());
        assert_eq!(collect_all_quads(&ds), expected);
    }

    // 3. 再次重开验证真正 0-heap 冷挂载（forward_hot == 0 且 str_index_hot == 0）及全量语义一致
    let cold_ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
    let st_cold = cold_ds.node_memory_stats().unwrap();
    assert!(st_cold.cold_dict_mounted);
    assert_eq!(st_cold.forward_hot_entries, 0);
    assert_eq!(st_cold.str_index_hot_entries, 0);
    assert_eq!(st_cold.estimated_authoritative_index_bytes, 0);
    assert_eq!(collect_all_quads(&cold_ds), expected);
    for q in &expected {
        let sid = cold_ds.debug_nodes().try_lookup(&q.s).unwrap().unwrap();
        let oid = cold_ds.debug_nodes().try_lookup(&q.o).unwrap().unwrap();
        assert_eq!(
            cold_ds.debug_nodes().decode_to_term(sid).unwrap().as_ref(),
            Some(&q.s)
        );
        assert_eq!(
            cold_ds.debug_nodes().decode_to_term(oid).unwrap().as_ref(),
            Some(&q.o)
        );
    }
}

#[test]
fn post_checkpoint_wal_tail_incremental_scan_torn_wal_and_mid_str_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..50u64 {
            let q = triple_long(i, "base");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();

        // checkpoint 后不调用再次 checkpoint，直接追加 WAL 尾段新词项事务
        let mut tx2 = ds.begin_write().unwrap();
        for i in 0..12u64 {
            let q = triple_long(i, "wal_tail");
            assert!(tx2.insert(&q).unwrap());
            expected.insert(q);
        }
        tx2.commit().unwrap();
    }

    // 重开：应挂载 base_run，且仅把 WAL 尾段增量写入 forward_hot / str_index_hot
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        let st = ds.node_memory_stats().unwrap();
        assert!(st.cold_dict_mounted);
        assert!(st.forward_hot_entries > 0 && st.forward_hot_entries < 40);
        assert_eq!(collect_all_quads(&ds), expected);
    }

    // WAL 末尾叠加半截 torn tail 字节：重开须容忍截尾并保住已提交 WAL 尾事务
    let wal_path = dir.path().join("wal.log");
    let saved_wal = std::fs::read(&wal_path).unwrap();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]).unwrap();
        f.sync_all().unwrap();
    }
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        assert!(ds.node_memory_stats().unwrap().cold_dict_mounted);
        assert_eq!(collect_all_quads(&ds), expected);
    }
    std::fs::write(&wal_path, &saved_wal).unwrap();

    // 在增量 str_store 尾段中部（checkpoint covered_str_len 之后、末尾之前）翻坏 CRC：
    // open_mode_from_offset_checked 必须在看到后继有效记录后以 Corruption Fail-Closed 拒绝
    let c1_files = rdi_files(dir.path(), "cold_dict_c1_");
    assert_eq!(c1_files.len(), 1);
    let covered_str_len = {
        let run = rena_storage::node::dict_cold::reader::FrozenDictRun::open_file(
            &c1_files[0],
            ColdReadMode::Paged,
            0,
            true,
            1,
            1,
            false,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
        )
        .unwrap();
        run.header.covered_str_len
    };
    let str_path = dir.path().join("str_store.dat");
    assert!(std::fs::metadata(&str_path).unwrap().len() > covered_str_len + 48);
    flip_file_byte(&str_path, covered_str_len + 1, 0x77);
    assert!(
        matches!(
            DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)),
            Err(StorageError::Corruption(_))
        ),
        "mid-file str_store corruption in post-checkpoint tail must fail closed"
    );
}

#[test]
fn tamper_matrix_rdi_fallback_vs_authoritative_nodes_and_str_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..40u64 {
            let q = triple_long(i, "tamper");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }

    // 1. v8 下 .rdi 为权威介质且受 MANIFEST 保护：篡改 .rdi 头校验位必须 Fail-Closed 拒绝；恢复原字节后正常开启
    let c1 = rdi_files(dir.path(), "cold_dict_c1_");
    assert_eq!(c1.len(), 1);
    let saved_c1 = std::fs::read(&c1[0]).unwrap();
    flip_file_byte(&c1[0], 124, 0xAA);
    assert!(
        matches!(
            DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)),
            Err(StorageError::Corruption(_))
        ),
        "tampered v8 authoritative .rdi must fail closed"
    );
    std::fs::write(&c1[0], &saved_c1).unwrap();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        assert!(ds.node_memory_stats().unwrap().cold_dict_mounted);
        assert_eq!(collect_all_quads(&ds), expected);
        ds.checkpoint().unwrap();
    }
    assert!(!rdi_files(dir.path(), "cold_dict_c").is_empty());

    // 2. 即使伴生 cold_dict_c* 完整合法，篡改权威 nodes.dat 页体或 str_store.dat 记录绝不绕过：
    // Full 开库立即拦截；Fast 模式下扫描解码或 verify_integrity 必报 Corruption
    for (file_name, off) in [("nodes.dat", 4120u64), ("str_store.dat", 10u64)] {
        let target = dir.path().join(file_name);
        let saved = std::fs::read(&target).unwrap();
        flip_file_byte(&target, off, 0x55);
        let mut full_opts = opts_lifecycle(0);
        full_opts.verify_on_open = rena_storage::VerifyOnOpenMode::Full;
        assert!(
            matches!(
                DiskDataset::open_with_options(dir.path(), 191, full_opts),
                Err(StorageError::Corruption(_))
            ),
            "valid .rdi must NEVER mask authoritative {file_name} corruption under Full"
        );
        let verify_res = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0))
            .and_then(|ds| {
                if file_name == "nodes.dat" {
                    let g = ds.default_graph()?;
                    let _ = g.quads(None, None, None).count();
                    if let Some(err) = g.take_scan_error() {
                        return Err(err);
                    }
                }
                ds.verify_integrity()
            });
        assert!(
            matches!(verify_res, Err(StorageError::Corruption(_))),
            "valid .rdi must NEVER mask authoritative {file_name} corruption on scan/verify"
        );
        std::fs::write(&target, &saved).unwrap();
    }
}

#[test]
fn ckpt_intent_skip_and_fail_after_intent_renames_retry_zero_loss() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();
    let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30u64 {
            let q = triple_long(i, "ckpt0");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    // 1. 模拟 v8 Stage-1 崩溃残留更高代未激活孤儿段/manifest：只读打开按 superblock 所指 gen=1 零写盘挂载且数据完整
    let orphan_rdi = dir.path().join("cold_dict_c2_99.rdi");
    let orphan_rmf = dir.path().join("manifest_c2_99.rmf");
    std::fs::write(&orphan_rdi, b"ORPHAN_STAGE1_RDI").unwrap();
    std::fs::write(&orphan_rmf, b"ORPHAN_STAGE1_RMF").unwrap();
    let snap_orphan_ro = dir_snapshot(dir.path());
    {
        let ro =
            DiskDataset::open_readonly_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        assert!(ro.node_memory_stats().unwrap().cold_dict_mounted);
        assert_eq!(collect_all_quads(&ro), expected);
    }
    assert_eq!(dir_snapshot(dir.path()), snap_orphan_ro);
    std::fs::remove_file(&orphan_rdi).unwrap();
    std::fs::remove_file(&orphan_rmf).unwrap();

    // 2. 注入 Phase 3 intent/改名后崩溃窗口故障 -> 第二次重试 checkpoint 必须零丢失成功并激活冷词典
    let ds2 = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
    {
        let mut tx = ds2.begin_write().unwrap();
        for i in 0..25u64 {
            let q = triple_long(i, "ckpt_retry");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
    }
    ds2.debug_fail_checkpoint_after_intent_renames(1);
    let err = ds2.checkpoint();
    assert!(
        matches!(err, Err(StorageError::Corruption(ref s)) if s.contains("TEST_FAIL_AFTER_INTENT_RENAMES"))
    );
    ds2.checkpoint().unwrap();
    drop(ds2);

    let ds3 = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
    assert!(ds3.node_memory_stats().unwrap().cold_dict_mounted);
    assert_eq!(
        (
            ds3.node_memory_stats().unwrap().forward_hot_entries,
            ds3.node_memory_stats().unwrap().str_index_hot_entries
        ),
        (0, 0)
    );
    assert_eq!(collect_all_quads(&ds3), expected);
}

#[test]
fn open_readonly_zero_disk_mutation_even_with_wal_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..35u64 {
            let q = triple_long(i, "ro_base");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();

        let mut tx2 = ds.begin_write().unwrap();
        for i in 0..8u64 {
            let q = triple_long(i, "ro_tail");
            assert!(tx2.insert(&q).unwrap());
            expected.insert(q);
        }
        tx2.commit().unwrap();
    }

    let snap_before = dir_snapshot(dir.path());
    {
        let ro =
            DiskDataset::open_readonly_with_options(dir.path(), 191, opts_lifecycle(0)).unwrap();
        assert!(ro.node_memory_stats().unwrap().cold_dict_mounted);
        assert_eq!(collect_all_quads(&ro), expected);
        for q in &expected {
            let sid = ro.debug_nodes().try_lookup(&q.s).unwrap().unwrap();
            assert_eq!(
                ro.debug_nodes().decode_to_term(sid).unwrap().as_ref(),
                Some(&q.s)
            );
        }
    }
    assert_eq!(
        dir_snapshot(dir.path()),
        snap_before,
        "open_readonly must never mutate disk"
    );
}

#[cfg(feature = "raft")]
#[test]
fn rnbk_v2_backup_and_restore_preserves_dict_cold_and_wal() {
    let src = tempfile::tempdir().unwrap();
    let bak_dir = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let mut expected = HashSet::new();

    let ds = DiskDataset::open_with_options(src.path(), 191, opts_lifecycle(0)).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30u64 {
            let q = triple_long(i, "rnbk_base");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..10u64 {
            let q = triple_long(i, "rnbk_wal");
            assert!(tx.insert(&q).unwrap());
            expected.insert(q);
        }
        tx.commit().unwrap();
    }
    let bak_path = bak_dir.path().join("backup.rnbk");
    rena_storage::backup::backup_to_file(src.path(), &bak_path, false, ds.committed_txid())
        .unwrap();
    drop(ds);

    rena_storage::restore_from_file(&bak_path, dst.path(), None).unwrap();
    let restored = DiskDataset::open_with_options(dst.path(), 191, opts_lifecycle(0)).unwrap();
    assert_eq!(collect_all_quads(&restored), expected);
    restored.checkpoint().unwrap();
    drop(restored);

    let re_cold = DiskDataset::open_with_options(dst.path(), 191, opts_lifecycle(0)).unwrap();
    assert!(re_cold.node_memory_stats().unwrap().cold_dict_mounted);
    assert_eq!(collect_all_quads(&re_cold), expected);
}

#[test]
fn concurrent_writers_aba_removers_minor_freeze_and_checkpoint_cut_stress() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(48)).unwrap());
    let done = Arc::new(AtomicBool::new(false));

    // 先种子写入若干固定三元组用于读并发校验，及独立孤儿词项池用于 ABA 删-重插压测
    let mut oracle_seed = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30u64 {
            let q = triple_long(i, "seed");
            assert!(tx.insert(&q).unwrap());
            oracle_seed.insert(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let mut handles = Vec::new();

    // 线程 1：持续小批写提交（触发多轮运行期 minor_freeze / major_compact）
    let ds_w = Arc::clone(&ds);
    handles.push(std::thread::spawn(move || {
        let mut written = Vec::new();
        for i in 0..180u64 {
            let q = triple_long(i, "conc_w");
            let mut tx = ds_w.begin_write().unwrap();
            assert!(tx.insert(&q).unwrap());
            tx.commit().unwrap();
            written.push(q);
        }
        written
    }));

    // 线程 2：并发对无三元组引用的孤儿词项执行 encode -> remove_term -> encode ABA 震荡
    let ds_aba = Arc::clone(&ds);
    let done_aba = Arc::clone(&done);
    handles.push(std::thread::spawn(move || {
        let mut i = 0u64;
        while !done_aba.load(Ordering::Relaxed) {
            let t = Term::NamedNode(nn(&format!("urn:orphan:aba:{}", i % 16)));
            let _ = ds_aba.debug_nodes().encode_term(&t).unwrap();
            let _ = ds_aba.debug_nodes().remove_term(&t).unwrap();
            let id = ds_aba.debug_nodes().encode_term(&t).unwrap();
            assert_eq!(
                ds_aba.debug_nodes().decode_to_term(id).unwrap().as_ref(),
                Some(&t)
            );
            i += 1;
        }
        Vec::new()
    }));

    // 线程 3：并发冷热穿透查询与解码校验
    let ds_r = Arc::clone(&ds);
    let done_r = Arc::clone(&done);
    let seed_sample = oracle_seed.iter().take(10).cloned().collect::<Vec<_>>();
    handles.push(std::thread::spawn(move || {
        while !done_r.load(Ordering::Relaxed) {
            for q in &seed_sample {
                let id = ds_r.debug_nodes().try_lookup(&q.s).unwrap().unwrap();
                assert_eq!(
                    ds_r.debug_nodes().decode_to_term(id).unwrap().as_ref(),
                    Some(&q.s)
                );
            }
            let _ = ds_r
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .count();
        }
        Vec::new()
    }));

    // 线程 4：并发周期性执行 checkpoint Cut
    let ds_c = Arc::clone(&ds);
    let done_c = Arc::clone(&done);
    handles.push(std::thread::spawn(move || {
        while !done_c.load(Ordering::Relaxed) {
            ds_c.checkpoint().unwrap();
            std::thread::sleep(Duration::from_millis(8));
        }
        Vec::new()
    }));

    let written_vec = handles.remove(0).join().unwrap();
    done.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    for q in written_vec {
        oracle_seed.insert(q);
    }

    ds.checkpoint().unwrap();
    assert_eq!(collect_all_quads(&ds), oracle_seed);
    drop(ds);

    let reopened = DiskDataset::open_with_options(dir.path(), 191, opts_lifecycle(48)).unwrap();
    assert!(reopened.node_memory_stats().unwrap().cold_dict_mounted);
    assert_eq!(collect_all_quads(&reopened), oracle_seed);
}
