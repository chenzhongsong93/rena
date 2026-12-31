//! `#154` 冷热三层通用归并迭代器与区间计数/点探辅助（`cold_runs[0..=4] + hot_ins - hot_del`）

use crate::cold::view::{ColdRangeIter, ColdRecordKey, ColdSection};
use crate::cold::MAX_COLD_RUNS;
use crate::error::StorageError;
use crate::index::RecSet;
#[cfg(not(feature = "generation-gc-foundation"))]
use std::ops::Bound;
#[cfg(feature = "generation-gc-foundation")]
use std::ops::{Bound, ControlFlow};

const HOT_CHUNK_SIZE: usize = 64;

/// 规范化包含端点 `[lo, hi]` 谓词区间（合并重叠并支持降序翻转，消除 `Rec24`/`Rec32` 游标重复）
pub(crate) fn normalize_inclusive_ranges(
    mut ranges: Vec<(u64, u64)>,
    descending: bool,
) -> Vec<(u64, u64)> {
    ranges.retain(|&(lo, hi)| lo <= hi);
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    if descending {
        merged.reverse();
    }
    merged
}

struct HotRangeCursor<K: ColdRecordKey> {
    set: RecSet<K>,
    lo: K,
    hi: K,
    last_key: Option<K>,
    desc: bool,
    exhausted: bool,
    buf: [K; HOT_CHUNK_SIZE],
    buf_len: usize,
    buf_pos: usize,
}

impl<K: ColdRecordKey> HotRangeCursor<K> {
    fn new(set: RecSet<K>, lo: K, hi: K, desc: bool) -> Self {
        let exhausted = lo > hi || set.is_empty();
        Self {
            set,
            lo,
            hi,
            last_key: None,
            desc,
            exhausted,
            buf: [K::default(); HOT_CHUNK_SIZE],
            buf_len: 0,
            buf_pos: 0,
        }
    }

    fn refill(&mut self) {
        self.buf_len = 0;
        self.buf_pos = 0;
        if self.exhausted {
            return;
        }
        let mut last_seen = None;
        if self.desc {
            let end = match self.last_key {
                Some(last) if last <= self.lo => {
                    self.exhausted = true;
                    return;
                }
                Some(last) if last <= self.hi => Bound::Excluded(last),
                _ => Bound::Included(self.hi),
            };
            for rec in self
                .set
                .range((Bound::Included(self.lo), end))
                .rev()
                .take(HOT_CHUNK_SIZE)
            {
                self.buf[self.buf_len] = *rec;
                self.buf_len += 1;
                last_seen = Some(*rec);
            }
        } else {
            let start = match self.last_key {
                Some(last) if last >= self.hi => {
                    self.exhausted = true;
                    return;
                }
                Some(last) if last >= self.lo => Bound::Excluded(last),
                _ => Bound::Included(self.lo),
            };
            for rec in self
                .set
                .range((start, Bound::Included(self.hi)))
                .take(HOT_CHUNK_SIZE)
            {
                self.buf[self.buf_len] = *rec;
                self.buf_len += 1;
                last_seen = Some(*rec);
            }
        }
        if self.buf_len < HOT_CHUNK_SIZE {
            self.exhausted = true;
        } else {
            self.last_key = last_seen;
        }
    }
}

impl<K: ColdRecordKey> Iterator for HotRangeCursor<K> {
    type Item = K;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf_pos >= self.buf_len {
            self.refill();
            if self.buf_pos >= self.buf_len {
                return None;
            }
        }
        let item = self.buf[self.buf_pos];
        self.buf_pos += 1;
        Some(item)
    }
}

struct ColdSlot<K: ColdRecordKey> {
    iter: ColdRangeIter<K>,
    head: Option<K>,
    active: bool,
}

/// `'static + Send`（零 `unsafe`）3 层范围归并迭代器：最多 4 个冷段 + `hot_ins` - `hot_del`
pub struct TieredRangeIter<K: ColdRecordKey> {
    hot_only: Option<HotRangeCursor<K>>,
    cold: [Option<ColdSlot<K>>; MAX_COLD_RUNS],
    hot_cursor: Option<HotRangeCursor<K>>,
    hot_head: Option<K>,
    hot_del: RecSet<K>,
    desc: bool,
    pending_err: Option<StorageError>,
    errored: bool,
}

impl<K: ColdRecordKey> TieredRangeIter<K> {
    pub fn empty() -> Self {
        Self {
            hot_only: None,
            cold: [None, None, None, None],
            hot_cursor: None,
            hot_head: None,
            hot_del: RecSet::new(),
            desc: false,
            pending_err: None,
            errored: false,
        }
    }

    pub fn failed(e: StorageError) -> Self {
        let mut s = Self::empty();
        s.pending_err = Some(e);
        s
    }

    pub fn new(
        cold_iters: Vec<ColdRangeIter<K>>,
        hot_ins: RecSet<K>,
        hot_del: RecSet<K>,
        lo: K,
        hi: K,
        desc: bool,
    ) -> Self {
        if lo > hi {
            return Self::empty();
        }
        if cold_iters.is_empty() && hot_del.is_empty() {
            return Self {
                hot_only: Some(HotRangeCursor::new(hot_ins, lo, hi, desc)),
                cold: [None, None, None, None],
                hot_cursor: None,
                hot_head: None,
                hot_del,
                desc,
                pending_err: None,
                errored: false,
            };
        }
        let mut cold: [Option<ColdSlot<K>>; MAX_COLD_RUNS] = [None, None, None, None];
        if cold_iters.len() > MAX_COLD_RUNS {
            return Self::failed(StorageError::Corruption(format!(
                "tiered merge exceeds MAX_COLD_RUNS ({} > {})",
                cold_iters.len(),
                MAX_COLD_RUNS
            )));
        }
        for (i, it) in cold_iters.into_iter().enumerate() {
            cold[i] = Some(ColdSlot {
                iter: it,
                head: None,
                active: true,
            });
        }
        Self {
            hot_only: None,
            cold,
            hot_cursor: Some(HotRangeCursor::new(hot_ins, lo, hi, desc)),
            hot_head: None,
            hot_del,
            desc,
            pending_err: None,
            errored: false,
        }
    }
}

impl<K: ColdRecordKey> Iterator for TieredRangeIter<K> {
    type Item = Result<K, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.errored {
            return None;
        }
        if let Some(err) = self.pending_err.take() {
            self.errored = true;
            return Some(Err(err));
        }
        if let Some(hot) = &mut self.hot_only {
            return hot.next().map(Ok);
        }
        loop {
            if self.hot_head.is_none() {
                if let Some(hc) = &mut self.hot_cursor {
                    match hc.next() {
                        Some(k) => self.hot_head = Some(k),
                        None => self.hot_cursor = None,
                    }
                }
            }
            for slot in self.cold.iter_mut().flatten() {
                if slot.active && slot.head.is_none() {
                    match slot.iter.next() {
                        Some(Ok(k)) => slot.head = Some(k),
                        Some(Err(e)) => {
                            self.errored = true;
                            return Some(Err(e));
                        }
                        None => slot.active = false,
                    }
                }
            }
            let mut winner = self.hot_head;
            for slot in self.cold.iter().flatten() {
                if let Some(k) = slot.head {
                    winner = Some(match winner {
                        None => k,
                        Some(w) if (!self.desc && k < w) || (self.desc && k > w) => k,
                        Some(w) => w,
                    });
                }
            }
            let win = winner?;
            let mut from_hot = false;
            if self.hot_head == Some(win) {
                self.hot_head = None;
                from_hot = true;
            }
            for slot in self.cold.iter_mut().flatten() {
                if slot.head == Some(win) {
                    slot.head = None;
                }
            }
            if !from_hot && self.hot_del.contains(&win) {
                continue;
            }
            return Some(Ok(win));
        }
    }
}

/// 由 4 条不变式保证的精确 `O(log B)` 区间计数：`sum_cold(lo..=hi) + hot_ins(lo..=hi) - hot_del(lo..=hi)`
pub(crate) fn count_tiered_range<'a, K: ColdRecordKey>(
    cold: impl IntoIterator<Item = &'a ColdSection<K>>,
    hot_ins: &RecSet<K>,
    hot_del: &RecSet<K>,
    lo: K,
    hi: K,
) -> Result<usize, StorageError> {
    if lo > hi {
        return Ok(0);
    }
    let mut total = hot_ins.range(lo..=hi).count();
    for sec in cold {
        total += sec.count_range(lo, hi)?;
    }
    let del = hot_del.range(lo..=hi).count();
    total.checked_sub(del).ok_or_else(|| {
        StorageError::Corruption("cold tiered range count underflow against hot_del".into())
    })
}

/// 三层精确点探：`hot_ins -> !hot_del && any(cold.contains?)`
pub(crate) fn contains_tiered<'a, K: ColdRecordKey>(
    cold: impl IntoIterator<Item = &'a ColdSection<K>>,
    hot_ins: &RecSet<K>,
    hot_del: &RecSet<K>,
    key: &K,
) -> Result<bool, StorageError> {
    if hot_ins.contains(key) {
        return Ok(true);
    }
    if hot_del.contains(key) {
        return Ok(false);
    }
    for sec in cold {
        if sec.contains(key)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 带断点恢复的通用有序原始访问器（按 (lo, last) `O(log B)` 精确跳块）
#[cfg(feature = "generation-gc-foundation")]
pub(crate) fn visit_tiered_range_after<K: ColdRecordKey, E: From<StorageError>>(
    cold_secs: impl IntoIterator<Item = ColdSection<K>>,
    hot_ins: RecSet<K>,
    hot_del: RecSet<K>,
    lo: K,
    hi: K,
    last: Option<K>,
    mut f: impl FnMut(K) -> Result<ControlFlow<()>, E>,
) -> Result<bool, E> {
    if lo > hi || last.is_some_and(|l| l >= hi) {
        return Ok(true);
    }
    let (eff_lo, mut skip_exact) = match last {
        Some(l) if l >= lo => (l, Some(l)),
        _ => (lo, None),
    };
    let cold_iters: Vec<ColdRangeIter<K>> = cold_secs
        .into_iter()
        .map(|s| s.iter_range(eff_lo, hi, false))
        .collect();
    for res in TieredRangeIter::new(cold_iters, hot_ins, hot_del, eff_lo, hi, false) {
        let row = res.map_err(E::from)?;
        if skip_exact == Some(row) {
            skip_exact = None;
            continue;
        }
        skip_exact = None;
        if matches!(f(row)?, ControlFlow::Break(())) {
            return Ok(false);
        }
    }
    Ok(true)
}
