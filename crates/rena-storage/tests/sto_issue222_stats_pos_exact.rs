//! Issue `#222`：`DiskDataset` 冷层统计与 `MemoryDataset` 一致性及 `.rci` CRC 损坏 Fail-Closed 集成测试。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{
    ColdReadMode, Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, WriteTx,
};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn find_rci_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                find_rci_files(&p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rci") {
                out.push(p);
            }
        }
    }
}

#[test]
fn sto_222_cold_raw_stats_parity_and_empty_named_graph_skipped() {
    let dir = tempdir().unwrap();
    let mem = MemoryDataset::new(22211);
    let disk = DiskDataset::open_with_options(
        dir.path(),
        22211,
        DiskOptions {
            enable_ifa: false,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            ..DiskOptions::default()
        },
    )
    .unwrap();

    let p_common = nn("https://ex.dev/i222/common");
    let p_rare = nn("https://ex.dev/i222/rare");
    let g_active = nn("https://ex.dev/i222/g_active");
    let g_empty = nn("https://ex.dev/i222/g_empty");

    {
        let mut m = mem.begin_write().unwrap();
        let mut d = disk.begin_write().unwrap();
        for i in 0..3_000u64 {
            let s = iri(&format!("https://ex.dev/i222/s/{i:05}"));
            let q = Quad::triple(
                s,
                p_common.clone(),
                iri(&format!("https://ex.dev/i222/o/{}", i % 50)),
            );
            m.insert(&q).unwrap();
            d.insert(&q).unwrap();
        }
        for i in 0..17u64 {
            let s = iri(&format!("https://ex.dev/i222/rare_s/{i}"));
            let q = Quad::triple(
                s,
                p_rare.clone(),
                iri(&format!("https://ex.dev/i222/rare_o/{}", i % 5)),
            );
            m.insert(&q).unwrap();
            d.insert(&q).unwrap();
        }
        for i in 0..40u64 {
            let q = Quad {
                g: Some(g_active.clone()),
                s: iri(&format!("https://ex.dev/i222/gs/{i}")),
                p: p_rare.clone(),
                o: iri(&format!("https://ex.dev/i222/go/{}", i % 8)),
            };
            m.insert(&q).unwrap();
            d.insert(&q).unwrap();
        }
        let tomb = Quad {
            g: Some(g_empty.clone()),
            s: iri("https://ex.dev/i222/gs_del"),
            p: p_common.clone(),
            o: iri("https://ex.dev/i222/go_del"),
        };
        m.insert(&tomb).unwrap();
        d.insert(&tomb).unwrap();
        m.commit().unwrap();
        d.commit().unwrap();
    }
    disk.checkpoint().unwrap();
    {
        let mut m = mem.begin_write().unwrap();
        let mut d = disk.begin_write().unwrap();
        let tomb = Quad {
            g: Some(g_empty.clone()),
            s: iri("https://ex.dev/i222/gs_del"),
            p: p_common.clone(),
            o: iri("https://ex.dev/i222/go_del"),
        };
        m.remove(&tomb).unwrap();
        d.remove(&tomb).unwrap();
        m.commit().unwrap();
        d.commit().unwrap();
    }

    let ms = mem.default_graph().unwrap().raw_stats().unwrap();
    let ds = disk.default_graph().unwrap().raw_stats().unwrap();
    assert_eq!(
        ds.default_graph.per_predicate,
        ms.default_graph.per_predicate
    );
    assert_eq!(ds.default_graph.pair_count, ms.default_graph.pair_count);
    let da = ds.named.get("https://ex.dev/i222/g_active").unwrap();
    let ma = ms.named.get("https://ex.dev/i222/g_active").unwrap();
    assert_eq!(da.per_predicate, ma.per_predicate);
    assert_eq!(da.pair_count, ma.pair_count);
    assert!(
        !ds.named.contains_key("https://ex.dev/i222/g_empty"),
        "empty named graph must not appear in raw_stats"
    );
}

#[test]
fn sto_222_cold_block_crc_corruption_fails_closed() {
    let dir = tempdir().unwrap();
    let disk = DiskDataset::open_with_options(
        dir.path(),
        22212,
        DiskOptions {
            enable_ifa: false,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    {
        let mut tx = disk.begin_write().unwrap();
        let p = nn("https://ex.dev/i222/p");
        for i in 0..2_000u64 {
            tx.insert(&Quad::triple(
                iri(&format!("https://ex.dev/i222/s/{i:05}")),
                p.clone(),
                iri(&format!("https://ex.dev/i222/o/{}", i % 10)),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    disk.checkpoint().unwrap();
    drop(disk);

    let mut rci_files = Vec::new();
    find_rci_files(dir.path(), &mut rci_files);
    assert!(!rci_files.is_empty(), "expected at least one .rci segment");
    let target = &rci_files[0];
    let mut bytes = fs::read(target).unwrap();
    let flip_idx = bytes.len() / 2;
    bytes[flip_idx] ^= 0xFF;
    fs::write(target, &bytes).unwrap();

    // 重新打开或冷读校验必须 Fail-Closed 报错，不得静默返回损坏统计。
    let reopened = DiskDataset::open_with_options(
        dir.path(),
        22212,
        DiskOptions {
            enable_ifa: false,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            ..DiskOptions::default()
        },
    );
    match reopened {
        Err(_) => {}
        Ok(ds) => {
            let g = ds.default_graph().unwrap();
            assert!(
                g.raw_stats().is_none(),
                "corrupted .rci must fail closed during open or raw_stats"
            );
            assert!(
                g.take_scan_error().is_some(),
                "corrupted .rci must record StorageError on scan_error"
            );
        }
    }
}
