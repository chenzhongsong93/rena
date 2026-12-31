//! Issue `#211` `ColdBlockCache` 并发缓存、CRC32 Fail-Closed、内存上界、防 ABA 与 `Paged` 预算拆分回归。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::cold::batch_probe::probe_spo_section_with_cache;
use rena_storage::cold::batch_probe::ColdProbeCache24;
use rena_storage::cold::block_cache::ColdBlockCache;
use rena_storage::cold::format::{read_and_validate_rcic_meta, RcicWriteParams, SectionKind};
use rena_storage::cold::region::{ColdRegion, ColdSegmentHandle};
use rena_storage::cold::tiered_graph::{FrozenGraphRun, TieredGraphCore};
use rena_storage::cold::tiered_triple::{FrozenTripleRun, TieredTripleCore};
use rena_storage::cold::view::{ColdSection24, ColdSection32};
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::{split_cold_cache_budget, ColdReadMode, ColdRuntimeCounters};
use rena_storage::index::{Rec24, Rec32};
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::thread;
use tempfile::tempdir;

fn build_rci(
    dir: &Path,
    name: &str,
    default_triples: &[(u64, u32, u64)],
    named_quads: &[(u64, u64, u32, u64)],
) -> std::path::PathBuf {
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let sort24 = |f: fn(&(u64, u32, u64)) -> Rec24| {
        let mut v: Vec<_> = default_triples.iter().map(f).collect();
        v.sort_unstable();
        v
    };
    let (spo, pos, osp) = (
        sort24(|&(s, p, o)| Rec24::new(s, p as u64, o)),
        sort24(|&(s, p, o)| Rec24::new(p as u64, o, s)),
        sort24(|&(s, p, o)| Rec24::new(o, s, p as u64)),
    );
    let sort32 = |f: fn(&(u64, u64, u32, u64)) -> Rec32| {
        let mut v: Vec<_> = named_quads.iter().map(f).collect();
        v.sort_unstable();
        v
    };
    let (gspo, gosp, gpos) = (
        sort32(|&(g, s, p, o)| Rec32::new(g, s, p as u64, o)),
        sort32(|&(g, s, p, o)| Rec32::new(g, o, s, p as u64)),
        sort32(|&(g, s, p, o)| Rec32::new(g, p as u64, o, s)),
    );
    let mut g_counts: HashMap<u64, u64> = HashMap::new();
    for &(g, _, _, _) in named_quads {
        *g_counts.entry(g).or_default() += 1;
    }
    let mut summaries: Vec<(u64, u64)> = g_counts.into_iter().collect();
    summaries.sort_unstable_by_key(|&(g, _)| g);
    let params = RcicWriteParams {
        flags: 0,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 1,
        gspo_pages: 1,
        spo_digest: 1,
        gspo_digest: 2,
    };
    write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        spo.into_iter().map(Ok),
        pos.into_iter().map(Ok),
        osp.into_iter().map(Ok),
        gspo.into_iter().map(Ok),
        gosp.into_iter().map(Ok),
        gpos.into_iter().map(Ok),
    )
    .unwrap();
    dst
}

fn open_runs(
    path: &Path,
    cache: Arc<ColdBlockCache>,
    def_len: usize,
    nam_len: usize,
    retire_on_drop: bool,
) -> (Arc<ColdSegmentHandle>, FrozenTripleRun, FrozenGraphRun) {
    let reg = ColdRegion::open(path, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let flen = std::fs::metadata(path).unwrap().len();
    let handle = Arc::new(
        ColdSegmentHandle::new(path.to_path_buf(), reg, flen, false, 0, 1, retire_on_drop)
            .with_block_cache(cache),
    );
    let ctr = Arc::new(AtomicU64::new(0));
    let tri = FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&ctr)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&ctr)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&ctr)),
        cold_len: def_len,
    };
    let gr = FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection32::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&ctr)),
        gosp: ColdSection32::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&ctr)),
        gpos: ColdSection32::new(Arc::clone(&handle), meta.sections[5], Arc::clone(&ctr)),
        cold_len: nam_len,
    };
    (handle, tri, gr)
}

#[test]
fn t1_crc32_corruption_fails_closed_without_polluting_cache() {
    let dir = tempdir().unwrap();
    let rows: Vec<_> = (1..=300u64).map(|i| (i, 10u32, 1000 + i)).collect();
    let path = build_rci(dir.path(), "corrupt_src", &rows, &[]);
    let mut bad = std::fs::read(&path).unwrap();
    let reg0 = ColdRegion::open(&path, ColdReadMode::InMemory, 0).unwrap();
    let meta0 = read_and_validate_rcic_meta(&reg0).unwrap();
    let off = meta0.sections[SectionKind::Spo as usize].data_off as usize;
    bad[off + 1] ^= 0xFF;
    let bad_path = dir.path().join("corrupt.rci");
    std::fs::write(&bad_path, &bad).unwrap();

    let cache = Arc::new(ColdBlockCache::new(1024 * 1024));
    let (_h, tri, _gr) = open_runs(&bad_path, Arc::clone(&cache), rows.len(), 0, false);
    let mut core = TieredTripleCore::default();
    core.install_cold_runs(vec![tri.clone()]);

    assert!(matches!(
        tri.spo.contains(&Rec24::new(1, 10, 1001)),
        Err(StorageError::Corruption(_))
    ));
    let iter_res: Result<Vec<_>, _> = tri
        .spo
        .iter_range(Rec24::new(0, 0, 0), Rec24::new(999, 999, 9999), false)
        .collect();
    assert!(matches!(iter_res, Err(StorageError::Corruption(_))));
    let mut seen = Vec::new();
    let fe_res = core.try_for_each_object_id(1, 10, |o| seen.push(o));
    assert!(matches!(fe_res, Err(StorageError::Corruption(_))));
    assert!(seen.is_empty());
    assert_eq!(
        cache.resident_bytes(),
        0,
        "corrupt block must not be cached"
    );
    assert_eq!(cache.decode_miss_count(), 0);
}

#[test]
fn t2_bounded_clock_eviction_rec24_and_rec32() {
    let dir = tempdir().unwrap();
    let n = 10_000u64; // ~79 blocks per section
    let def_rows: Vec<_> = (1..=n).map(|i| (i, 7u32, 50_000 + i)).collect();
    let nam_rows: Vec<_> = (1..=n).map(|i| (42u64, i, 9u32, 90_000 + i)).collect();
    let path = build_rci(dir.path(), "evict", &def_rows, &nam_rows);

    let max_bytes = 64 * 1024;
    let cache = Arc::new(ColdBlockCache::new(max_bytes));
    let (_h, tri, gr) = open_runs(
        &path,
        Arc::clone(&cache),
        def_rows.len(),
        nam_rows.len(),
        false,
    );
    let mut tcore = TieredTripleCore::default();
    tcore.install_cold_runs(vec![tri]);
    let mut gcore = TieredGraphCore::default();
    gcore.install_cold_runs(vec![gr], [(42u64, nam_rows.len())].into_iter().collect());

    for i in 1..=n {
        let mut objs = Vec::new();
        tcore
            .try_for_each_object_id(i, 7, |o| objs.push(o))
            .unwrap();
        assert_eq!(objs, vec![50_000 + i]);
        let mut gobjs = Vec::new();
        gcore
            .try_for_each_object_id(42, i, 9, |o| gobjs.push(o))
            .unwrap();
        assert_eq!(gobjs, vec![90_000 + i]);
        assert!(
            cache.resident_bytes() <= max_bytes,
            "resident={} exceeded max={}",
            cache.resident_bytes(),
            max_bytes
        );
    }
    assert!(cache.resident_bytes() > 0);
}

#[test]
fn t3_segment_uid_prevents_aba_and_retired_handle_unlinks_immediately() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("shared.rci");
    let cache = Arc::new(ColdBlockCache::new(1024 * 1024));

    let rows1: Vec<_> = (1..=200u64).map(|i| (i, 1u32, 1000 + i)).collect();
    let built1 = build_rci(dir.path(), "v1", &rows1, &[]);
    std::fs::rename(&built1, &p).unwrap();
    let (h1, tri1, _) = open_runs(&p, Arc::clone(&cache), rows1.len(), 0, true);
    let uid1 = h1.segment_uid;
    assert!(tri1.spo.contains(&Rec24::new(1, 1, 1001)).unwrap());
    assert!(cache.resident_bytes() > 0);

    h1.mark_retired();
    drop(tri1);
    drop(h1);
    assert!(!p.exists(), "cache must not pin retired ColdSegmentHandle");

    let rows2: Vec<_> = (1..=200u64).map(|i| (i, 1u32, 9000 + i)).collect();
    let built2 = build_rci(dir.path(), "v2", &rows2, &[]);
    std::fs::rename(&built2, &p).unwrap();
    let (h2, tri2, _) = open_runs(&p, Arc::clone(&cache), rows2.len(), 0, false);
    assert_ne!(uid1, h2.segment_uid);
    assert!(!tri2.spo.contains(&Rec24::new(1, 1, 1001)).unwrap());
    assert!(tri2.spo.contains(&Rec24::new(1, 1, 9001)).unwrap());
}

#[test]
fn t4_concurrent_reads_and_batch_probe_reuse_decoded_blocks() {
    let dir = tempdir().unwrap();
    let rows: Vec<_> = (1..=2048u64).map(|i| (i, 5u32, 10_000 + i)).collect();
    let path = build_rci(dir.path(), "conc", &rows, &[]);
    let cache = Arc::new(ColdBlockCache::new(4 * 1024 * 1024));
    let (_h, tri, _) = open_runs(&path, Arc::clone(&cache), rows.len(), 0, false);
    let mut tcore = TieredTripleCore::default();
    tcore.install_cold_runs(vec![tri.clone()]);

    let workers = 16usize;
    let rounds = 200usize;
    let handles: Vec<_> = (0..workers)
        .map(|tid| {
            let core = tcore.clone();
            let sec = tri.spo.clone();
            thread::spawn(move || {
                let mut l1 = ColdProbeCache24::new();
                let mut out = Vec::new();
                for r in 0..rounds {
                    let s = ((tid * 13 + r) % 2048) as u64 + 1;
                    let mut vals = Vec::new();
                    core.try_for_each_object_id(s, 5, |o| vals.push(o)).unwrap();
                    assert_eq!(vals, vec![10_000 + s]);
                    probe_spo_section_with_cache(&mut l1, &sec, 5, s, &mut out).unwrap();
                    assert_eq!(out, vec![10_000 + s]);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let total_lookups = (workers * rounds * 2) as u64;
    let misses = cache.decode_miss_count();
    assert!(misses > 0);
    assert!(
        misses < total_lookups / 10,
        "expected shared cache hit reuse: misses={misses}, total_lookups={total_lookups}"
    );
}

#[test]
fn t5_paged_mode_splits_budget_and_preserves_roundtrip() {
    let (reg_p, dec_p) = split_cold_cache_budget(ColdReadMode::Paged, 32 * 1024 * 1024);
    assert_eq!(reg_p + dec_p, 32 * 1024 * 1024);
    assert_eq!(reg_p, 16 * 1024 * 1024);
    let (reg_m, dec_m) = split_cold_cache_budget(ColdReadMode::Mmap, 32 * 1024 * 1024);
    assert_eq!(reg_m, 32 * 1024 * 1024);
    assert_eq!(dec_m, 32 * 1024 * 1024);

    let dir = tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 2 * 1024 * 1024,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 21105, opts).unwrap();
    let mut tx = ds.begin_write().unwrap();
    let g = NamedNode::new("urn:g:paged");
    let p = NamedNode::new("urn:p:v");
    for i in 0..300u64 {
        tx.insert(&Quad {
            g: Some(g.clone()),
            s: Term::NamedNode(NamedNode::new(format!("urn:s:{i}"))),
            p: p.clone(),
            o: Term::NamedNode(NamedNode::new(format!("urn:o:{i}"))),
        })
        .unwrap();
    }
    tx.commit().unwrap();
    ds.checkpoint().unwrap();

    let snap = ds.default_graph().unwrap();
    assert_eq!(snap.count_all_triples(), Some(300));
    let stats = ds.cold_memory_stats();
    assert!(stats.cold_tier_enabled);
    assert_eq!(stats.active_read_mode, ColdReadMode::Paged);
    let _ = ColdRuntimeCounters::with_cache_bytes(0);
}
