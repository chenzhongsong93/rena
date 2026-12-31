//! Issue `#194` Stage 2 TDD：`v8` 统一压缩 LSM 全生命周期、增量多 Run / RCDL / 自动归并、
//! `FullCompact` / `DatasetRegistry::compact()`、`cold_tier_enabled = false`、
//! `enable_ifa` 升级流式重算与 RW/只读孤儿文件隔离测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::registry::DatasetRegistry;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, WriteTx};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn named_quad(g: &str, s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: Some(nn(g)),
        s: Term::NamedNode(nn(s)),
        p: nn(p),
        o: Term::NamedNode(nn(o)),
    }
}

fn list_file_names(dir: &Path) -> HashSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for ent in std::fs::read_dir(dir).unwrap().flatten() {
        let p = ent.path();
        if p.is_file() {
            let mut buf = Vec::new();
            std::fs::File::open(&p)
                .unwrap()
                .read_to_end(&mut buf)
                .unwrap();
            out.insert(ent.file_name().to_string_lossy().into_owned(), buf);
        }
    }
    out
}

fn all_quads(ds: &DiskDataset) -> HashSet<Quad> {
    ds.default_graph()
        .unwrap()
        .physical_quads(usize::MAX)
        .unwrap()
        .into_iter()
        .collect()
}

fn opts_v8_cold(cold_freeze_threshold: usize) -> DiskOptions {
    DiskOptions {
        enable_ifa: true,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        cold_cache_max_bytes: 512 * 1024,
        ..DiskOptions::default()
    }
}

#[test]
fn v8_fresh_and_checkpoint_have_zero_retired_files() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 194).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&triple("urn:s:1", "urn:p:1", "urn:o:1")).unwrap();
        tx.insert(&named_quad("urn:g:1", "urn:s:2", "urn:p:2", "urn:o:2"))
            .unwrap();
        let tt = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(nn("urn:s:1")),
            nn("urn:p:1"),
            Term::Literal(Literal {
                lexical: "long-literal-payload-for-rst8-frame".repeat(2),
                datatype: None,
                lang: None,
                dir: None,
            }),
        )));
        tx.insert(&Quad::triple(
            Term::NamedNode(nn("urn:r:1")),
            nn("urn:p:reifies"),
            tt,
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let stats = ds.v8_storage_stats().unwrap();
    assert_eq!(stats.storage_format, 8);
    assert_eq!(stats.nodes_version, 2);
    assert_eq!(stats.nodes_record_bytes, 27);
    assert_eq!(stats.cold_ix_default_runs, 1);
    assert_eq!(stats.cold_ix_named_runs, 1);
    assert!(stats.total_disk_bytes > 0);
    drop(ds);

    let files = list_file_names(dir.path());
    let retired = [
        "spo.dat",
        "pos.dat",
        "osp.dat",
        "gspo.dat",
        "gosp.dat",
        "ifa_out.dat",
        "ifa_in.dat",
        "edge_page.dat",
        "vertex_offset.dat",
        "ckpt.intent",
        "ckpt.intent.tmp",
        "graphs.dat",
    ];
    for r in retired {
        assert!(!files.contains(r), "v8 目录禁止出现退役/旧文件 {r}");
    }
    assert!(files.contains("superblock.dat"));
    assert!(files.contains("nodes.dat"));
    assert!(files.contains("str_store.dat"));
    assert!(files.contains("tt.dat"));
    assert!(files.contains("rix.dat"));
    assert!(files.contains("wal.log"));
    assert!(files
        .iter()
        .any(|n| n.starts_with("manifest_c") && n.ends_with(".rmf")));
    assert!(files
        .iter()
        .any(|n| n.starts_with("graphs_c") && n.ends_with(".dat")));
    assert!(files
        .iter()
        .any(|n| n.starts_with("cold_ix_c") && n.ends_with(".rci")));
    assert!(files
        .iter()
        .any(|n| n.starts_with("cold_dict_c") && n.ends_with(".rdi")));
}

#[test]
fn v8_incremental_multirun_cold_del_and_tomb_auto_compact() {
    let dir = tempfile::tempdir().unwrap();
    let opts = opts_v8_cold(200);
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    let mut expected = HashSet::new();

    // Round 1: write 100 default + 20 named triples -> 1 cold run each
    let mut round1_quads = Vec::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..100u32 {
            let q = triple(
                &format!("urn:s:{i:03}"),
                "urn:p:val",
                &format!("urn:o:{i:03}"),
            );
            expected.insert(q.clone());
            round1_quads.push(q.clone());
            tx.insert(&q).unwrap();
        }
        for i in 0..20u32 {
            let q = named_quad(
                "urn:g:alpha",
                &format!("urn:ns:{i:03}"),
                "urn:p:g",
                &format!("urn:no:{i:03}"),
            );
            expected.insert(q.clone());
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let s1 = ds.v8_storage_stats().unwrap();
    assert_eq!(s1.cold_ix_default_runs, 1);
    assert_eq!(s1.cold_ix_named_runs, 1);

    // Round 2: insert 40 more + delete 5 from Round 1 -> Incremental creates 2 runs + RCDL v1
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 100..140u32 {
            let q = triple(
                &format!("urn:s:{i:03}"),
                "urn:p:val",
                &format!("urn:o:{i:03}"),
            );
            expected.insert(q.clone());
            tx.insert(&q).unwrap();
        }
        for q in &round1_quads[0..5] {
            assert!(tx.remove(q).unwrap());
            expected.remove(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let s2 = ds.v8_storage_stats().unwrap();
    assert_eq!(s2.cold_ix_default_runs, 2);
    assert_eq!(s2.cold_del_count, 5);
    assert!(
        list_file_names(dir.path())
            .iter()
            .any(|n| n.starts_with("cold_del_c") && n.ends_with(".rcd")),
        "增量删除应落盘 RCDL v1 段"
    );
    drop(ds);

    // Reopen must reflect deletions accurately from kept runs + RCDL v1
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    assert_eq!(all_quads(&ds), expected);
    for q in &round1_quads[0..5] {
        assert!(!all_quads(&ds).contains(q));
    }

    // Round 3: delete >= 50 (threshold=200 => eff_thr/4 = 50) to trigger tomb_limit auto-compact (split=0)
    {
        let mut tx = ds.begin_write().unwrap();
        for q in &round1_quads[5..65] {
            assert!(tx.remove(q).unwrap());
            expected.remove(q);
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let s3 = ds.v8_storage_stats().unwrap();
    assert!(s3.cold_ix_default_runs <= 1, "墓碑超限应触发全归并收敛");
    assert_eq!(s3.cold_del_count, 0, "全归并后不得残留 cold_del 墓碑");
    assert!(
        !list_file_names(dir.path())
            .iter()
            .any(|n| n.starts_with("cold_del_c") && n.ends_with(".rcd")),
        "全归并后不应存在孤立 .rcd 段"
    );
    drop(ds);

    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    assert_eq!(all_quads(&ds), expected);
}

#[test]
fn v8_full_compact_and_dataset_registry_compact_hint() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts_v8_cold(10_000)).unwrap();
    let mut expected = HashSet::new();

    for round in 0..3u32 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30u32 {
            let q = triple(
                &format!("urn:r{round}:s:{i:03}"),
                "urn:p:rel",
                &format!("urn:r{round}:o:{i:03}"),
            );
            expected.insert(q.clone());
            tx.insert(&q).unwrap();
        }
        if round > 0 {
            let doomed = triple(
                &format!("urn:r{}:s:000", round - 1),
                "urn:p:rel",
                &format!("urn:r{}:o:000", round - 1),
            );
            tx.remove(&doomed).unwrap();
            expected.remove(&doomed);
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let before = ds.v8_storage_stats().unwrap();
    assert_eq!(before.cold_ix_default_runs, 3);
    assert!(before.cold_del_count > 0);
    drop(ds);

    // Register into DatasetRegistry and invoke compact() -> exercises Dataset::compact_hint()
    let ds_arc =
        Arc::new(DiskDataset::open_with_options(dir.path(), 194, opts_v8_cold(10_000)).unwrap());
    let mut map = HashMap::new();
    map.insert("primary".to_string(), Arc::clone(&ds_arc));
    let reg = DatasetRegistry::new(map, "primary", Some("disk-v8".into()));
    reg.compact("primary").unwrap();

    let after = ds_arc.v8_storage_stats().unwrap();
    assert!(after.cold_ix_default_runs <= 1);
    assert!(after.cold_dict_runs <= 1);
    assert_eq!(after.cold_del_count, 0);
    drop(reg);
    drop(ds_arc);

    let ds2 = DiskDataset::open_with_options(dir.path(), 194, opts_v8_cold(10_000)).unwrap();
    assert_eq!(all_quads(&ds2), expected);
    ds2.compact().unwrap();
    assert_eq!(ds2.v8_storage_stats().unwrap().cold_del_count, 0);
    assert_eq!(all_quads(&ds2), expected);
}

#[test]
fn v8_cold_tier_disabled_durable_reopen_and_zero_cold_region() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        enable_ifa: true,
        cold_tier_enabled: false,
        cold_read_mode: ColdReadMode::Paged,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    let mut expected = HashSet::new();

    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..60u32 {
            let q = triple(
                "urn:dense:coldoff",
                "urn:p:edge",
                &format!("urn:obj:{i:03}"),
            );
            expected.insert(q.clone());
            tx.insert(&q).unwrap();
        }
        let gq = named_quad("urn:g:off", "urn:gs:1", "urn:gp:1", "urn:go:1");
        expected.insert(gq.clone());
        tx.insert(&gq).unwrap();
        let tt = Quad::triple(
            Term::NamedNode(nn("urn:reif:off")),
            nn("urn:p:reifies"),
            Term::Triple(Arc::new(TripleTerm::new(
                Term::NamedNode(nn("urn:dense:coldoff")),
                nn("urn:p:edge"),
                Term::Literal(Literal {
                    lexical: "cold-tier-disabled-long-string-".repeat(3),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))),
        );
        expected.insert(tt.clone());
        tx.insert(&tt).unwrap();
        tx.commit().unwrap();
    }
    // Checkpoint twice to verify 2nd+ checkpoint captures all hot dictionary & index entries cleanly
    ds.checkpoint().unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        let q2 = triple("urn:second:ckpt", "urn:p:rel", "urn:second:obj");
        expected.insert(q2.clone());
        tx.insert(&q2).unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    assert_eq!(ds.v8_storage_stats().unwrap().cold_ix_default_runs, 0);
    drop(ds);

    // Reopen RW & readonly with cold_tier_enabled=false: 0 cold runs mounted, full hot parity
    let ds_rw = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();
    let s_rw = ds_rw.v8_storage_stats().unwrap();
    assert_eq!(s_rw.cold_ix_default_runs, 0);
    assert_eq!(s_rw.cold_ix_named_runs, 0);
    assert_eq!(s_rw.cold_dict_runs, 0);
    assert_eq!(all_quads(&ds_rw), expected);
    drop(ds_rw);

    let ds_ro = DiskDataset::open_readonly_with_options(dir.path(), 194, opts).unwrap();
    assert_eq!(ds_ro.v8_storage_stats().unwrap().cold_ix_default_runs, 0);
    assert_eq!(all_quads(&ds_ro), expected);
}

#[test]
fn v8_enable_ifa_upgrade_streaming_rebuild_rw_and_readonly_zero_write() {
    let dir = tempfile::tempdir().unwrap();
    let opts_off = DiskOptions {
        enable_ifa: false,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let mut expected_dense = HashSet::new();
    {
        let ds = DiskDataset::open_with_options(dir.path(), 194, opts_off).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..10u32 {
            tx.insert(&triple(
                "urn:ifa:sparse",
                "urn:p:rel",
                &format!("urn:os:{i}"),
            ))
            .unwrap();
        }
        for i in 0..64u32 {
            let o = format!("urn:od:{i}");
            expected_dense.insert(Term::NamedNode(nn(&o)));
            tx.insert(&triple("urn:ifa:dense", "urn:p:rel", &o))
                .unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
        assert_eq!(ds.v8_storage_stats().unwrap().cold_dense_count, 0);
    }

    // Read-only reopen with enable_ifa=true must NOT write any files while promoting >=51 subject in memory
    let before_ro = dir_snapshot(dir.path());
    let opts_on = opts_v8_cold(0);
    {
        let ds_ro = DiskDataset::open_readonly_with_options(dir.path(), 194, opts_on).unwrap();
        let got: HashSet<Term> = ds_ro
            .default_graph()
            .unwrap()
            .quads(
                Some(&Term::NamedNode(nn("urn:ifa:dense"))),
                Some(&nn("urn:p:rel")),
                None,
            )
            .map(|q| q.o)
            .collect();
        assert_eq!(got, expected_dense);
        assert!(ds_ro.debug_is_edge_page("urn:ifa:dense"));
        assert!(!ds_ro.debug_is_edge_page("urn:ifa:sparse"));
    }
    let after_ro = dir_snapshot(dir.path());
    assert_eq!(before_ro, after_ro, "open_readonly 升级 IFA 不得写盘");

    // RW reopen with enable_ifa=true persists .rds via DenseSubjectsFromSpoIter, no vertex_offset.dat
    let ds_rw = DiskDataset::open_with_options(dir.path(), 194, opts_on).unwrap();
    assert!(ds_rw.debug_is_edge_page("urn:ifa:dense"));
    assert_eq!(ds_rw.v8_storage_stats().unwrap().cold_dense_count, 1);
    assert!(!dir.path().join("vertex_offset.dat").exists());
    ds_rw.checkpoint().unwrap();
    assert_eq!(ds_rw.v8_storage_stats().unwrap().cold_dense_count, 1);
    assert!(!dir.path().join("vertex_offset.dat").exists());
    drop(ds_rw);

    let ds_final = DiskDataset::open_with_options(dir.path(), 194, opts_on).unwrap();
    assert_eq!(ds_final.v8_storage_stats().unwrap().cold_dense_count, 1);
}

#[test]
fn v8_rw_orphan_cleanup_vs_readonly_zero_write() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 194).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&triple("urn:s:o", "urn:p:o", "urn:o:o")).unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }

    let orphans = [
        "stale.tmp",
        "cold_ix_e999.rci",
        "cold_ix_c999_999.rci",
        "manifest_c0_0.rmf",
        "graphs_c0.dat",
    ];
    for name in orphans {
        std::fs::write(dir.path().join(name), b"orphan-garbage").unwrap();
    }

    // Readonly leaves every orphan byte untouched
    let snap_before = dir_snapshot(dir.path());
    {
        let _ro = DiskDataset::open_readonly(dir.path(), 194).unwrap();
    }
    let snap_after = dir_snapshot(dir.path());
    assert_eq!(
        snap_before, snap_after,
        "open_readonly 严禁清理或改写孤儿文件"
    );

    // RW reopen removes all unreferenced orphans while preserving data
    let ds = DiskDataset::open(dir.path(), 194).unwrap();
    let names = list_file_names(dir.path());
    for name in orphans {
        assert!(!names.contains(name), "RW open 应清理孤儿文件 {name}");
    }
    assert_eq!(all_quads(&ds).len(), 1);
}
