//! Issue `#192` (`RENA-STORE-I192-01`)：Tiered IFA (`IfaBacking::Tiered`)、独立伴生 `RDS v1`、
//! 超级节点外排 `ifa_in` 归并、粘性晋升、MVCC 快照隔离与 `open_readonly` 零写删专项测试。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, WriteTx};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn opts_tiered_ifa() -> DiskOptions {
    DiskOptions {
        enable_ifa: true,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ifa_cache_max_bytes: 256 * 1024,
        ..DiskOptions::default()
    }
}

fn rds_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cold_dense_") && n.ends_with(".rds"))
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

#[test]
fn tiered_ifa_zero_duplicate_ordsets_rds_mount_and_sticky_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    assert!(ds.debug_snapshot().ifa.is_tiered());
    assert_eq!(ds.debug_snapshot().ifa.hot_rec_len(), 0);

    // 写入稀疏主体(10边) + 稠密主体(>50边，64边触发 Edge Page 晋升)
    let mut expected_dense = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..10u64 {
            tx.insert(&triple(
                "urn:ifa:sparse",
                "urn:p:rel",
                &format!("urn:o:s:{i}"),
            ))
            .unwrap();
        }
        for i in 0..64u64 {
            let o = format!("urn:o:d:{i}");
            expected_dense.insert(Term::NamedNode(nn(&o)));
            tx.insert(&triple("urn:ifa:dense", "urn:p:rel", &o))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let snap = ds.debug_snapshot();
    assert!(snap.ifa.is_tiered());
    assert_eq!(
        snap.ifa.hot_rec_len(),
        0,
        "Tiered IFA 不得复制双份 OrdSet<Rec48>"
    );
    assert!(ds.debug_is_edge_page("urn:ifa:dense"));
    assert!(!ds.debug_is_edge_page("urn:ifa:sparse"));

    ds.checkpoint().unwrap();
    assert_eq!(
        rds_files(dir.path()).len(),
        1,
        "checkpoint 须生成 1 个 .rds 文件"
    );

    let ro = DiskDataset::open_readonly(dir.path(), 192).unwrap();
    let ro_dense: HashSet<Term> = ro
        .debug_ifa_neighbors_out("urn:ifa:dense", None)
        .into_iter()
        .collect();
    assert_eq!(ro_dense, expected_dense);
    assert!(ro.debug_is_edge_page("urn:ifa:dense"));
    drop(ro);

    // 删边使出度降至 10(<51)，验证粘性晋升不降级且重开保持一致
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 10..64u64 {
            let o = format!("urn:o:d:{i}");
            expected_dense.remove(&Term::NamedNode(nn(&o)));
            tx.remove(&triple("urn:ifa:dense", "urn:p:rel", &o))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    assert!(
        ds.debug_is_edge_page("urn:ifa:dense"),
        "降度后粘性晋升不回退"
    );
    ds.checkpoint().unwrap();
    drop(ds);

    let reopened = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    assert!(reopened.debug_snapshot().ifa.is_tiered());
    assert!(reopened.debug_is_edge_page("urn:ifa:dense"));
    assert_eq!(reopened.debug_snapshot().ifa.dense_cold_len(), 1);
    let out: HashSet<Term> = reopened
        .debug_ifa_neighbors_out("urn:ifa:dense", None)
        .into_iter()
        .collect();
    assert_eq!(out, expected_dense);
    let in_o0: HashSet<Term> = reopened
        .debug_ifa_neighbors_in("urn:o:d:0", None)
        .into_iter()
        .collect();
    assert_eq!(in_o0, HashSet::from([Term::NamedNode(nn("urn:ifa:dense"))]));
}

#[test]
fn supernode_ifa_in_external_spill_merge_and_zero_run_tmp_leftover() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    let total_edges = 66_000usize;
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..total_edges {
            tx.insert(&triple(
                &format!("urn:hub:src:{i}"),
                "urn:p:in",
                "urn:hub:target",
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    // 确认无任何 .run.tmp 遗留
    for ent in std::fs::read_dir(dir.path()).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".run.tmp"), "发现外排临时文件残留: {name}");
    }

    let reopened = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    let in_neighbors = reopened.debug_ifa_neighbors_in("urn:hub:target", None);
    assert_eq!(in_neighbors.len(), total_edges);
    let uniq: HashSet<Term> = in_neighbors.into_iter().collect();
    assert_eq!(uniq.len(), total_edges);
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .count(),
        total_edges
    );
}

#[test]
fn rds_corruption_fallback_self_heal_and_open_readonly_zero_write() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    let mut expected = HashSet::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..60u64 {
            let o = format!("urn:r:o:{i}");
            expected.insert(Term::NamedNode(nn(&o)));
            tx.insert(&triple("urn:r:dense", "urn:p:rel", &o)).unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    let files = rds_files(dir.path());
    assert_eq!(files.len(), 1);
    let saved_rds = std::fs::read(&files[0]).unwrap();
    {
        let mut raw = saved_rds.clone();
        let last = raw.len() - 1;
        raw[12] ^= 0xFF;
        raw[last] ^= 0x55;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&files[0])
            .unwrap();
        f.write_all(&raw).unwrap();
        f.sync_all().unwrap();
    }

    let snap_before_ro = dir_snapshot(dir.path());
    assert!(
        matches!(
            DiskDataset::open_readonly(dir.path(), 192),
            Err(rena_storage::StorageError::Corruption(_))
        ),
        "v8 下损坏 .rds 时 open_readonly 必须 Fail-Closed 拒绝且零写删"
    );
    assert_eq!(
        dir_snapshot(dir.path()),
        snap_before_ro,
        "open_readonly 遇损坏 .rds 时必须保持零磁盘写删"
    );
    assert!(
        matches!(
            DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()),
            Err(rena_storage::StorageError::Corruption(_))
        ),
        "v8 下损坏 .rds 时 open 必须 Fail-Closed 拒绝"
    );

    std::fs::write(&files[0], &saved_rds).unwrap();
    let rw = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    let got_rw: HashSet<Term> = rw
        .debug_ifa_neighbors_out("urn:r:dense", None)
        .into_iter()
        .collect();
    assert_eq!(got_rw, expected);
    assert!(rw.debug_is_edge_page("urn:r:dense"));
}

#[test]
fn tiered_ifa_mvcc_snapshot_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts_tiered_ifa()).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..5u64 {
            tx.insert(&triple(
                "urn:mvcc:s",
                "urn:p:rel",
                &format!("urn:mvcc:o:{i}"),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let old_snap = ds.debug_snapshot();
    assert!(!old_snap
        .ifa
        .try_is_edge_page(
            ds.debug_nodes()
                .try_lookup(&Term::NamedNode(nn("urn:mvcc:s")))
                .unwrap()
                .unwrap()
        )
        .unwrap());

    {
        let mut tx = ds.begin_write().unwrap();
        for i in 5..64u64 {
            tx.insert(&triple(
                "urn:mvcc:s",
                "urn:p:rel",
                &format!("urn:mvcc:o:{i}"),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let old_out = ds.debug_ifa_neighbors_out_at(&old_snap, "urn:mvcc:s", None);
    assert_eq!(old_out.len(), 5, "旧快照出边邻居集不得受新事务晋升影响");
    let new_out = ds.debug_ifa_neighbors_out("urn:mvcc:s", None);
    assert_eq!(new_out.len(), 64);
}
