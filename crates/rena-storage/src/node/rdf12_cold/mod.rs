//! `#192` RDF 1.2 冷热分层引擎（`RTT v1` `tt.dat` 伴生冷表 + `RRX v1` `TieredReifierIndex`）

#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

pub mod builder;
pub mod format;
#[cfg(not(target_arch = "wasm32"))]
pub mod lifecycle;
pub mod reader;

use crate::cold::region::ColdSegmentHandle;
use crate::error::StorageError;
use crate::node::tt_store::TtRecord;
use reader::{FrozenRixRun, FrozenTtRun, RrxRunCursor};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};

pub const RDF12_SHARDS: usize = 64;
pub const DEFAULT_RDF12_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_TT_FREEZE_THRESHOLD: usize = crate::memory_budget::DEFAULT_RDF12_FREEZE_THRESHOLD;
pub const MAX_TT_COLD_RUNS: usize = 4;
const TT_CACHE_ENTRY_BYTES: usize = 88;
pub(crate) const RDF12_COLD_CORRUPT_PREFIX: &str = "RDF12_COLD_CORRUPT: ";

#[inline]
pub(crate) fn rdf12_corrupt(msg: impl std::fmt::Display) -> StorageError {
    StorageError::Corruption(format!("{RDF12_COLD_CORRUPT_PREFIX}{msg}"))
}

#[inline]
pub(crate) fn is_rdf12_cold_corruption(err: &StorageError) -> bool {
    matches!(err, StorageError::Corruption(s) if s.contains(RDF12_COLD_CORRUPT_PREFIX))
}

#[inline]
pub fn tt_shard_idx(tt_hash: u128) -> usize {
    (((tt_hash >> 64) as usize) ^ (tt_hash as usize)) & (RDF12_SHARDS - 1)
}

#[derive(Default)]
pub struct TtHotShard {
    /// `(record, shard_seq, durable_record_end)` — `record_end` 用于精确 `.rtt` 切点守卫（`<= covered_tt_len`）
    pub map: HashMap<u128, (TtRecord, u64, u64)>,
    pub seq: u64,
}

pub struct ShardedTtHot {
    pub shards: Vec<RwLock<TtHotShard>>,
    pub count: AtomicUsize,
}

impl Default for ShardedTtHot {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedTtHot {
    pub fn new() -> Self {
        Self {
            shards: (0..RDF12_SHARDS)
                .map(|_| RwLock::new(TtHotShard::default()))
                .collect(),
            count: AtomicUsize::new(0),
        }
    }
}

struct TtCacheEntry {
    key: u128,
    val: TtRecord,
    ref_bit: AtomicBool,
}

pub struct ClockTtShard {
    entries: Vec<TtCacheEntry>,
    index: HashMap<u128, usize>,
    hand: usize,
    max_bytes: usize,
}

impl ClockTtShard {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            max_bytes,
        }
    }

    pub fn get(&self, key: u128) -> Option<TtRecord> {
        let &idx = self.index.get(&key)?;
        let e = &self.entries[idx];
        if !e.ref_bit.load(AtomicOrdering::Relaxed) {
            e.ref_bit.store(true, AtomicOrdering::Relaxed);
        }
        Some(e.val)
    }

    pub fn insert(&mut self, key: u128, val: TtRecord) {
        if self.max_bytes < TT_CACHE_ENTRY_BYTES {
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            self.entries[idx].val = val;
            self.entries[idx]
                .ref_bit
                .store(true, AtomicOrdering::Relaxed);
            return;
        }
        let max_entries = self.max_bytes / TT_CACHE_ENTRY_BYTES;
        while !self.entries.is_empty() && self.entries.len() >= max_entries {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            if self.entries[self.hand]
                .ref_bit
                .swap(false, AtomicOrdering::Relaxed)
            {
                self.hand = (self.hand + 1) % self.entries.len();
                continue;
            }
            let vic = self.hand;
            let vkey = self.entries[vic].key;
            self.index.remove(&vkey);
            self.entries.swap_remove(vic);
            if vic < self.entries.len() {
                let moved = self.entries[vic].key;
                self.index.insert(moved, vic);
            } else {
                self.hand = 0;
            }
        }
        let idx = self.entries.len();
        self.entries.push(TtCacheEntry {
            key,
            val,
            ref_bit: AtomicBool::new(true),
        });
        self.index.insert(key, idx);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.hand = 0;
    }

    pub fn resources(&self) -> (usize, usize, usize) {
        (
            self.entries.len(),
            self.entries.len() * TT_CACHE_ENTRY_BYTES,
            self.max_bytes,
        )
    }
}

pub fn new_sharded_tt_cache(total_max_bytes: usize) -> Vec<RwLock<ClockTtShard>> {
    let per = total_max_bytes / RDF12_SHARDS;
    (0..RDF12_SHARDS)
        .map(|_| RwLock::new(ClockTtShard::new(per)))
        .collect()
}

#[derive(Clone, Default)]
pub struct TtColdState {
    pub base_run: Option<Arc<FrozenTtRun>>,
    pub runtime_runs: Vec<Arc<FrozenTtRun>>,
}

impl TtColdState {
    pub fn has_mounted_runs(&self) -> bool {
        self.base_run.is_some() || !self.runtime_runs.is_empty()
    }

    pub fn run_count(&self) -> usize {
        usize::from(self.base_run.is_some()) + self.runtime_runs.len()
    }

    pub fn total_entries(&self) -> usize {
        let mut n = self
            .base_run
            .as_ref()
            .map_or(0, |r| r.header.entry_count as usize);
        for r in &self.runtime_runs {
            n = n.saturating_add(r.header.entry_count as usize);
        }
        n
    }

    pub fn unique_file_bytes(&self) -> u64 {
        let mut bytes = self.base_run.as_ref().map_or(0, |r| r.handle.file_bytes);
        for r in &self.runtime_runs {
            bytes = bytes.saturating_add(r.handle.file_bytes);
        }
        bytes
    }

    pub fn collect_handles(&self) -> Vec<Arc<ColdSegmentHandle>> {
        let mut out = Vec::new();
        if let Some(ref b) = self.base_run {
            out.push(Arc::clone(&b.handle));
        }
        for r in &self.runtime_runs {
            out.push(Arc::clone(&r.handle));
        }
        out
    }

    pub fn lookup(&self, tt_hash: u128) -> Result<Option<TtRecord>, StorageError> {
        for r in self.runtime_runs.iter().rev() {
            if let Some(rec) = r.lookup(tt_hash)? {
                return Ok(Some(rec));
            }
        }
        if let Some(ref base) = self.base_run {
            return base.lookup(tt_hash);
        }
        Ok(None)
    }
}

#[derive(Debug, Default)]
pub struct Rdf12ColdCounters {
    pub freezes: AtomicU64,
    pub compactions: AtomicU64,
    pub block_reads: Arc<AtomicU64>,
    pub bloom_rejects: Arc<AtomicU64>,
}

/// 分层 `Snapshot::reifier_ix`：`hot_add` / `hot_del` + 不可变 `FrozenRixRun`（`RRX v1`）
#[derive(Default, Clone)]
pub struct TieredReifierIndex {
    pub hot_add: im::OrdSet<(u128, u64, u64)>,
    pub hot_del: im::OrdSet<(u128, u64, u64)>,
    pub cold_runs: Option<Arc<[Arc<FrozenRixRun>]>>,
    pub cold_total_len: usize,
}

impl TieredReifierIndex {
    pub fn cold_slice(&self) -> &[Arc<FrozenRixRun>] {
        self.cold_runs.as_deref().unwrap_or(&[])
    }

    pub fn cold_handles(&self) -> Vec<Arc<ColdSegmentHandle>> {
        self.cold_slice()
            .iter()
            .map(|r| Arc::clone(&r.handle))
            .collect()
    }

    pub fn hot_len(&self) -> usize {
        self.hot_add.len() + self.hot_del.len()
    }

    pub fn replace_cold_and_clear_hot(&mut self, runs: Vec<Arc<FrozenRixRun>>) {
        self.hot_add.clear();
        self.hot_del.clear();
        self.cold_total_len = runs.iter().map(|r| r.entry_count() as usize).sum();
        self.cold_runs = (!runs.is_empty()).then(|| runs.into());
    }

    fn try_cold_contains(
        &self,
        tt_hash: u128,
        reifier_id: u64,
        graph_id: u64,
    ) -> Result<bool, StorageError> {
        for r in self.cold_slice() {
            if r.contains(tt_hash, reifier_id, graph_id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn try_insert(
        &mut self,
        tt_hash: u128,
        reifier_id: u64,
        graph_id: u64,
    ) -> Result<(), StorageError> {
        let k = (tt_hash, reifier_id, graph_id);
        if self.hot_del.remove(&k).is_some() {
            return Ok(());
        }
        if self.hot_add.contains(&k) || self.try_cold_contains(tt_hash, reifier_id, graph_id)? {
            return Ok(());
        }
        self.hot_add.insert(k);
        Ok(())
    }

    pub fn try_remove(
        &mut self,
        tt_hash: u128,
        reifier_id: u64,
        graph_id: u64,
    ) -> Result<bool, StorageError> {
        let k = (tt_hash, reifier_id, graph_id);
        if self.hot_add.remove(&k).is_some() {
            return Ok(true);
        }
        if self.hot_del.contains(&k) {
            return Ok(false);
        }
        if self.try_cold_contains(tt_hash, reifier_id, graph_id)? {
            self.hot_del.insert(k);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn try_lookup_by_tt(&self, tt_hash: u128) -> Result<Vec<(u64, u64)>, StorageError> {
        let mut out = Vec::new();
        for r in self.cold_slice() {
            for (rid, gid) in r.lookup_tt(tt_hash)? {
                if !self.hot_del.contains(&(tt_hash, rid, gid)) {
                    out.push((rid, gid));
                }
            }
        }
        for &(th, rid, gid) in self
            .hot_add
            .range((tt_hash, 0, 0)..=(tt_hash, u64::MAX, u64::MAX))
        {
            if th == tt_hash {
                out.push((rid, gid));
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    pub fn has_entries(&self) -> Result<bool, StorageError> {
        if !self.hot_add.is_empty() {
            return Ok(true);
        }
        if self.cold_total_len == 0 {
            return Ok(false);
        }
        if self.cold_total_len > self.hot_del.len() {
            return Ok(true);
        }
        Ok(self.try_iter_all()?.next().transpose()?.is_some())
    }

    pub fn try_iter_all(&self) -> Result<TieredRixIter, StorageError> {
        let mut hot_vec: Vec<(u128, u64, u64)> = self.hot_add.iter().copied().collect();
        hot_vec.reverse();
        let mut cold_cursors: Vec<RrxRunCursor> =
            self.cold_slice().iter().map(|r| r.cursor()).collect();
        let mut heap = BinaryHeap::with_capacity(cold_cursors.len() + 1);
        if let Some(k) = hot_vec.pop() {
            heap.push(Reverse((k, usize::MAX)));
        }
        for (i, c) in cold_cursors.iter_mut().enumerate() {
            if let Some(k) = c.next_entry()? {
                heap.push(Reverse((k, i)));
            }
        }
        Ok(TieredRixIter {
            hot_rev: hot_vec,
            cold_cursors,
            hot_del: self.hot_del.clone(),
            heap,
            last_key: None,
        })
    }
}

pub(crate) type RixKey = (u128, u64, u64);

pub struct TieredRixIter {
    hot_rev: Vec<RixKey>,
    cold_cursors: Vec<RrxRunCursor>,
    hot_del: im::OrdSet<RixKey>,
    heap: BinaryHeap<Reverse<(RixKey, usize)>>,
    last_key: Option<RixKey>,
}

impl Iterator for TieredRixIter {
    type Item = Result<(u128, u64, u64), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(Reverse((k, src))) = self.heap.pop() {
            let push_res = if src == usize::MAX {
                self.hot_rev.pop().map(|nk| (nk, usize::MAX))
            } else {
                match self.cold_cursors[src].next_entry() {
                    Ok(opt) => opt.map(|nk| (nk, src)),
                    Err(e) => {
                        self.heap.clear();
                        return Some(Err(e));
                    }
                }
            };
            if let Some(item) = push_res {
                self.heap.push(Reverse(item));
            }
            if self.last_key == Some(k) || self.hot_del.contains(&k) {
                continue;
            }
            self.last_key = Some(k);
            return Some(Ok(k));
        }
        None
    }
}
