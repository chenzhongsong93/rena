//! Issue `#195`（`RENA-STORE-I195-02`）原位 Seekable WCOJ 底层键值游标。
//!
//! - 零修改 `cold/view.rs` / `cold/region.rs` / `cold/tiered_graph.rs`，完全复用 `ColdSection<K>` 导出接口；
//! - 覆盖真实内存结构 `cold_runs (0..=4) + hot_ins + hot_del`（运行时无独立 `cold_del`）；
//! - 同一已解压 `COLD_BLOCK_CAP=128` 块内通过 `partition_point` 零解码快跳，跨块按目录二分检索，CRC32 损坏严格 Fail-Closed。

use crate::cold::merge::count_tiered_range;
use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet, DEFAULT_GRAPH};
use crate::tx::mvcc::Snapshot;
use std::ops::Bound;
use std::sync::Arc;

const HOT_CHUNK_SIZE: usize = 64;

/// 物理三索引/四索引选择器（默认图对应 `SPO/POS/OSP`，命名图对应固定 `g_id` 下 `GSPO/GPOS/GOSP`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SeekIndexKind {
    Spo,
    Pos,
    Osp,
}

/// 可重定位原生 3-元组游标接口（面向 WCOJ / Leapfrog Triejoin）。
pub trait SeekableKeyCursor: Send {
    fn reset_bounds(&mut self, lo: [u64; 3], hi: [u64; 3]);
    fn seek_ge(&mut self, target: [u64; 3]) -> Result<Option<[u64; 3]>, StorageError>;
    fn next_key(&mut self) -> Result<Option<[u64; 3]>, StorageError>;
    fn count_range_hint(&self, lo: [u64; 3], hi: [u64; 3]) -> Result<usize, StorageError>;
}

struct ColdSectionSeekSource<K: ColdRecordKey> {
    sec: ColdSection<K>,
    blk: Option<u64>,
    buf: Option<Arc<[K]>>,
    pos: usize,
    cur: Option<K>,
    scratch: Vec<u8>,
}

impl<K: ColdRecordKey> ColdSectionSeekSource<K> {
    fn new(sec: ColdSection<K>) -> Self {
        Self {
            sec,
            blk: None,
            buf: None,
            pos: 0,
            cur: None,
            scratch: Vec::new(),
        }
    }

    #[inline]
    fn peek(&self) -> Option<K> {
        self.cur
    }

    fn load_block(&mut self, blk: u64) -> Result<(), StorageError> {
        let arc = self.sec.load_block(blk, &mut self.scratch)?;
        self.blk = Some(blk);
        self.buf = Some(arc);
        self.pos = 0;
        Ok(())
    }

    fn seek_ge_key(&mut self, target: K, hi: K) -> Result<Option<K>, StorageError> {
        if self.sec.desc.record_count == 0 || target > hi {
            self.cur = None;
            return Ok(None);
        }
        let tk4 = target.to_k4();
        let hik4 = hi.to_k4();
        if hik4 < self.sec.desc.min_key || tk4 > self.sec.desc.max_key {
            self.cur = None;
            return Ok(None);
        }
        // 已解当前块覆盖命中时直接块内 partition_point，免目录查找与重解码
        if self.blk.is_some() {
            if let Some(buf) = &self.buf {
                if !buf.is_empty() && target >= buf[0] && target <= buf[buf.len() - 1] {
                    let start = if self.pos < buf.len() && target >= buf[self.pos] {
                        self.pos
                    } else {
                        0
                    };
                    let rel = buf[start..].partition_point(|&r| r < target);
                    self.pos = start + rel;
                    let cand = buf[self.pos];
                    if cand > hi {
                        self.cur = None;
                        return Ok(None);
                    }
                    self.pos += 1;
                    self.cur = Some(cand);
                    return Ok(Some(cand));
                }
            }
        }

        let b = self.sec.find_block_le(tk4)?;
        if self.blk != Some(b) {
            self.load_block(b)?;
        }
        let rel = self
            .buf
            .as_deref()
            .unwrap_or(&[])
            .partition_point(|&r| r < target);
        if let Some(buf) = &self.buf {
            if rel < buf.len() {
                let cand = buf[rel];
                if cand > hi {
                    self.cur = None;
                    return Ok(None);
                }
                self.pos = rel + 1;
                self.cur = Some(cand);
                return Ok(Some(cand));
            }
        }
        let next_b = b + 1;
        if next_b >= self.sec.desc.block_count {
            self.cur = None;
            return Ok(None);
        }
        self.load_block(next_b)?;
        let Some(&cand) = self.buf.as_deref().and_then(|s| s.first()) else {
            self.cur = None;
            return Ok(None);
        };
        if cand > hi {
            self.cur = None;
            return Ok(None);
        }
        self.pos = 1;
        self.cur = Some(cand);
        Ok(Some(cand))
    }

    fn advance_key(&mut self, hi: K) -> Result<Option<K>, StorageError> {
        if self.cur.is_none() {
            return Ok(None);
        }
        if let Some(buf) = &self.buf {
            if self.pos < buf.len() {
                let cand = buf[self.pos];
                self.pos += 1;
                if cand > hi {
                    self.cur = None;
                    return Ok(None);
                }
                self.cur = Some(cand);
                return Ok(Some(cand));
            }
        }
        let Some(b) = self.blk else {
            self.cur = None;
            return Ok(None);
        };
        let next_b = b + 1;
        if next_b >= self.sec.desc.block_count {
            self.cur = None;
            return Ok(None);
        }
        self.load_block(next_b)?;
        let Some(&cand) = self.buf.as_deref().and_then(|s| s.first()) else {
            self.cur = None;
            return Ok(None);
        };
        if cand > hi {
            self.cur = None;
            return Ok(None);
        }
        self.pos = 1;
        self.cur = Some(cand);
        Ok(Some(cand))
    }
}

struct HotSeekCursor<K: ColdRecordKey> {
    set: RecSet<K>,
    buf: [K; HOT_CHUNK_SIZE],
    buf_len: usize,
    pos: usize,
    cur: Option<K>,
}

impl<K: ColdRecordKey> HotSeekCursor<K> {
    fn new(set: RecSet<K>) -> Self {
        Self {
            set,
            buf: [K::default(); HOT_CHUNK_SIZE],
            buf_len: 0,
            pos: 0,
            cur: None,
        }
    }

    #[inline]
    fn peek(&self) -> Option<K> {
        self.cur
    }

    fn refill_from(&mut self, target: K, hi: K) {
        self.buf_len = 0;
        self.pos = 0;
        self.cur = None;
        if self.set.is_empty() || target > hi {
            return;
        }
        for k in self
            .set
            .range((Bound::Included(target), Bound::Included(hi)))
            .take(HOT_CHUNK_SIZE)
        {
            self.buf[self.buf_len] = *k;
            self.buf_len += 1;
        }
        if self.buf_len > 0 {
            self.cur = Some(self.buf[0]);
            self.pos = 1;
        }
    }

    fn seek_ge_key(&mut self, target: K, hi: K) -> Option<K> {
        if self.set.is_empty() || target > hi {
            self.cur = None;
            return None;
        }
        if self.buf_len > 0 && target >= self.buf[0] && target <= self.buf[self.buf_len - 1] {
            let start =
                if self.pos > 0 && self.pos <= self.buf_len && target >= self.buf[self.pos - 1] {
                    self.pos - 1
                } else {
                    0
                };
            let rel = self.buf[start..self.buf_len].partition_point(|&r| r < target);
            let idx = start + rel;
            let cand = self.buf[idx];
            if cand > hi {
                self.cur = None;
                return None;
            }
            self.pos = idx + 1;
            self.cur = Some(cand);
            return Some(cand);
        }
        self.refill_from(target, hi);
        self.cur
    }

    fn advance_key(&mut self, hi: K) -> Option<K> {
        let cur = self.cur?;
        if self.pos < self.buf_len {
            let cand = self.buf[self.pos];
            self.pos += 1;
            if cand > hi {
                self.cur = None;
                return None;
            }
            self.cur = Some(cand);
            return Some(cand);
        }
        let next_start = next_strictly_greater_k(cur)?;
        self.refill_from(next_start, hi);
        self.cur
    }
}

#[inline]
fn next_strictly_greater_k<K: ColdRecordKey>(cur: K) -> Option<K> {
    let mut k4 = cur.to_k4();
    if k4[3] < u64::MAX {
        k4[3] += 1;
        return Some(K::from_k4(k4));
    }
    k4[3] = 0;
    if k4[2] < u64::MAX {
        k4[2] += 1;
        return Some(K::from_k4(k4));
    }
    k4[2] = 0;
    if k4[1] < u64::MAX {
        k4[1] += 1;
        return Some(K::from_k4(k4));
    }
    None
}

pub(crate) struct TieredSeekCursor<K: ColdRecordKey> {
    g_id: u64,
    lo: K,
    hi: K,
    cold: Vec<ColdSectionSeekSource<K>>,
    hot: HotSeekCursor<K>,
    hot_del: RecSet<K>,
    initialized: bool,
    last_yielded: Option<K>,
}

impl<K: ColdRecordKey> TieredSeekCursor<K> {
    pub(crate) fn new(
        g_id: u64,
        cold_secs: Vec<ColdSection<K>>,
        hot_ins: RecSet<K>,
        hot_del: RecSet<K>,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Self {
        Self {
            g_id,
            lo: K::from_gabc(g_id, lo[0], lo[1], lo[2]),
            hi: K::from_gabc(g_id, hi[0], hi[1], hi[2]),
            cold: cold_secs
                .into_iter()
                .map(ColdSectionSeekSource::new)
                .collect(),
            hot: HotSeekCursor::new(hot_ins),
            hot_del,
            initialized: false,
            last_yielded: None,
        }
    }

    fn clear_sources(&mut self) {
        for c in &mut self.cold {
            c.cur = None;
        }
        self.hot.cur = None;
        self.initialized = true;
    }

    fn pop_next_live(&mut self) -> Result<Option<[u64; 3]>, StorageError> {
        loop {
            let mut min_k: Option<K> = self.hot.peek();
            for c in &self.cold {
                if let Some(ck) = c.peek() {
                    min_k = Some(match min_k {
                        None => ck,
                        Some(cur) => cur.min(ck),
                    });
                }
            }
            let Some(cand) = min_k else {
                return Ok(None);
            };
            if cand > self.hi {
                self.clear_sources();
                return Ok(None);
            }
            for c in &mut self.cold {
                if c.peek() == Some(cand) {
                    c.advance_key(self.hi)?;
                }
            }
            if self.hot.peek() == Some(cand) {
                self.hot.advance_key(self.hi);
            }
            if !self.hot_del.contains(&cand) {
                self.last_yielded = Some(cand);
                let k4 = cand.to_k4();
                return Ok(Some([k4[1], k4[2], k4[3]]));
            }
        }
    }
}

impl<K: ColdRecordKey + Send + Sync> SeekableKeyCursor for TieredSeekCursor<K> {
    fn reset_bounds(&mut self, lo: [u64; 3], hi: [u64; 3]) {
        self.lo = K::from_gabc(self.g_id, lo[0], lo[1], lo[2]);
        self.hi = K::from_gabc(self.g_id, hi[0], hi[1], hi[2]);
        self.initialized = false;
        self.last_yielded = None;
    }

    fn seek_ge(&mut self, target: [u64; 3]) -> Result<Option<[u64; 3]>, StorageError> {
        let tk = K::from_gabc(self.g_id, target[0], target[1], target[2]).max(self.lo);
        if self.lo > self.hi || tk > self.hi {
            self.clear_sources();
            self.last_yielded = None;
            return Ok(None);
        }
        if self.initialized {
            if let Some(ly) = self.last_yielded {
                if ly >= tk && ly <= self.hi {
                    let k4 = ly.to_k4();
                    return Ok(Some([k4[1], k4[2], k4[3]]));
                }
            }
            for c in &mut self.cold {
                if c.peek().is_some_and(|pk| pk < tk) {
                    c.seek_ge_key(tk, self.hi)?;
                }
            }
            if self.hot.peek().is_some_and(|pk| pk < tk) {
                self.hot.seek_ge_key(tk, self.hi);
            }
        } else {
            self.initialized = true;
            for c in &mut self.cold {
                c.seek_ge_key(tk, self.hi)?;
            }
            self.hot.seek_ge_key(tk, self.hi);
        }
        self.pop_next_live()
    }

    fn next_key(&mut self) -> Result<Option<[u64; 3]>, StorageError> {
        if !self.initialized {
            let k4 = self.lo.to_k4();
            return self.seek_ge([k4[1], k4[2], k4[3]]);
        }
        self.pop_next_live()
    }

    fn count_range_hint(&self, lo: [u64; 3], hi: [u64; 3]) -> Result<usize, StorageError> {
        let klo = K::from_gabc(self.g_id, lo[0], lo[1], lo[2]);
        let khi = K::from_gabc(self.g_id, hi[0], hi[1], hi[2]);
        count_tiered_range(
            self.cold.iter().map(|c| &c.sec),
            &self.hot.set,
            &self.hot_del,
            klo,
            khi,
        )
    }
}

/// 从 `Snapshot` 零堆开销打开默认图（`Rec24`）或指定命名图（`Rec32`）的原生可寻址游标。
pub(crate) fn open_snapshot_seek_cursor(
    snap: &Snapshot,
    g_id: u64,
    kind: SeekIndexKind,
    lo: [u64; 3],
    hi: [u64; 3],
) -> Box<dyn SeekableKeyCursor> {
    if g_id == DEFAULT_GRAPH {
        let c = &snap.default_ix.core;
        let runs = c.cold_runs_slice();
        let (secs, ins, del) = match kind {
            SeekIndexKind::Spo => (
                runs.iter().map(|r| r.spo.clone()).collect(),
                c.spo.clone(),
                c.hot_del_spo.clone(),
            ),
            SeekIndexKind::Pos => (
                runs.iter().map(|r| r.pos.clone()).collect(),
                c.pos.clone(),
                c.hot_del_pos.clone(),
            ),
            SeekIndexKind::Osp => (
                runs.iter().map(|r| r.osp.clone()).collect(),
                c.osp.clone(),
                c.hot_del_osp.clone(),
            ),
        };
        Box::new(TieredSeekCursor::<Rec24>::new(
            DEFAULT_GRAPH,
            secs,
            ins,
            del,
            lo,
            hi,
        ))
    } else {
        let c = &snap.named_ix.core;
        let runs = c.cold_runs_slice();
        let (secs, ins, del) = match kind {
            SeekIndexKind::Spo => (
                runs.iter().map(|r| r.gspo.clone()).collect(),
                c.gspo.clone(),
                c.hot_del_gspo.clone(),
            ),
            SeekIndexKind::Pos => (
                runs.iter().map(|r| r.gpos.clone()).collect(),
                c.gpos.clone(),
                c.hot_del_gpos.clone(),
            ),
            SeekIndexKind::Osp => (
                runs.iter().map(|r| r.gosp.clone()).collect(),
                c.gosp.clone(),
                c.hot_del_gosp.clone(),
            ),
        };
        Box::new(TieredSeekCursor::<Rec32>::new(g_id, secs, ins, del, lo, hi))
    }
}

#[cfg(test)]
#[path = "seek_tests.rs"]
mod tests;
