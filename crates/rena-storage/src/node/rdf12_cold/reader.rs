#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` RDF 1.2 冷层读路径：`FrozenTtRun`（`RTT v1`）与 `FrozenRixRun`（`RRX v1`）

use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::region_may_contain;
use crate::node::rdf12_cold::format::{
    block_entry_count, decode_rrx_block, decode_rtt_block, hash_u128_key, rrx_key_at, u128_at,
    u64_at, validate_meta, Rdf12Header, BLK_HDR_SIZE, RRX_BLOCK_CAP, RRX_DIR_SIZE, RRX_REC_SIZE,
    RRX_SPEC, RTT_BLOCK_CAP, RTT_DIR_SIZE, RTT_REC_SIZE, RTT_SPEC,
};
use crate::node::tt_store::TtRecord;
use std::cmp::Ordering;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

pub struct FrozenTtRun {
    pub handle: Arc<ColdSegmentHandle>,
    pub header: Rdf12Header,
    block_reads: Arc<AtomicU64>,
    bloom_rejects: Arc<AtomicU64>,
}

pub struct FrozenRixRun {
    pub handle: Arc<ColdSegmentHandle>,
    pub header: Rdf12Header,
    block_reads: Arc<AtomicU64>,
    bloom_rejects: Arc<AtomicU64>,
}

pub struct RttRunCursor {
    run: Arc<FrozenTtRun>,
    bidx: u32,
    in_idx: usize,
    cur: Vec<(u128, TtRecord)>,
}

pub struct RrxRunCursor {
    run: Arc<FrozenRixRun>,
    bidx: u32,
    in_idx: usize,
    cur: Vec<(u128, u64, u64)>,
}

impl FrozenTtRun {
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub fn open_file(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
        is_checkpoint_bound: bool,
        super_gen: u64,
        seq: u64,
        retire_on_drop: bool,
        block_reads: Arc<AtomicU64>,
        bloom_rejects: Arc<AtomicU64>,
    ) -> Result<Self, StorageError> {
        let region = ColdRegion::open(path, mode, cache_max_bytes)?;
        let header = validate_meta(&region, &RTT_SPEC)?;
        let len = region.len();
        let handle = Arc::new(ColdSegmentHandle::new(
            path.to_path_buf(),
            region,
            len,
            is_checkpoint_bound,
            super_gen,
            seq,
            retire_on_drop,
        ));
        Ok(Self {
            handle,
            header,
            block_reads,
            bloom_rejects,
        })
    }

    pub fn lookup(&self, tt_hash: u128) -> Result<Option<TtRecord>, StorageError> {
        if self.header.entry_count == 0 {
            return Ok(None);
        }
        let region = self.handle.region()?;
        let mut scratch = Vec::new();
        let (lo_h, hi_h) = hash_u128_key(tt_hash);
        if !region_may_contain(
            region,
            self.header.bloom_off,
            self.header.bloom_blocks,
            lo_h,
            hi_h,
            &mut scratch,
        )? {
            self.bloom_rejects.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(None);
        }
        let (mut lo, mut hi) = (0u32, self.header.block_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let doff = self.header.dir_off + (mid as u64) * (RTT_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RTT_DIR_SIZE, &mut scratch)?;
            let (first, last, boff) = (u128_at(d, 0), u128_at(d, 16), u64_at(d, 32));
            if tt_hash < first {
                hi = mid;
            } else if tt_hash > last {
                lo = mid + 1;
            } else {
                let cnt = block_entry_count(self.header.entry_count, mid, RTT_BLOCK_CAP);
                let blk =
                    region.read_slice_or(boff, BLK_HDR_SIZE + cnt * RTT_REC_SIZE, &mut scratch)?;
                self.block_reads.fetch_add(1, AtomicOrdering::Relaxed);
                let recs = decode_rtt_block(blk, cnt)?;
                return Ok(recs
                    .binary_search_by_key(&tt_hash, |r| r.0)
                    .ok()
                    .map(|i| recs[i].1));
            }
        }
        Ok(None)
    }

    pub fn cursor(self: &Arc<Self>) -> RttRunCursor {
        RttRunCursor {
            run: Arc::clone(self),
            bidx: 0,
            in_idx: 0,
            cur: Vec::new(),
        }
    }
}

impl RttRunCursor {
    pub fn next_entry(&mut self) -> Result<Option<(u128, TtRecord)>, StorageError> {
        while self.in_idx >= self.cur.len() {
            if self.bidx >= self.run.header.block_count {
                return Ok(None);
            }
            let idx = self.bidx;
            self.bidx += 1;
            let region = self.run.handle.region()?;
            let mut scratch = Vec::new();
            let doff = self.run.header.dir_off + (idx as u64) * (RTT_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RTT_DIR_SIZE, &mut scratch)?;
            let boff = u64_at(d, 32);
            let cnt = block_entry_count(self.run.header.entry_count, idx, RTT_BLOCK_CAP);
            let blk =
                region.read_slice_or(boff, BLK_HDR_SIZE + cnt * RTT_REC_SIZE, &mut scratch)?;
            self.cur = decode_rtt_block(blk, cnt)?;
            self.in_idx = 0;
        }
        let rec = self.cur[self.in_idx];
        self.in_idx += 1;
        Ok(Some(rec))
    }
}

impl FrozenRixRun {
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub fn open_file(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
        is_checkpoint_bound: bool,
        super_gen: u64,
        seq: u64,
        retire_on_drop: bool,
        block_reads: Arc<AtomicU64>,
        bloom_rejects: Arc<AtomicU64>,
    ) -> Result<Self, StorageError> {
        let region = ColdRegion::open(path, mode, cache_max_bytes)?;
        let header = validate_meta(&region, &RRX_SPEC)?;
        let len = region.len();
        let handle = Arc::new(ColdSegmentHandle::new(
            path.to_path_buf(),
            region,
            len,
            is_checkpoint_bound,
            super_gen,
            seq,
            retire_on_drop,
        ));
        Ok(Self {
            handle,
            header,
            block_reads,
            bloom_rejects,
        })
    }

    pub fn entry_count(&self) -> u64 {
        self.header.entry_count
    }

    pub fn contains(
        &self,
        tt_hash: u128,
        reifier_id: u64,
        graph_id: u64,
    ) -> Result<bool, StorageError> {
        if self.header.entry_count == 0 {
            return Ok(false);
        }
        let region = self.handle.region()?;
        let mut scratch = Vec::new();
        let (lo_h, hi_h) = hash_u128_key(tt_hash);
        if !region_may_contain(
            region,
            self.header.bloom_off,
            self.header.bloom_blocks,
            lo_h,
            hi_h,
            &mut scratch,
        )? {
            self.bloom_rejects.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(false);
        }
        let key = (tt_hash, reifier_id, graph_id);
        let (mut lo, mut hi) = (0u32, self.header.block_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let doff = self.header.dir_off + (mid as u64) * (RRX_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RRX_DIR_SIZE, &mut scratch)?;
            let (first, last, boff) = (rrx_key_at(d, 0), rrx_key_at(d, 32), u64_at(d, 64));
            if key < first {
                hi = mid;
            } else if key > last {
                lo = mid + 1;
            } else {
                let cnt = block_entry_count(self.header.entry_count, mid, RRX_BLOCK_CAP);
                let blk =
                    region.read_slice_or(boff, BLK_HDR_SIZE + cnt * RRX_REC_SIZE, &mut scratch)?;
                self.block_reads.fetch_add(1, AtomicOrdering::Relaxed);
                let recs = decode_rrx_block(blk, cnt)?;
                return Ok(recs.binary_search(&key).is_ok());
            }
        }
        Ok(false)
    }

    pub fn lookup_tt(&self, tt_hash: u128) -> Result<Vec<(u64, u64)>, StorageError> {
        if self.header.entry_count == 0 {
            return Ok(Vec::new());
        }
        let region = self.handle.region()?;
        let mut scratch = Vec::new();
        let (lo_h, hi_h) = hash_u128_key(tt_hash);
        if !region_may_contain(
            region,
            self.header.bloom_off,
            self.header.bloom_blocks,
            lo_h,
            hi_h,
            &mut scratch,
        )? {
            self.bloom_rejects.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Vec::new());
        }
        let (mut lo, mut hi) = (0u32, self.header.block_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let doff = self.header.dir_off + (mid as u64) * (RRX_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RRX_DIR_SIZE, &mut scratch)?;
            let last_tt = u128_at(d, 32);
            if last_tt < tt_hash {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut out = Vec::new();
        for bidx in lo..self.header.block_count {
            let doff = self.header.dir_off + (bidx as u64) * (RRX_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RRX_DIR_SIZE, &mut scratch)?;
            let (first_tt, boff) = (u128_at(d, 0), u64_at(d, 64));
            if first_tt > tt_hash {
                break;
            }
            let cnt = block_entry_count(self.header.entry_count, bidx, RRX_BLOCK_CAP);
            let blk =
                region.read_slice_or(boff, BLK_HDR_SIZE + cnt * RRX_REC_SIZE, &mut scratch)?;
            self.block_reads.fetch_add(1, AtomicOrdering::Relaxed);
            let recs = decode_rrx_block(blk, cnt)?;
            let idx = recs.partition_point(|r| r.0.cmp(&tt_hash) == Ordering::Less);
            for r in &recs[idx..] {
                if r.0 != tt_hash {
                    break;
                }
                out.push((r.1, r.2));
            }
        }
        Ok(out)
    }

    pub fn cursor(self: &Arc<Self>) -> RrxRunCursor {
        RrxRunCursor {
            run: Arc::clone(self),
            bidx: 0,
            in_idx: 0,
            cur: Vec::new(),
        }
    }
}

impl RrxRunCursor {
    pub fn next_entry(&mut self) -> Result<Option<(u128, u64, u64)>, StorageError> {
        while self.in_idx >= self.cur.len() {
            if self.bidx >= self.run.header.block_count {
                return Ok(None);
            }
            let idx = self.bidx;
            self.bidx += 1;
            let region = self.run.handle.region()?;
            let mut scratch = Vec::new();
            let doff = self.run.header.dir_off + (idx as u64) * (RRX_DIR_SIZE as u64);
            let d = region.read_slice_or(doff, RRX_DIR_SIZE, &mut scratch)?;
            let boff = u64_at(d, 64);
            let cnt = block_entry_count(self.run.header.entry_count, idx, RRX_BLOCK_CAP);
            let blk =
                region.read_slice_or(boff, BLK_HDR_SIZE + cnt * RRX_REC_SIZE, &mut scratch)?;
            self.cur = decode_rrx_block(blk, cnt)?;
            self.in_idx = 0;
        }
        let rec = self.cur[self.in_idx];
        self.in_idx += 1;
        Ok(Some(rec))
    }
}
