//! Issue `#192` (`RENA-STORE-I192-03` & `RENA-STORE-I192-04`)：Phase 4.5 `CDLT v1` 脏槽溢写
//! （运行期零写 `nodes.dat` + `dirty_count == 0` 查询命中）、有界 `dict_logged`、WAL/脏段压力
//! `checkpoint_if_needed`、有界并行检查点与 `MemoryBudgetPlan` 校验专项测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::ColdReadMode;
use rena_storage::memory_budget::{MemoryBudgetOverrides, MemoryBudgetPlan};
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn long_quad(i: u64, prefix: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("urn:{prefix}:s:{i}"))),
        nn("urn:p:val"),
        Term::Literal(Literal {
            lexical: format!("{prefix}-val-{i}-{}", "X".repeat(32)),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )
}

fn rdl_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cold_dirty_") && n.ends_with(".rdl"))
        })
        .collect();
    out.sort();
    out
}

#[test]
fn phase4_5_dirty_spill_zero_nodes_dat_mutation_and_dirty_count_zero_read() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        enable_ifa: false,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 48,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
    let nodes_path = dir.path().join("nodes.dat");
    let nodes_before = std::fs::read(&nodes_path).unwrap();

    // 每批 30 条(=60词项 >= 48)，运行 3 轮；期间触发 minor_freeze(e*.rdi) 与 Phase 4.5 (cold_dirty_e*.rdl)
    let mut expected = HashSet::new();
    let mut sample_terms = Vec::new();
    for round in 0..3u64 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30u64 {
            let q = long_quad(round * 30 + i, "rdl");
            if i == 0 {
                sample_terms.push(q.s.clone());
            }
            tx.insert(&q).unwrap();
            expected.insert(q);
        }
        tx.commit().unwrap();
    }

    assert_eq!(
        std::fs::read(&nodes_path).unwrap(),
        nodes_before,
        "运行期 Phase 4.5 溢写必须零修改 nodes.dat"
    );
    assert!(
        !rdl_files(dir.path()).is_empty(),
        "Phase 4.5 须生成 cold_dirty_e*.rdl 溢写段"
    );
    assert!(ds.debug_nodes().dirty_cold_run_count() >= 1);
    assert_eq!(
        ds.debug_nodes().debug_dirty_count(),
        0,
        "Phase 4.5 溢写后热 dirty_count 应降至 0"
    );

    // 清空缓存后在 dirty_count == 0 状态下从 dirty_cold_runs 精准解码槽位
    ds.debug_nodes().debug_clear_caches().unwrap();
    for s in &sample_terms {
        let id = ds.debug_nodes().try_lookup(s).unwrap().unwrap();
        assert_eq!(
            ds.debug_nodes().decode_to_term(id).unwrap().as_ref(),
            Some(s)
        );
    }

    // checkpoint 刷入 nodes.dat 并清理全部运行时 .rdl
    ds.checkpoint().unwrap();
    assert!(
        rdl_files(dir.path()).is_empty(),
        "checkpoint 后须清理全部运行时 .rdl"
    );
    assert_eq!(ds.debug_nodes().dirty_cold_run_count(), 0);
    assert!(std::fs::metadata(&nodes_path).unwrap().len() > nodes_before.len() as u64);
    drop(ds);

    let reopened = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect::<HashSet<_>>(),
        expected
    );
}

#[test]
fn dict_logged_bounded_and_wal_pressure_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        enable_ifa: false,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        dict_logged_max_entries: 16,
        wal_checkpoint_bytes: 8 * 1024,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
    let mut expected = HashSet::new();
    let mut ckpt_triggered = false;

    for round in 0..8u64 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..25u64 {
            let q = long_quad(round * 25 + i, "walp");
            tx.insert(&q).unwrap();
            expected.insert(q);
        }
        tx.commit().unwrap();
        assert!(
            ds.debug_dict_logged_len() <= 16,
            "dict_logged={} 超出上限 16",
            ds.debug_dict_logged_len()
        );
        let prev_ckpt = ds.checkpoint_count();
        // threshold = u64::MAX，完全依赖 wal_checkpoint_bytes 压力触发
        ds.checkpoint_if_needed(u64::MAX).unwrap();
        if ds.checkpoint_count() > prev_ckpt {
            ckpt_triggered = true;
            assert_eq!(
                ds.wal_approx_len(),
                0,
                "checkpoint 截断后 WAL 近似长度应归零"
            );
        }
    }
    assert!(
        ckpt_triggered,
        "WAL 超过 wal_checkpoint_bytes 时必须触发压力 checkpoint"
    );
    drop(ds);

    let reopened = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect::<HashSet<_>>(),
        expected
    );
}

#[test]
fn dirty_cold_run_pressure_triggers_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        enable_ifa: false,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 32,
        rdf12_freeze_threshold: 0,
        wal_checkpoint_bytes: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
    for round in 0..4u64 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..20u64 {
            tx.insert(&long_quad(round * 20 + i, "drp")).unwrap();
        }
        tx.commit().unwrap();
    }
    assert_eq!(
        ds.debug_nodes().dirty_cold_run_count(),
        4,
        "4 轮微冻结后应恰有 4 个 dirty_cold_runs"
    );
    ds.checkpoint_if_needed(u64::MAX).unwrap();
    assert!(
        ds.checkpoint_count() >= 1,
        "dirty_cold_runs >= MAX_DIRTY_COLD_RUNS 时须触发压力 checkpoint"
    );
    assert_eq!(ds.debug_nodes().dirty_cold_run_count(), 0);
}

#[test]
fn bounded_parallel_checkpoint_writers_1_and_2_parity() {
    for max_w in [1usize, 2usize] {
        let dir = tempfile::tempdir().unwrap();
        let opts = DiskOptions {
            enable_ifa: true,
            checkpoint_max_parallel_writers: max_w,
            ..DiskOptions::default()
        };
        let ds = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
        let mut expected = HashSet::new();
        {
            let mut tx = ds.begin_write().unwrap();
            for i in 0..80u64 {
                let q = long_quad(i, "par");
                tx.insert(&q).unwrap();
                expected.insert(q);
            }
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap();
        drop(ds);

        let reopened = DiskDataset::open_with_options(dir.path(), 192, opts).unwrap();
        assert_eq!(
            reopened
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .collect::<HashSet<_>>(),
            expected
        );
        assert_eq!(
            reopened.debug_ifa_neighbors_out("urn:par:s:0", None).len(),
            1
        );
    }
}

#[test]
fn memory_budget_plan_bounds_legacy_and_disk_options_mapping() {
    for bad in [1usize, 15, 63] {
        assert!(matches!(
            MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
                memory_budget_mb: Some(bad),
                ..Default::default()
            }),
            Err(StorageError::InvalidArgument(_))
        ));
    }

    let legacy = MemoryBudgetPlan::resolve(MemoryBudgetOverrides::default()).unwrap();
    assert_eq!(
        DiskOptions::default().with_memory_budget(&legacy),
        DiskOptions::default()
    );

    for m in [64usize, 256, 640, 1280, 2048, 4096] {
        let p = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(m),
            ..Default::default()
        })
        .unwrap();
        assert!(!p.over_budget);
        assert!(p.reserve_mb + p.allocated_pool_mb <= m);
        let mapped = DiskOptions::default().with_memory_budget(&p);
        assert_eq!(
            mapped.dict_cache_max_bytes,
            p.dict_cache_max_mb * 1024 * 1024
        );
        assert_eq!(mapped.ifa_cache_max_bytes, p.ifa_cache_max_mb * 1024 * 1024);
        assert_eq!(
            mapped.rdf12_cache_max_bytes,
            p.rdf12_cache_max_mb * 1024 * 1024
        );
        assert_eq!(
            mapped.wal_checkpoint_bytes,
            (p.wal_checkpoint_mb as u64) * 1024 * 1024
        );
        assert_eq!(
            mapped.checkpoint_max_parallel_writers,
            p.checkpoint_max_parallel_writers
        );
    }

    let over = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(128),
        global_query_memory_mb: Some(512),
        ..Default::default()
    })
    .unwrap();
    assert!(over.over_budget);
    assert_eq!(over.global_query_memory_mb, 512);
}
