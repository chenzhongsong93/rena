//! `#154` Phase 2 TDD 测试：冷热三层归并差分等价性、4 不变式与全链路 fail-closed 错误传播

use rena_rdf::dict::make_term_id;
use rena_storage::cold::format::{read_and_validate_rcic_meta, RcicWriteParams};
use rena_storage::cold::region::{ColdRegion, ColdSegmentHandle};
use rena_storage::cold::view::{ColdSection24, ColdSection32};
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::{ColdReadMode, FrozenGraphRun, FrozenTripleRun};
use rena_storage::index::graph::GraphIndexes;
use rena_storage::index::triple::TripleIndex;
use rena_storage::index::{Rec24, Rec32};
use rena_storage::StorageError;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tempfile::tempdir;

fn tid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn gen_range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }
}

fn build_cold_runs(
    dir: &Path,
    name: &str,
    default_triples: &[(u64, u32, u64)],
    named_quads: &[(u64, u64, u32, u64)],
) -> (FrozenTripleRun, FrozenGraphRun) {
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));

    let mut spo: Vec<Rec24> = default_triples
        .iter()
        .map(|&(s, p, o)| Rec24::new(s, p as u64, o))
        .collect();
    spo.sort_unstable();
    let mut pos: Vec<Rec24> = default_triples
        .iter()
        .map(|&(s, p, o)| Rec24::new(p as u64, o, s))
        .collect();
    pos.sort_unstable();
    let mut osp: Vec<Rec24> = default_triples
        .iter()
        .map(|&(s, p, o)| Rec24::new(o, s, p as u64))
        .collect();
    osp.sort_unstable();

    let mut gspo: Vec<Rec32> = named_quads
        .iter()
        .map(|&(g, s, p, o)| Rec32::new(g, s, p as u64, o))
        .collect();
    gspo.sort_unstable();
    let mut gosp: Vec<Rec32> = named_quads
        .iter()
        .map(|&(g, s, p, o)| Rec32::new(g, o, s, p as u64))
        .collect();
    gosp.sort_unstable();
    let mut gpos: Vec<Rec32> = named_quads
        .iter()
        .map(|&(g, s, p, o)| Rec32::new(g, p as u64, o, s))
        .collect();
    gpos.sort_unstable();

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
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };
    let flen = write_rcic_from_sorted(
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

    let reg = ColdRegion::open(&dst, ColdReadMode::Paged, 4 * 1024 * 1024).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let ctr = Arc::new(AtomicU64::new(0));
    let handle = Arc::new(ColdSegmentHandle::new(dst, reg, flen, false, 0, 1, false));
    let run24 = FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&ctr)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&ctr)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&ctr)),
        cold_len: meta.default_count as usize,
    };
    let run32 = FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection32::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&ctr)),
        gosp: ColdSection32::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&ctr)),
        gpos: ColdSection32::new(Arc::clone(&handle), meta.sections[5], Arc::clone(&ctr)),
        cold_len: meta.named_count as usize,
    };
    (run24, run32)
}

#[test]
fn phase2_triple_index_random_differential_parity_vs_btreeset() {
    let dir = tempdir().unwrap();
    let mut truth: BTreeSet<(u64, u32, u64)> = BTreeSet::new();
    let mut cold_runs = Vec::new();
    for r in 0..3u32 {
        let mut batch = Vec::new();
        for i in 0..160u32 {
            let s = tid(r * 200 + i / 2 + 1);
            let p = (i % 6) + 1;
            let o = tid(10_000 + r * 300 + i);
            truth.insert((s, p, o));
            batch.push((s, p, o));
        }
        let (tr, _) = build_cold_runs(dir.path(), &format!("tr_{r}"), &batch, &[]);
        cold_runs.push(tr);
    }

    let mut ix = TripleIndex::default();
    ix.install_cold_runs(cold_runs);

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for step in 0..300usize {
        let s = tid((rng.gen_range(120) as u32) + 1);
        let p = (rng.gen_range(8) as u32) + 1;
        let o = tid(10_000 + (rng.gen_range(260) as u32));
        if step % 3 != 0 {
            assert_eq!(ix.try_insert(s, p, o).unwrap(), truth.insert((s, p, o)));
        } else {
            assert_eq!(ix.try_remove(s, p, o).unwrap(), truth.remove(&(s, p, o)));
        }
    }

    // Re-insert existing cold & re-insert tombstoned cold
    let sample_first = *truth.iter().next().unwrap();
    assert!(!ix
        .try_insert(sample_first.0, sample_first.1, sample_first.2)
        .unwrap());
    assert!(ix
        .try_remove(sample_first.0, sample_first.1, sample_first.2)
        .unwrap());
    assert!(!ix
        .try_contains(sample_first.0, sample_first.1, sample_first.2)
        .unwrap());
    assert!(ix
        .try_insert(sample_first.0, sample_first.1, sample_first.2)
        .unwrap());
    assert!(ix
        .try_contains(sample_first.0, sample_first.1, sample_first.2)
        .unwrap());

    // Mixed apply_batch (must NOT use 3-thread fast path silently when cold_runs non-empty)
    let mixed_ops = vec![
        (false, sample_first.0, sample_first.1, sample_first.2),
        (true, tid(90_001), 3, tid(99_001)),
        (true, sample_first.0, sample_first.1, sample_first.2),
    ];
    for &(ins, s, p, o) in &mixed_ops {
        if ins {
            truth.insert((s, p, o));
        } else {
            truth.remove(&(s, p, o));
        }
    }
    ix.try_apply_batch(&mixed_ops, false).unwrap();

    assert_eq!(ix.len(), truth.len());

    // Check all 8 patterns + id_scan_cursor parity
    let probe_s = sample_first.0;
    let probe_p = 3u32;
    let probe_o = sample_first.2;
    let patterns = [
        (Some(probe_s), Some(probe_p), Some(probe_o)),
        (Some(probe_s), Some(probe_p), None),
        (Some(probe_s), None, Some(probe_o)),
        (Some(probe_s), None, None),
        (None, Some(probe_p), Some(probe_o)),
        (None, Some(probe_p), None),
        (None, None, Some(probe_o)),
        (None, None, None),
    ];
    for (ps, pp, po) in patterns {
        let mut expected: Vec<(u64, u32, u64)> = truth
            .iter()
            .copied()
            .filter(|&(s, p, o)| {
                ps.is_none_or(|x| x == s) && pp.is_none_or(|x| x == p) && po.is_none_or(|x| x == o)
            })
            .collect();
        expected.sort_unstable();

        let mut got_scan = ix.try_scan(ps, pp, po).unwrap();
        got_scan.sort_unstable();
        assert_eq!(got_scan, expected);

        let mut got_cur: Vec<(u64, u32, u64)> = ix
            .open_id_scan_cursor(ps, pp, po)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        got_cur.sort_unstable();
        assert_eq!(got_cur, expected);
        assert_eq!(ix.try_count(ps, pp, po).unwrap(), expected.len());
    }

    // PredObjectRangeCursor asc & desc
    let ranges = vec![(tid(10_000), tid(10_200)), (tid(10_350), tid(10_999))];
    let mut exp_po: Vec<(u64, u64)> = truth
        .iter()
        .copied()
        .filter(|&(_, p, o)| {
            p == 2
                && ((o >= tid(10_000) && o <= tid(10_200))
                    || (o >= tid(10_350) && o <= tid(10_999)))
        })
        .map(|(s, _, o)| (s, o))
        .collect();
    exp_po.sort_by_key(|&(s, o)| (o, s));
    let asc: Vec<(u64, u64)> = ix
        .open_pred_object_range_cursor(2, ranges.clone(), false)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(asc, exp_po);
    exp_po.reverse();
    let desc: Vec<(u64, u64)> = ix
        .open_pred_object_range_cursor(2, ranges, true)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(desc, exp_po);
}

#[test]
fn phase2_graph_index_random_differential_parity_and_empty_graph_cleanup() {
    let dir = tempdir().unwrap();
    let g1 = tid(9001);
    let g2 = tid(9002);
    let g3 = tid(9003);
    let mut truth: BTreeSet<(u64, u64, u32, u64)> = BTreeSet::new();

    let mut run_a = Vec::new();
    for i in 0..80u32 {
        let q = (g1, tid(i + 1), (i % 4) + 1, tid(5000 + i));
        truth.insert(q);
        run_a.push(q);
    }
    for i in 0..40u32 {
        let q = (g2, tid(100 + i), 1, tid(6000 + i));
        truth.insert(q);
        run_a.push(q);
    }
    let (_, gr1) = build_cold_runs(dir.path(), "gr_a", &[], &run_a);

    let mut gx = GraphIndexes::default();
    let mut g_counts = std::collections::BTreeMap::new();
    for &(g, _, _, _) in &run_a {
        *g_counts.entry(g).or_default() += 1;
    }
    gx.install_cold_runs(vec![gr1], g_counts);

    let mut rng = Rng(0x517c_c1b7_2722_0a95);
    let gs = [g1, g2, g3];
    for i in 0..200 {
        let g = gs[rng.gen_range(3)];
        let s = tid((rng.gen_range(90) as u32) + 1);
        let p = (rng.gen_range(4) as u32) + 1;
        let o = tid(5000 + (rng.gen_range(120) as u32));
        if i % 3 != 0 {
            assert_eq!(
                gx.try_insert(g, s, p, o).unwrap(),
                truth.insert((g, s, p, o))
            );
        } else {
            assert_eq!(
                gx.try_remove(g, s, p, o).unwrap(),
                truth.remove(&(g, s, p, o))
            );
        }
    }

    for &g in &gs {
        let exp: Vec<(u64, u32, u64)> = truth
            .iter()
            .copied()
            .filter(|&(gg, _, _, _)| gg == g)
            .map(|(_, s, p, o)| (s, p, o))
            .collect();
        assert_eq!(gx.try_scan_graph(g, None, None, None).unwrap(), exp);
        assert_eq!(gx.try_count_graph(g, None, None, None).unwrap(), exp.len());
        assert_eq!(gx.graph_nonempty(g), !exp.is_empty());
    }

    // Remove EVERY triple in g2 -> g2 MUST vanish from named_graphs()
    let g2_all: Vec<_> = truth
        .iter()
        .copied()
        .filter(|&(g, _, _, _)| g == g2)
        .collect();
    for (g, s, p, o) in g2_all {
        truth.remove(&(g, s, p, o));
        assert!(gx.try_remove(g, s, p, o).unwrap());
    }
    assert!(!gx.graph_nonempty(g2));
    assert_eq!(gx.try_count_graph(g2, None, None, None).unwrap(), 0);
    assert!(!gx.named_graphs().contains(&g2));
    // Re-insert into g2 -> reappears
    assert!(gx.try_insert(g2, tid(1), 1, tid(2)).unwrap());
    assert!(gx.graph_nonempty(g2));
    assert!(gx.named_graphs().contains(&g2));
}

#[test]
fn phase2_corrupted_cold_block_propagates_fail_closed() {
    let dir = tempdir().unwrap();
    let batch: Vec<(u64, u32, u64)> = (1..=10u32).map(|i| (tid(i), 1, tid(100 + i))).collect();
    let g_batch: Vec<(u64, u64, u32, u64)> = (1..=10u32)
        .map(|i| (tid(500), tid(i), 1, tid(100 + i)))
        .collect();
    let (tr, gr) = build_cold_runs(dir.path(), "corrupt_me", &batch, &g_batch);
    let path = tr.handle.path.clone();
    let corrupt_offsets = [
        tr.spo.desc.data_off as usize,
        tr.pos.desc.data_off as usize,
        tr.osp.desc.data_off as usize,
        gr.gspo.desc.data_off as usize,
        gr.gosp.desc.data_off as usize,
        gr.gpos.desc.data_off as usize,
    ];
    drop(tr);
    drop(gr);

    let mut raw = std::fs::read(&path).unwrap();
    for off in corrupt_offsets {
        raw[off + 2] ^= 0xFF;
    }
    std::fs::write(&path, &raw).unwrap();

    let reg = ColdRegion::open(&path, ColdReadMode::Paged, 1024 * 1024).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let ctr = Arc::new(AtomicU64::new(0));
    let handle = Arc::new(ColdSegmentHandle::new(
        path,
        reg,
        raw.len() as u64,
        false,
        0,
        99,
        false,
    ));
    let tr_bad = FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&ctr)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&ctr)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&ctr)),
        cold_len: meta.default_count as usize,
    };
    let gr_bad = FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection32::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&ctr)),
        gosp: ColdSection32::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&ctr)),
        gpos: ColdSection32::new(Arc::clone(&handle), meta.sections[5], Arc::clone(&ctr)),
        cold_len: meta.named_count as usize,
    };

    let mut ix = TripleIndex::default();
    ix.install_cold_runs(vec![tr_bad]);
    assert!(matches!(
        ix.try_contains(tid(1), 1, tid(101)),
        Err(StorageError::Corruption(_))
    ));
    assert_eq!(ix.try_count(None, None, None).unwrap(), 10);
    assert!(matches!(
        ix.try_count(None, Some(1), None),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        ix.try_count_pred_up_to(1, 5),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        ix.try_has_pred_object_in_range(1, 0, u64::MAX),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        ix.try_scan(None, None, None),
        Err(StorageError::Corruption(_))
    ));
    let scan_res: Result<Vec<_>, _> = ix.open_id_scan_cursor(None, None, None).collect();
    assert!(matches!(scan_res, Err(StorageError::Corruption(_))));
    let range_res: Result<Vec<_>, _> = ix
        .open_pred_object_range_cursor(1, vec![(0, u64::MAX)], false)
        .collect();
    assert!(matches!(range_res, Err(StorageError::Corruption(_))));
    let spo_res: Result<Vec<_>, _> = ix.open_subject_pred_object_cursor(tid(1), 1).collect();
    assert!(matches!(spo_res, Err(StorageError::Corruption(_))));
    let ops_res: Result<Vec<_>, _> = ix.open_object_pred_subject_cursor(1, tid(101)).collect();
    assert!(matches!(ops_res, Err(StorageError::Corruption(_))));
    let pair_res: Result<Vec<_>, _> = ix.open_subject_pred_object_pair_cursor(tid(1)).collect();
    assert!(matches!(pair_res, Err(StorageError::Corruption(_))));

    let mut gx = GraphIndexes::default();
    let mut m = std::collections::BTreeMap::new();
    m.insert(tid(500), 10);
    gx.install_cold_runs(vec![gr_bad], m);
    assert!(matches!(
        gx.try_contains(tid(500), tid(1), 1, tid(101)),
        Err(StorageError::Corruption(_))
    ));
    assert_eq!(gx.try_count_graph(tid(500), None, None, None).unwrap(), 10);
    assert!(matches!(
        gx.try_count_graph(tid(500), None, Some(1), None),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        gx.try_scan_graph(tid(500), None, None, None),
        Err(StorageError::Corruption(_))
    ));
    let g_cur: Result<Vec<_>, _> = gx.open_id_scan_cursor(tid(500), None, None, None).collect();
    assert!(matches!(g_cur, Err(StorageError::Corruption(_))));
}

#[cfg(feature = "generation-gc-foundation")]
#[test]
fn phase2_generation_gc_visit_raw_candidates_propagates_cold_error() {
    let dir = tempdir().unwrap();
    let batch: Vec<(u64, u32, u64)> = vec![(tid(1), 1, tid(10)), (tid(2), 1, tid(20))];
    let (tr, _) = build_cold_runs(dir.path(), "gc_corrupt", &batch, &[]);
    let path = tr.handle.path.clone();
    let data_off = tr.spo.desc.data_off as usize;
    drop(tr);
    let mut raw = std::fs::read(&path).unwrap();
    raw[data_off + 2] ^= 0xFF;
    std::fs::write(&path, &raw).unwrap();

    let reg = ColdRegion::open(&path, ColdReadMode::Paged, 1024 * 1024).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let ctr = Arc::new(AtomicU64::new(0));
    let handle = Arc::new(ColdSegmentHandle::new(
        path,
        reg,
        raw.len() as u64,
        false,
        0,
        100,
        false,
    ));
    let tr_bad = FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&ctr)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&ctr)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&ctr)),
        cold_len: meta.default_count as usize,
    };
    let mut ix = TripleIndex::default();
    ix.install_cold_runs(vec![tr_bad]);
    let res = ix.visit_raw_candidates::<StorageError>(None, None, None, |_, _| Ok(()));
    assert!(matches!(res, Err(StorageError::Corruption(_))));
}
