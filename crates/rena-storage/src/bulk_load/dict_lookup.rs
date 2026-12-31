//! `#224` Stage 2b 热表回填与倾斜桶并发切片（`512` 槽 L1 查找缓存 + `4 MiB` 切片粒度）。

use super::dict_bucket::{hash_k23_intra_bucket, BucketEmitCtx, BucketHashTable};
use super::dict_files::BucketLookupTable;
use super::slot_codec::{SlotRefSliceReader, SLOT_REF_REC_SIZE};
use super::worker_cache::SinkWriter;
use super::{lock_or_corrupt, run_parallel_pool};
use crate::error::StorageError;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) const SKEW_SLICE_BYTES: u64 = 4 * 1024 * 1024;
const L1_LOOKUP_SLOTS: usize = 512;
const L1_LOOKUP_MASK: usize = L1_LOOKUP_SLOTS - 1;

#[derive(Clone, Copy)]
struct L1Slot {
    k23: [u8; 23],
    valid: bool,
    id: u64,
}

const _: () = assert!(std::mem::size_of::<L1Slot>() == 32);

/// `512` 槽直接映射 `L1` 查找缓存（`16 KiB`），单次哈希同时服务 L1 与桶哈希表。
pub(crate) struct LookupL1Cache {
    slots: Box<[L1Slot; L1_LOOKUP_SLOTS]>,
}

impl LookupL1Cache {
    pub(crate) fn new() -> Self {
        let empty = L1Slot {
            k23: [0u8; 23],
            valid: false,
            id: 0,
        };
        Self {
            slots: vec![empty; L1_LOOKUP_SLOTS]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        }
    }

    #[inline]
    pub(crate) fn resolve_with<F>(&mut self, k23: &[u8; 23], lookup: F) -> Result<u64, StorageError>
    where
        F: FnOnce(&[u8; 23], usize) -> Option<u64>,
    {
        let h = hash_k23_intra_bucket(k23);
        let slot = &mut self.slots[h & L1_LOOKUP_MASK];
        if slot.valid && slot.k23 == *k23 {
            return Ok(slot.id);
        }
        let nid = lookup(k23, h).ok_or_else(|| {
            StorageError::DictMiss("bulk-load slot_ref key missing in bucket table".into())
        })?;
        *slot = L1Slot {
            k23: *k23,
            valid: true,
            id: nid,
        };
        Ok(nid)
    }
}

pub(crate) fn emit_inline_slot_refs(
    ctx: &BucketEmitCtx<'_>,
    btable: &BucketHashTable,
) -> Result<(), StorageError> {
    let mut sr = SlotRefSliceReader::open_all(ctx.slot_ref_path, 256 * 1024)?;
    let mut local_shards: Vec<Vec<u8>> = (0..ctx.join_shards)
        .map(|_| Vec::with_capacity(ctx.local_shard_init))
        .collect();
    let mut local_ng = HashSet::<u64>::new();
    let mut l1 = LookupL1Cache::new();
    while let Some((tidx, role, k23)) = sr.next_slot()? {
        let id = l1.resolve_with(&k23, |k, h| btable.get_id_with_hash(k, h))?;
        if role == 3 {
            local_ng.insert(id);
        }
        let j = ((tidx >> 32) as usize) & (ctx.join_shards - 1);
        let dst = &mut local_shards[j];
        if !dst.is_empty() && dst.len() + 17 > ctx.local_shard_flush {
            lock_or_corrupt(&ctx.join_writers[j], "quad_join")?.write_all(dst)?;
            dst.clear();
        }
        dst.extend_from_slice(&tidx.to_le_bytes());
        dst.push(role);
        dst.extend_from_slice(&id.to_le_bytes());
        if dst.len() >= ctx.local_shard_flush {
            lock_or_corrupt(&ctx.join_writers[j], "quad_join")?.write_all(dst)?;
            dst.clear();
        }
    }
    let _ = std::fs::remove_file(ctx.slot_ref_path);
    for (j, buf) in local_shards.into_iter().enumerate() {
        if !buf.is_empty() {
            lock_or_corrupt(&ctx.join_writers[j], "quad_join")?.write_all(&buf)?;
        }
    }
    if !local_ng.is_empty() {
        let mut ng = lock_or_corrupt(ctx.named_reg_acc, "named_reg_acc")?;
        for gid in local_ng {
            ng.insert(gid);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sweep_skewed_bucket(
    b: usize,
    b_fwd_path: &Path,
    slot_ref_path: &Path,
    fwd_rdr_cap: usize,
    lookup_threads: usize,
    join_shards: usize,
    local_shard_init: usize,
    local_shard_flush: usize,
    join_writers: &[Mutex<SinkWriter>],
    named_reg_acc: &Mutex<im::OrdSet<u64>>,
) -> Result<(), StorageError> {
    let sr_len = std::fs::metadata(slot_ref_path).map_or(0, |m| m.len());
    if sr_len == 0 {
        let _ = std::fs::remove_file(slot_ref_path);
        return Ok(());
    }
    if !sr_len.is_multiple_of(SLOT_REF_REC_SIZE as u64) {
        return Err(StorageError::Corruption(format!(
            "bulk-load skewed bucket {b} slot_refs 字节长 {sr_len} 非 {SLOT_REF_REC_SIZE} 整数倍"
        )));
    }
    let total_recs = sr_len / (SLOT_REF_REC_SIZE as u64);
    let slice_recs = (SKEW_SLICE_BYTES / (SLOT_REF_REC_SIZE as u64)).max(1);
    let mut slices = Vec::new();
    let mut start = 0u64;
    while start < total_recs {
        let end = (start + slice_recs).min(total_recs);
        slices.push((start, end));
        start = end;
    }
    let bmap = Arc::new(BucketLookupTable::load_readonly(b_fwd_path, fwd_rdr_cap)?);
    let bmap_ref = &bmap;
    run_parallel_pool(lookup_threads, slices, |(s_rec, e_rec)| {
        let mut sr = SlotRefSliceReader::open_range(slot_ref_path, s_rec, e_rec, 256 * 1024)?;
        let mut local_shards: Vec<Vec<u8>> = (0..join_shards)
            .map(|_| Vec::with_capacity(local_shard_init))
            .collect();
        let mut local_ng = HashSet::<u64>::new();
        let mut l1 = LookupL1Cache::new();
        while let Some((tidx, role, k23)) = sr.next_slot()? {
            let id = l1.resolve_with(&k23, |k, h| bmap_ref.get_with_hash(k, h))?;
            if role == 3 {
                local_ng.insert(id);
            }
            let j = ((tidx >> 32) as usize) & (join_shards - 1);
            let dst = &mut local_shards[j];
            if !dst.is_empty() && dst.len() + 17 > local_shard_flush {
                lock_or_corrupt(&join_writers[j], "quad_join")?.write_all(dst)?;
                dst.clear();
            }
            dst.extend_from_slice(&tidx.to_le_bytes());
            dst.push(role);
            dst.extend_from_slice(&id.to_le_bytes());
            if dst.len() >= local_shard_flush {
                lock_or_corrupt(&join_writers[j], "quad_join")?.write_all(dst)?;
                dst.clear();
            }
        }
        for (j, buf) in local_shards.into_iter().enumerate() {
            if !buf.is_empty() {
                lock_or_corrupt(&join_writers[j], "quad_join")?.write_all(&buf)?;
            }
        }
        if !local_ng.is_empty() {
            let mut ng = lock_or_corrupt(named_reg_acc, "named_reg_acc")?;
            for gid in local_ng {
                ng.insert(gid);
            }
        }
        Ok(())
    })?;
    let _ = std::fs::remove_file(slot_ref_path);
    Ok(())
}
