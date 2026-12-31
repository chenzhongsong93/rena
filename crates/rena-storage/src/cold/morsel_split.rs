//! `#155` 冷热区间 Morsel 切分（冷目录单调/非零强校验 + 纯热包络自适应二分 + `BatchRangeCursor`）

use crate::cold::cursors::IdScanKind;
use crate::cold::merge::TieredRangeIter;
use crate::cold::tiered_graph::{FrozenGraphRun, TieredGraphCore};
use crate::cold::tiered_triple::TieredTripleCore;
use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::dataset::{IdScanMorsel, MorselCursor, MORSEL_BATCH_CAP};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet, DEFAULT_GRAPH};

const HOT_SPLIT_MIN_ROWS: usize = 4096;
const MAX_HOT_PROBES: usize = 16;
const MAX_COLD_FULL_DIR_SCAN: u64 = 128;

/// `[u64; 4]` 前驱键（256-bit 大端字序减 1），`[0,0,0,0]` 无前驱返回 `None`。
#[inline]
pub(crate) fn pred_key_k4(mut k: [u64; 4]) -> Option<[u64; 4]> {
    for idx in (0..4).rev() {
        if k[idx] > 0 {
            k[idx] -= 1;
            return Some(k);
        }
        k[idx] = u64::MAX;
    }
    None
}

/// 256-bit `[u64; 4]` 区间中点 `a + ((b - a) >> 1)`（要求 `a <= b`，零溢出）。
fn midpoint_k4(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let (mut diff, mut borrow) = ([0u64; 4], 0u64);
    for i in (0..4).rev() {
        let (d1, b1) = b[i].overflowing_sub(a[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        diff[i] = d2;
        borrow = u64::from(b1 || b2);
    }
    let mut carry = 0u64;
    for limb in &mut diff {
        let next_carry = *limb & 1;
        *limb = (*limb >> 1) | (carry << 63);
        carry = next_carry;
    }
    let (mut out, mut c) = ([0u64; 4], 0u64);
    for i in (0..4).rev() {
        let (s1, o1) = a[i].overflowing_add(diff[i]);
        let (s2, o2) = s1.overflowing_add(c);
        out[i] = s2;
        c = u64::from(o1 || o2);
    }
    out
}

fn diff_leading_pair(a: [u64; 4], b: [u64; 4]) -> u128 {
    for i in 0..4 {
        if b[i] > a[i] {
            return ((b[i] - a[i]) as u128) << ((3 - i) * 16);
        }
    }
    0
}

fn build_morsels_from_pivots(
    g_id: u64,
    kind: IdScanKind,
    lo_k: [u64; 4],
    hi_k: [u64; 4],
    pivots: Vec<[u64; 4]>,
) -> Vec<IdScanMorsel> {
    if pivots.is_empty() {
        return vec![IdScanMorsel {
            g_id,
            kind: kind as u8,
            lo: lo_k,
            hi: hi_k,
        }];
    }
    let mut out = Vec::with_capacity(pivots.len() + 1);
    let mut cur_lo = lo_k;
    for p in pivots {
        if let Some(prev_hi) = pred_key_k4(p) {
            if prev_hi >= cur_lo && p <= hi_k {
                out.push(IdScanMorsel {
                    g_id,
                    kind: kind as u8,
                    lo: cur_lo,
                    hi: prev_hi,
                });
                cur_lo = p;
            }
        }
    }
    if cur_lo <= hi_k {
        out.push(IdScanMorsel {
            g_id,
            kind: kind as u8,
            lo: cur_lo,
            hi: hi_k,
        });
    }
    out
}

/// 读取冷段目录边界并校验严格单调与非全零（防目录篡改丢行/错序）。
fn sample_and_validate_cold<K: ColdRecordKey>(
    sec: &ColdSection<K>,
    b_start: u64,
    b_end: u64,
    lo_k: [u64; 4],
    hi_k: [u64; 4],
    target_morsels: usize,
) -> Result<Vec<[u64; 4]>, StorageError> {
    let start_meta = sec.dir_entry(b_start)?;
    if b_start > 0 && start_meta.first_key == [0u64; 4] {
        return Err(StorageError::Corruption(
            "rcic dir zero boundary pivot".into(),
        ));
    }
    let avail = b_end - b_start;
    let mut prev = lo_k.max(start_meta.first_key);
    let mut pivots = Vec::new();
    let want_pivots = target_morsels.saturating_sub(1).clamp(1, 31);
    let step = (avail / (want_pivots as u64 + 1)).max(1);
    let mut check_push = |blk: u64, push: bool| -> Result<(), StorageError> {
        let ent = sec.dir_entry(blk)?;
        if ent.first_key == [0u64; 4] || ent.first_key <= prev || ent.first_key > hi_k {
            return Err(StorageError::Corruption(
                "rcic dir non-monotonic or zero first_key in morsel split".into(),
            ));
        }
        prev = ent.first_key;
        if push && pivots.len() < want_pivots {
            pivots.push(ent.first_key);
        }
        Ok(())
    };
    if avail <= MAX_COLD_FULL_DIR_SCAN {
        for blk in (b_start + 1)..=b_end {
            check_push(blk, (blk - b_start).is_multiple_of(step))?;
        }
    } else {
        for idx in 1..=want_pivots {
            let blk = b_start + (idx as u64 * avail) / (want_pivots as u64 + 1);
            if blk > b_start && blk <= b_end {
                check_push(blk, true)?;
            }
        }
    }
    Ok(pivots)
}

/// 纯热大树：先收缩真实 `min/max` 非空包络，再按最大键值跨度自适应二分（<= 16 次 `O(log N)`）。
fn split_hot_adaptive<K: ColdRecordKey>(
    hot_ins: &RecSet<K>,
    lo: K,
    hi: K,
    target_morsels: usize,
) -> Vec<[u64; 4]> {
    let want_chunks = target_morsels.clamp(2, 16);
    let (Some(&min_k), Some(&max_k)) = (
        hot_ins.range(lo..=hi).next(),
        hot_ins.range(lo..=hi).next_back(),
    ) else {
        return Vec::new();
    };
    if min_k >= max_k {
        return Vec::new();
    }
    let mut intervals: Vec<(K, K)> = vec![(min_k, max_k)];
    let mut pivots: Vec<[u64; 4]> = Vec::new();
    let mut probes = 0usize;
    while intervals.len() < want_chunks && probes < MAX_HOT_PROBES {
        let Some((best_pos, _)) = intervals
            .iter()
            .enumerate()
            .filter(|(_, (a, b))| a < b)
            .max_by_key(|(_, (a, b))| diff_leading_pair(a.to_k4(), b.to_k4()))
        else {
            break;
        };
        let (a, b) = intervals.remove(best_pos);
        let mid_k = K::from_k4(midpoint_k4(a.to_k4(), b.to_k4()));
        probes += 1;
        if let Some(p) = hot_ins
            .range(mid_k..=b)
            .next()
            .copied()
            .filter(|&p| p > a && p <= b)
        {
            pivots.push(p.to_k4());
            if let Some(pred_p) = pred_key_k4(p.to_k4()) {
                if let Some(&lh) = hot_ins
                    .range(a..=K::from_k4(pred_p))
                    .next_back()
                    .filter(|&&lh| a <= lh)
                {
                    intervals.push((a, lh));
                }
            }
            if p < b {
                intervals.push((p, b));
            }
            continue;
        }
        if let Some(p) = hot_ins
            .range((std::ops::Bound::Excluded(a), std::ops::Bound::Included(b)))
            .next()
            .copied()
            .filter(|&p| p < b)
        {
            pivots.push(p.to_k4());
            intervals.push((p, b));
        }
    }
    pivots.sort_unstable();
    pivots.dedup();
    pivots
}

fn split_tiered_range<K: ColdRecordKey>(
    cold_secs: &[ColdSection<K>],
    cold_total_len: usize,
    hot_ins: &RecSet<K>,
    g_id: u64,
    kind: IdScanKind,
    (lo, hi): (K, K),
    target_morsels: usize,
) -> Result<Vec<IdScanMorsel>, StorageError> {
    if lo > hi {
        return Ok(Vec::new());
    }
    let (lo_k, hi_k) = (lo.to_k4(), hi.to_k4());
    if target_morsels <= 1 {
        return Ok(vec![IdScanMorsel {
            g_id,
            kind: kind as u8,
            lo: lo_k,
            hi: hi_k,
        }]);
    }
    let (mut runs, mut total_cold_blocks) = (Vec::new(), 0u64);
    for (idx, sec) in cold_secs.iter().enumerate() {
        if sec.desc.record_count == 0 || hi_k < sec.desc.min_key || lo_k > sec.desc.max_key {
            continue;
        }
        let (b_start, b_end) = (sec.find_block_le(lo_k)?, sec.find_block_le(hi_k)?);
        if b_end < b_start {
            return Err(StorageError::Corruption(
                "rcic non-monotonic block dir".into(),
            ));
        }
        total_cold_blocks = total_cold_blocks.saturating_add(b_end - b_start + 1);
        runs.push((idx, b_start, b_end));
    }
    if runs.len() == 1 && hot_ins.len() < HOT_SPLIT_MIN_ROWS {
        let (idx, b_start, b_end) = runs[0];
        let pivots = if b_end > b_start {
            sample_and_validate_cold(&cold_secs[idx], b_start, b_end, lo_k, hi_k, target_morsels)?
        } else {
            Vec::new()
        };
        return Ok(build_morsels_from_pivots(g_id, kind, lo_k, hi_k, pivots));
    }
    let want_chunks = target_morsels.clamp(2, 32);
    let hot_min = (hot_ins.len() >= HOT_SPLIT_MIN_ROWS)
        .then(|| hot_ins.range(lo..=hi).next().copied())
        .flatten();
    let hot_blocks: u64 = if hot_min.is_none() {
        0
    } else if total_cold_blocks == 0 {
        want_chunks as u64
    } else {
        ((total_cold_blocks as u128 * hot_ins.len() as u128) / cold_total_len.max(1) as u128).max(1)
            as u64
    };
    let total_weight = (total_cold_blocks + hot_blocks).max(1) as u128;
    let mut pivots: Vec<[u64; 4]> = Vec::new();
    for &(idx, b_start, b_end) in &runs {
        let sec = &cold_secs[idx];
        let start_meta = sec.dir_entry(b_start)?;
        if b_start > 0 && start_meta.first_key == [0u64; 4] {
            return Err(StorageError::Corruption(
                "rcic dir zero boundary pivot".into(),
            ));
        }
        if start_meta.first_key > lo_k && start_meta.first_key <= hi_k {
            pivots.push(start_meta.first_key);
        }
        if b_end > b_start {
            let r_target = (((b_end - b_start + 1) as u128 * want_chunks as u128) / total_weight)
                .clamp(2, want_chunks as u128) as usize;
            pivots.extend(sample_and_validate_cold(
                sec, b_start, b_end, lo_k, hi_k, r_target,
            )?);
        }
    }
    if let Some(hmin) = hot_min {
        let hmin_k = hmin.to_k4();
        if hmin_k > lo_k && hmin_k <= hi_k {
            pivots.push(hmin_k);
        }
        let h_target =
            ((hot_blocks as u128 * want_chunks as u128) / total_weight).clamp(2, 16) as usize;
        pivots.extend(split_hot_adaptive(hot_ins, lo, hi, h_target));
    }
    pivots.sort_unstable();
    pivots.dedup();
    let max_pivots = target_morsels.saturating_sub(1);
    if pivots.len() > max_pivots {
        pivots = (1..=max_pivots)
            .map(|i| pivots[i * pivots.len() / (max_pivots + 1)])
            .collect();
    }
    Ok(build_morsels_from_pivots(g_id, kind, lo_k, hi_k, pivots))
}

fn triple_scan_bounds(
    s: Option<u64>,
    p: Option<u32>,
    o: Option<u64>,
) -> (IdScanKind, [u64; 4], [u64; 4]) {
    match (s, p, o) {
        (Some(s), Some(p), Some(o)) => (
            IdScanKind::Primary,
            [0, s, p as u64, o],
            [0, s, p as u64, o],
        ),
        (Some(s), Some(p), None) => (
            IdScanKind::Primary,
            [0, s, p as u64, 0],
            [0, s, p as u64, u64::MAX],
        ),
        (Some(s), None, Some(o)) => (IdScanKind::ObjFirst, [0, o, s, 0], [0, o, s, u64::MAX]),
        (Some(s), None, None) => (
            IdScanKind::Primary,
            [0, s, 0, 0],
            [0, s, u64::MAX, u64::MAX],
        ),
        (None, Some(p), o) => (
            IdScanKind::PredFirst,
            [0, p as u64, o.unwrap_or(0), 0],
            [0, p as u64, o.unwrap_or(u64::MAX), u64::MAX],
        ),
        (None, None, Some(o)) => (
            IdScanKind::ObjFirst,
            [0, o, 0, 0],
            [0, o, u64::MAX, u64::MAX],
        ),
        (None, None, None) => (
            IdScanKind::Primary,
            [0, 0, 0, 0],
            [0, u64::MAX, u64::MAX, u64::MAX],
        ),
    }
}

pub(crate) fn split_default_morsels(
    core: &TieredTripleCore,
    s: Option<u64>,
    p: Option<u32>,
    o: Option<u64>,
    target_morsels: usize,
) -> Result<Vec<IdScanMorsel>, StorageError> {
    let (kind, lo_k, hi_k) = triple_scan_bounds(s, p, o);
    let (lo, hi) = (Rec24::from_k4(lo_k), Rec24::from_k4(hi_k));
    let runs = core.cold_runs_slice();
    let (secs, hot): (Vec<ColdSection<Rec24>>, &RecSet<Rec24>) = match kind {
        IdScanKind::Primary => (runs.iter().map(|r| r.spo.clone()).collect(), &core.spo),
        IdScanKind::PredFirst => (runs.iter().map(|r| r.pos.clone()).collect(), &core.pos),
        IdScanKind::ObjFirst => (runs.iter().map(|r| r.osp.clone()).collect(), &core.osp),
    };
    split_tiered_range(
        &secs,
        core.cold_total_len,
        hot,
        DEFAULT_GRAPH,
        kind,
        (lo, hi),
        target_morsels,
    )
}

pub(crate) fn split_named_morsels(
    core: &TieredGraphCore,
    g_id: u64,
    s: Option<u64>,
    p: Option<u32>,
    o: Option<u64>,
    target_morsels: usize,
) -> Result<Vec<IdScanMorsel>, StorageError> {
    let (kind, mut lo_k, mut hi_k) = triple_scan_bounds(s, p, o);
    lo_k[0] = g_id;
    hi_k[0] = g_id;
    let (lo, hi) = (Rec32::from_k4(lo_k), Rec32::from_k4(hi_k));
    let runs = core.cold_runs_slice();
    let (secs, hot): (Vec<ColdSection<Rec32>>, &RecSet<Rec32>) = match kind {
        IdScanKind::Primary => (runs.iter().map(|r| r.gspo.clone()).collect(), &core.gspo),
        IdScanKind::PredFirst => (runs.iter().map(|r| r.gpos.clone()).collect(), &core.gpos),
        IdScanKind::ObjFirst => (runs.iter().map(|r| r.gosp.clone()).collect(), &core.gosp),
    };
    split_tiered_range(
        &secs,
        core.cold_total_len,
        hot,
        g_id,
        kind,
        (lo, hi),
        target_morsels,
    )
}

/// 分块流式区间游标（强校谓词 `u32::try_from` 防静默截断）。
pub struct BatchRangeCursor<K: ColdRecordKey> {
    kind: IdScanKind,
    iter: TieredRangeIter<K>,
    errored: bool,
}

impl<K: ColdRecordKey> BatchRangeCursor<K> {
    pub(crate) fn new(kind: IdScanKind, iter: TieredRangeIter<K>) -> Self {
        Self {
            kind,
            iter,
            errored: false,
        }
    }

    pub(crate) fn failed(err: StorageError) -> Self {
        Self {
            kind: IdScanKind::Primary,
            iter: TieredRangeIter::failed(err),
            errored: false,
        }
    }
}

impl<K: ColdRecordKey + Send + Sync> MorselCursor for BatchRangeCursor<K> {
    fn fill_batch(
        &mut self,
        dst: &mut [(u64, u32, u64); MORSEL_BATCH_CAP],
    ) -> Result<usize, StorageError> {
        if self.errored {
            return Ok(0);
        }
        let mut n = 0usize;
        while n < MORSEL_BATCH_CAP {
            match self.iter.next() {
                Some(Ok(r)) => {
                    let [_, a, b, c] = r.to_k4();
                    dst[n] = match self.kind {
                        IdScanKind::Primary => u32::try_from(b).map(|p| (a, p, c)),
                        IdScanKind::PredFirst => u32::try_from(a).map(|p| (c, p, b)),
                        IdScanKind::ObjFirst => u32::try_from(c).map(|p| (b, p, a)),
                    }
                    .map_err(|_| {
                        self.errored = true;
                        StorageError::Corruption(
                            "tiered index predicate ordinal overflow u32".into(),
                        )
                    })?;
                    n += 1;
                }
                Some(Err(e)) => {
                    self.errored = true;
                    return Err(e);
                }
                None => break,
            }
        }
        Ok(n)
    }
}

fn open_morsel_run_cursor<K: ColdRecordKey, R>(
    runs: &[R],
    kind: IdScanKind,
    lo: K,
    hi: K,
    pick: impl Fn(&R) -> &ColdSection<K>,
    hot: &RecSet<K>,
    del: &RecSet<K>,
) -> BatchRangeCursor<K> {
    let cold = runs
        .iter()
        .map(|r| pick(r).iter_range(lo, hi, false))
        .collect();
    BatchRangeCursor::new(
        kind,
        TieredRangeIter::new(cold, hot.clone(), del.clone(), lo, hi, false),
    )
}

pub(crate) fn open_default_morsel_cursor(
    core: &TieredTripleCore,
    morsel: &IdScanMorsel,
) -> BatchRangeCursor<Rec24> {
    let kind = match IdScanKind::from_u8(morsel.kind) {
        Ok(k) => k,
        Err(e) => return BatchRangeCursor::failed(e),
    };
    let (lo, hi) = (Rec24::from_k4(morsel.lo), Rec24::from_k4(morsel.hi));
    let runs = core.cold_runs_slice();
    match kind {
        IdScanKind::Primary => {
            open_morsel_run_cursor(runs, kind, lo, hi, |r| &r.spo, &core.spo, &core.hot_del_spo)
        }
        IdScanKind::PredFirst => {
            open_morsel_run_cursor(runs, kind, lo, hi, |r| &r.pos, &core.pos, &core.hot_del_pos)
        }
        IdScanKind::ObjFirst => {
            open_morsel_run_cursor(runs, kind, lo, hi, |r| &r.osp, &core.osp, &core.hot_del_osp)
        }
    }
}

pub(crate) fn open_named_morsel_cursor(
    core: &TieredGraphCore,
    morsel: &IdScanMorsel,
) -> BatchRangeCursor<Rec32> {
    let kind = match IdScanKind::from_u8(morsel.kind) {
        Ok(k) => k,
        Err(e) => return BatchRangeCursor::failed(e),
    };
    let (lo, hi) = (Rec32::from_k4(morsel.lo), Rec32::from_k4(morsel.hi));
    let runs = core.cold_runs_slice();
    let (pick, hot, del): (fn(&FrozenGraphRun) -> &ColdSection<Rec32>, _, _) = match kind {
        IdScanKind::Primary => (|r| &r.gspo, &core.gspo, &core.hot_del_gspo),
        IdScanKind::PredFirst => (|r| &r.gpos, &core.gpos, &core.hot_del_gpos),
        IdScanKind::ObjFirst => (|r| &r.gosp, &core.gosp, &core.hot_del_gosp),
    };
    open_morsel_run_cursor(runs, kind, lo, hi, pick, hot, del)
}

/// 测试辅助入口（仅供集成测试直接对 `TieredTripleCore` / `TieredGraphCore` 核验）。
pub fn split_tiered_range_for_test(
    core: &TieredTripleCore,
    s: Option<u64>,
    p: u32,
    target_morsels: usize,
    _lo: Rec24,
    _hi: Rec24,
) -> Result<Vec<IdScanMorsel>, StorageError> {
    split_default_morsels(core, s, Some(p), None, target_morsels)
}

pub fn split_graph_morsels_for_test(
    core: &TieredGraphCore,
    g_id: u64,
    p: Option<u32>,
    target_morsels: usize,
) -> Result<Vec<IdScanMorsel>, StorageError> {
    split_named_morsels(core, g_id, None, p, None, target_morsels)
}

pub fn open_triple_morsel_cursor_for_test(
    core: &TieredTripleCore,
    m: &IdScanMorsel,
) -> Box<dyn MorselCursor> {
    Box::new(open_default_morsel_cursor(core, m))
}

pub fn open_graph_morsel_cursor_for_test(
    core: &TieredGraphCore,
    m: &IdScanMorsel,
) -> Box<dyn MorselCursor> {
    Box::new(open_named_morsel_cursor(core, m))
}

pub fn make_overflow_test_cursor() -> BatchRangeCursor<Rec24> {
    let mut core = TieredTripleCore::default();
    core.spo.insert(Rec24::new(1, (u32::MAX as u64) + 1, 2));
    let (lo, hi) = (
        Rec24::new(0, 0, 0),
        Rec24::new(u64::MAX, u64::MAX, u64::MAX),
    );
    let iter = TieredRangeIter::new(Vec::new(), core.spo, core.hot_del_spo, lo, hi, false);
    BatchRangeCursor::new(IdScanKind::Primary, iter)
}
