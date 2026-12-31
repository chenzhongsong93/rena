#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#191` 5 阶段无锁 I/O 词典微冻结 / `major_compact` 与 Cut-Consistent Checkpoint 协同
//!
//! 严格遵守全局静态无环锁序：
//! `checkpoint_lock -> freeze_lock -> commit_lock -> dict_freeze_lock`
//! `-> (forward_hot[i] -> str_index_hot[j] -> strs -> next_ordinal -> generation -> dirty_slots[k] -> pending_ckpt_fwd_delta)`
//! `-> 叶锁 (forward_cache / str_index_cache / strings_cache / page_cache / decode_memo / cold_dict)`

#[cfg(not(target_arch = "wasm32"))]
use crate::cold::lifecycle::compute_page_store_digest;
use crate::error::StorageError;
use crate::node::dict_cold::builder::{
    build_rdic_to_tmp, FwdMergeInput, RdicBuildMeta, StrMergeInput,
};
use crate::node::dict_cold::dirty_spill::{
    merge_dirty_stream, DirtyMergeInput, DirtySpillRec, FrozenDirtyRun,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::node::dict_cold::lifecycle::{
    checkpoint_rdi_paths, cleanup_obsolete_checkpoint_rdi, compute_str_prefix_digest,
};
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::node::dict_cold::{DictColdState, DICT_TOMBSTONE_SENTINEL};
use crate::node::slot_codec;
use crate::node::str_store::StrLoc;
use crate::node::{
    enc_shard, lock, read, write, NodeStore, PendingCkptFwdEntry, FLAG_TOMBSTONE, NODE_LOCK_SHARDS,
};
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};
use rena_rdf::dict::TermId;
use rena_rdf::encoded::EncodedTerm;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use super::runtime_freeze::maybe_dict_freeze_impl;

/// `checkpoint_locked()` 在 Phase 1 锁 `dict_freeze_lock` 后采集的精确物理断点包
pub(crate) struct CheckpointDictCut {
    pub(crate) covered_nodes_pages: u32,
    pub(crate) covered_next_ordinal: u32,
    pub(crate) covered_generation: u32,
    pub(crate) covered_str_len: u64,
    pub(crate) nodes_digest: u64,
    pub(crate) str_digest: u64,
    pub(crate) base_run_was_none: bool,
    pub(crate) open_loaded_fwd: Vec<([u8; 40], TermId)>,
    pub(crate) has_pending_fwd: bool,
    pub(crate) exact_prune_fwd: Vec<(EncodedTerm, u64)>,
    pub(crate) str_cut: Vec<(u128, StrLoc)>,
    pub(crate) str_shard_cutoff: [u64; NODE_LOCK_SHARDS],
    pub(crate) old_state: Arc<DictColdState>,
    pub(crate) retired_dirty_runs: Vec<Arc<FrozenDirtyRun>>,
}

pub(crate) struct PendingCheckpointRdi {
    pub(crate) seq: u64,
    pub(crate) tmp_path: PathBuf,
    pub(crate) final_path: PathBuf,
    pub(crate) super_gen: u64,
    pub(crate) cut: CheckpointDictCut,
}

impl CheckpointDictCut {
    pub(crate) fn is_completely_empty(&self) -> bool {
        self.old_state.base_run.is_none()
            && self.old_state.ckpt_extra_runs.is_empty()
            && self.old_state.runtime_runs.is_empty()
            && self.open_loaded_fwd.is_empty()
            && !self.has_pending_fwd
            && self.str_cut.is_empty()
            && self.covered_nodes_pages <= 1
            && self.covered_str_len == 0
    }
}

/// 在已持有 `dict_freeze_lock` 下执行 `NodeStore::flush` 核心：
/// 将本次成功持久化的 `dirty_slots` 按 `EncodedTerm` 保留最大 `dirty_seq` 合入 `pending_ckpt_fwd_delta`，
/// 返回本轮已刷盘记录、当前 `next_ordinal` 与 `generation`。
pub(crate) fn flush_nodes_core(
    store: &NodeStore,
    _freeze_guard: &MutexGuard<'_, ()>,
) -> Result<(u32, u32, Vec<Arc<FrozenDirtyRun>>), StorageError> {
    let old_dirty_runs = Arc::clone(&*read(&store.dirty_cold_runs)?).to_vec();
    let mut hot_recs: Vec<DirtySpillRec> = Vec::new();
    let mut flushed_seqs_by_shard: [Vec<(u32, u64)>; NODE_LOCK_SHARDS] =
        std::array::from_fn(|_| Vec::new());
    for (shard_idx, shard) in store.dirty_slots.iter().enumerate() {
        let guard = read(&shard.0)?;
        if guard.is_empty() {
            continue;
        }
        let shard_seqs = &mut flushed_seqs_by_shard[shard_idx];
        shard_seqs.reserve(guard.len());
        hot_recs.reserve(guard.len());
        for (&ordinal, &(id, flags, ref enc, dirty_seq, _hot_seq, str_off)) in guard.iter() {
            hot_recs.push((ordinal, id, flags, str_off, enc.to_bytes()));
            shard_seqs.push((ordinal, dirty_seq));
        }
    }
    hot_recs.sort_unstable_by_key(|r| r.0);
    lock(&store.strs)?.sync()?;
    store.sync_tt_rix()?;
    if store.fail_next_page_write.swap(false, Ordering::SeqCst) {
        return Err(StorageError::Io(std::io::Error::other(
            "injected nodes.dat page write failure",
        )));
    }
    let existing_pages = store.pages.page_count()?;
    let mut inputs: Vec<(u16, DirtyMergeInput<'_>)> = Vec::new();
    for (i, r) in old_dirty_runs.iter().enumerate() {
        inputs.push((10 + i as u16, DirtyMergeInput::Cold(r.cursor())));
    }
    if !hot_recs.is_empty() {
        inputs.push((100, DirtyMergeInput::Slice(&hot_recs)));
    }
    let slot_ver = store.slot_version;
    let rec_size = slot_ver.record_size();
    let body_len = PAGE_SIZE - PAGE_HEADER_SIZE;
    let mut cur_pid: Option<u64> = None;
    let mut cur_body = vec![0u8; body_len];
    merge_dirty_stream(inputs, |(ordinal, id, flags, str_off, enc_bytes)| {
        let (pid, slot) = slot_ver.slot_location(ordinal)?;
        let slot_usize = usize::from(
            u8::try_from(slot)
                .map_err(|_| StorageError::Corruption("node slot index exceeds u8".into()))?,
        );
        if cur_pid != Some(pid) {
            if let Some(prev_pid) = cur_pid {
                store.pages.write_page(prev_pid, &cur_body)?;
            }
            if pid < existing_pages {
                let page = store.pages.read_page(pid)?;
                slot_ver.validate_page_trailer(&page[..])?;
                cur_body.copy_from_slice(&page[PAGE_HEADER_SIZE..]);
            } else {
                cur_body.fill(0);
            }
            cur_pid = Some(pid);
        }
        let off = slot_usize * rec_size;
        slot_codec::encode_slot(
            slot_ver,
            ordinal,
            id,
            flags,
            &EncodedTerm::from_bytes(&enc_bytes),
            str_off,
            &mut cur_body[off..off + rec_size],
        )?;
        Ok(())
    })?;
    if let Some(last_pid) = cur_pid {
        store.pages.write_page(last_pid, &cur_body)?;
    }
    drop(cur_body);
    drop(hot_recs);
    let covered_next_ordinal = *lock(&store.next_ordinal)?;
    let covered_generation = *lock(&store.generation)?;
    NodeStore::write_header_versioned(
        &store.pages,
        slot_ver as u16,
        covered_next_ordinal,
        covered_generation,
    )?;
    store.pages.sync()?;
    store.page_epoch.fetch_add(1, Ordering::SeqCst);
    for shard in store.page_cache.iter() {
        write(&shard.0)?.clear();
    }
    if !old_dirty_runs.is_empty() {
        *write(&store.dirty_cold_runs)? = Arc::from([]);
        store.dirty_cold_count.store(0, Ordering::Release);
        store.dirty_cold_bytes.store(0, Ordering::Release);
        store.dirty_cold_epoch.fetch_add(1, Ordering::SeqCst);
    }
    let mut total_removed = 0usize;
    for (shard_idx, items) in flushed_seqs_by_shard.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        let mut shard_moved: Vec<(EncodedTerm, PendingCkptFwdEntry)> = Vec::new();
        let mut overwritten_ordinals: Vec<(u32, u64)> = Vec::new();
        {
            let mut guard = write(&store.dirty_slots[shard_idx].0)?;
            for (ordinal, expected_seq) in items {
                if guard.get(&ordinal).is_some_and(|e| e.3 == expected_seq) {
                    if let Some((id, flags, enc, dirty_seq, hot_seq, _str_off)) =
                        guard.remove(&ordinal)
                    {
                        total_removed += 1;
                        let val = if flags & FLAG_TOMBSTONE != 0 {
                            None
                        } else {
                            Some(id)
                        };
                        shard_moved.push((
                            enc,
                            PendingCkptFwdEntry {
                                val,
                                dirty_seq,
                                hot_seq,
                            },
                        ));
                    }
                } else {
                    overwritten_ordinals.push((ordinal, expected_seq));
                }
            }
            shrink_map_if_sparse(&mut guard);
        }
        for (ordinal, expected_seq) in overwritten_ordinals {
            let (pid, slot) = slot_ver.slot_location(ordinal)?;
            let page = store.pages.read_page(pid)?;
            slot_ver.validate_page_trailer(&page[..])?;
            let off = PAGE_HEADER_SIZE + slot as usize * rec_size;
            let (id, flags, enc) =
                match slot_codec::decode_slot(slot_ver, ordinal, &page[off..off + rec_size])? {
                    Some(dec) => (dec.id, dec.flags, dec.enc),
                    None => (0, 0, EncodedTerm::from_bytes(&[0u8; 40])),
                };
            let val = if flags & FLAG_TOMBSTONE != 0 {
                None
            } else {
                Some(id)
            };
            shard_moved.push((
                enc,
                PendingCkptFwdEntry {
                    val,
                    dirty_seq: expected_seq,
                    hot_seq: 0,
                },
            ));
        }
        if !shard_moved.is_empty() {
            let mut pending = lock(&store.pending_ckpt_fwd_delta)?;
            for (enc, entry) in shard_moved {
                pending
                    .entry(enc)
                    .and_modify(|cur| {
                        if entry.dirty_seq > cur.dirty_seq {
                            *cur = entry.clone();
                        }
                    })
                    .or_insert(entry);
            }
        }
    }
    if total_removed > 0 {
        store.dirty_count.fetch_sub(total_removed, Ordering::AcqRel);
    }
    if !old_dirty_runs.is_empty() {
        for r in &old_dirty_runs {
            r.handle.set_retire_on_drop(true);
            r.handle.mark_retired();
        }
    }
    Ok((covered_next_ordinal, covered_generation, old_dirty_runs))
}

#[inline]
fn is_str_loc_covered(
    loc: StrLoc,
    covered_str_len: u64,
    is_v8: bool,
) -> Result<bool, StorageError> {
    if is_v8 && loc.len == 0 {
        Ok(loc.offset < covered_str_len)
    } else {
        Ok(loc.record_end_for(is_v8)? <= covered_str_len)
    }
}

/// 采样 checkpoint 时点的一致词典 Cut（先 `str_index_hot` 后 `forward_hot`）
#[allow(dead_code)]
pub(crate) fn flush_and_collect_cut(
    store: &NodeStore,
    freeze_guard: &MutexGuard<'_, ()>,
) -> Result<CheckpointDictCut, StorageError> {
    flush_and_collect_cut_opts(store, freeze_guard, true)
}

pub(crate) fn flush_and_collect_cut_opts(
    store: &NodeStore,
    freeze_guard: &MutexGuard<'_, ()>,
    compute_digests: bool,
) -> Result<CheckpointDictCut, StorageError> {
    let (covered_next_ordinal, covered_generation, retired_dirty_runs) =
        flush_nodes_core(store, freeze_guard)?;
    let covered_str_len = {
        let mut strs = lock(&store.strs)?;
        strs.sync()?;
        strs.durable_len()
    };
    let pages_u64 = store.pages.page_count()?;
    let covered_nodes_pages = u32::try_from(pages_u64)
        .map_err(|_| StorageError::Corruption("nodes.dat page count exceeds u32".into()))?;
    #[cfg(not(target_arch = "wasm32"))]
    let (nodes_digest, str_digest) = if compute_digests {
        (
            compute_page_store_digest(&store.pages, covered_nodes_pages)?,
            compute_str_prefix_digest(&store.dict_dir.join("str_store.dat"), covered_str_len)?,
        )
    } else {
        (0u64, 0u64)
    };
    #[cfg(target_arch = "wasm32")]
    let (nodes_digest, str_digest) = {
        let _ = compute_digests;
        (0u64, 0u64)
    };

    let old_state = Arc::clone(&*read(&store.cold_dict)?);
    let base_run_was_none = old_state.base_run.is_none() && old_state.ckpt_extra_runs.is_empty();

    let mut str_shard_cutoff = [0u64; NODE_LOCK_SHARDS];
    let mut str_cut = Vec::new();
    for (j, shard) in store.str_index_hot.iter().enumerate() {
        let guard = read(shard)?;
        str_shard_cutoff[j] = guard.seq;
        for (&hash, &(loc, _, persist_cold)) in guard.map.iter() {
            if is_str_loc_covered(loc, covered_str_len, store.is_v8_dict)?
                && (!store.is_v8_dict || persist_cold)
            {
                str_cut.push((hash, loc));
            }
        }
    }
    str_cut.sort_unstable_by_key(|a| a.0.to_be_bytes());

    let mut open_loaded_fwd = Vec::new();
    let mut hot_candidates = Vec::new();
    for shard in store.forward_hot.iter() {
        let guard = read(shard)?;
        for (enc, &(opt_id, hot_seq)) in guard.map.iter() {
            if base_run_was_none && hot_seq == 0 {
                let val = opt_id.unwrap_or(DICT_TOMBSTONE_SENTINEL);
                open_loaded_fwd.push((enc.to_bytes(), val));
            } else {
                hot_candidates.push((enc.clone(), hot_seq));
            }
        }
    }
    if base_run_was_none {
        open_loaded_fwd.sort_unstable_by_key(|a| a.0);
    }

    let (has_pending_fwd, exact_prune_fwd) = {
        let pending = lock(&store.pending_ckpt_fwd_delta)?;
        let mut exact = Vec::with_capacity(hot_candidates.len().min(pending.len()));
        for (enc, hseq) in hot_candidates {
            if pending.get(&enc).is_some_and(|entry| entry.hot_seq == hseq) {
                exact.push((enc, hseq));
            }
        }
        (!pending.is_empty(), exact)
    };

    Ok(CheckpointDictCut {
        covered_nodes_pages,
        covered_next_ordinal,
        covered_generation,
        covered_str_len,
        nodes_digest,
        str_digest,
        base_run_was_none,
        open_loaded_fwd,
        has_pending_fwd,
        exact_prune_fwd,
        str_cut,
        str_shard_cutoff,
        old_state,
        retired_dirty_runs,
    })
}

/// Phase 1：写出同步到位的 `cold_dict_c<new_gen>_<seq>.rdi.tmp`（尚不改名，也不清 `pending_ckpt_fwd_delta`）
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn build_checkpoint_dict_tmp(
    store: &NodeStore,
    super_gen: u64,
    _freeze_guard: &MutexGuard<'_, ()>,
    cut: &mut CheckpointDictCut,
) -> Result<(u64, PathBuf, PathBuf), StorageError> {
    let seq = store.dict_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_path, final_path) = checkpoint_rdi_paths(&store.dict_dir, super_gen, seq);
    let merged_delta_fwd = {
        let pending = lock(&store.pending_ckpt_fwd_delta)?;
        let mut merged = Vec::with_capacity(pending.len());
        for (enc, entry) in pending.iter() {
            let val = entry.val.unwrap_or(DICT_TOMBSTONE_SENTINEL);
            merged.push((enc.to_bytes(), val));
        }
        merged.sort_unstable_by_key(|a| a.0);
        merged
    };
    let mut fwd_inputs: Vec<(u16, FwdMergeInput<'_>)> = Vec::new();
    if let Some(ref b) = cut.old_state.base_run {
        fwd_inputs.push((0, FwdMergeInput::Cold(b.fwd_cursor()?)));
    }
    if !cut.open_loaded_fwd.is_empty() {
        fwd_inputs.push((10, FwdMergeInput::Slice(&cut.open_loaded_fwd)));
    }
    for (i, r) in cut.old_state.runtime_runs.iter().enumerate() {
        fwd_inputs.push((20 + i as u16, FwdMergeInput::Cold(r.fwd_cursor()?)));
    }
    if !merged_delta_fwd.is_empty() {
        fwd_inputs.push((100, FwdMergeInput::Slice(&merged_delta_fwd)));
    }

    let mut str_inputs: Vec<(u16, StrMergeInput<'_>)> = Vec::new();
    if let Some(ref b) = cut.old_state.base_run {
        str_inputs.push((0, StrMergeInput::Cold(b.str_cursor()?)));
    }
    for (i, r) in cut.old_state.runtime_runs.iter().enumerate() {
        str_inputs.push((20 + i as u16, StrMergeInput::Cold(r.str_cursor()?)));
    }
    if !cut.str_cut.is_empty() {
        str_inputs.push((100, StrMergeInput::Slice(&cut.str_cut)));
    }

    let meta = RdicBuildMeta {
        checkpoint_bound: true,
        inline_scalars: store.inline_scalars,
        sync_file: true,
        super_gen,
        salt: store.salt,
        covered_nodes_pages: cut.covered_nodes_pages,
        covered_next_ordinal: cut.covered_next_ordinal,
        covered_generation: cut.covered_generation,
        covered_str_len: cut.covered_str_len,
        nodes_digest: cut.nodes_digest,
        str_digest: cut.str_digest,
    };
    build_rdic_to_tmp(&tmp_path, &meta, fwd_inputs, str_inputs)?;
    drop(merged_delta_fwd);
    cut.open_loaded_fwd = Vec::new();
    cut.str_cut = Vec::new();
    Ok((seq, tmp_path, final_path))
}

/// Phase 4 (`superblock.sync()` 成功后)：激活 `cold_dict_c<new_gen>_<seq>.rdi`、
/// 精确集合剪枝 `forward_hot` / 分片剪枝 `str_index_hot` 并安全清理旧 `.rdi`。
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub(crate) fn mount_checkpoint_dict_after_sync(
    store: &NodeStore,
    pending: PendingCheckpointRdi,
    freeze_guard: &MutexGuard<'_, ()>,
) -> Result<Arc<DictColdState>, StorageError> {
    std::fs::rename(&pending.tmp_path, &pending.final_path)?;
    let new_base = Arc::new(FrozenDictRun::open_file(
        &pending.final_path,
        store.dict_cold_opts.cold_read_mode,
        store.dict_cold_opts.cold_cache_max_bytes,
        true,
        pending.super_gen,
        pending.seq,
        false,
        Arc::clone(&store.dict_cold_counters.bloom_rejects),
        Arc::clone(&store.dict_cold_counters.block_reads),
    )?);
    let old_state = apply_checkpoint_dict_runs(
        store,
        &pending.cut,
        Some(new_base),
        Vec::new(),
        true,
        freeze_guard,
    )?;
    for h in old_state.unique_handles() {
        h.set_retire_on_drop(true);
        h.mark_retired();
    }
    Ok(old_state)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn apply_checkpoint_dict_runs(
    store: &NodeStore,
    cut: &CheckpointDictCut,
    new_base: Option<Arc<FrozenDictRun>>,
    new_ckpt_extra: Vec<Arc<FrozenDictRun>>,
    prune_hot: bool,
    _freeze_guard: &MutexGuard<'_, ()>,
) -> Result<Arc<DictColdState>, StorageError> {
    let new_state = Arc::new(DictColdState {
        base_run: new_base,
        ckpt_extra_runs: new_ckpt_extra,
        runtime_runs: Vec::new(),
    });
    let old_state = {
        let mut cd = write(&store.cold_dict)?;
        std::mem::replace(&mut *cd, new_state)
    };
    store.cold_dict_epoch.fetch_add(1, Ordering::SeqCst);
    store.forward_cache_epoch.fetch_add(1, Ordering::SeqCst);
    store.str_index_cache_epoch.fetch_add(1, Ordering::SeqCst);
    for shard in store.forward_cache.iter() {
        write(shard)?.clear();
    }
    for shard in store.str_index_cache.iter() {
        write(shard)?.clear();
    }
    *lock(&store.pending_ckpt_fwd_delta)? = HashMap::new();
    if !prune_hot {
        return Ok(old_state);
    }

    let mut by_shard: [Vec<(EncodedTerm, u64)>; NODE_LOCK_SHARDS] =
        std::array::from_fn(|_| Vec::new());
    for (enc, hseq) in &cut.exact_prune_fwd {
        by_shard[enc_shard(enc)].push((enc.clone(), *hseq));
    }
    let mut fwd_removed = 0usize;
    for (s, items) in by_shard.into_iter().enumerate() {
        if items.is_empty() && !cut.base_run_was_none {
            continue;
        }
        let mut shard = write(&store.forward_hot[s])?;
        for (enc, target_seq) in items {
            if shard
                .map
                .get(&enc)
                .is_some_and(|&(_, cur_seq)| cur_seq == target_seq)
            {
                shard.map.remove(&enc);
                fwd_removed += 1;
            }
        }
        if cut.base_run_was_none {
            let before = shard.map.len();
            shard.map.retain(|_, &mut (_, cur_seq)| cur_seq != 0);
            fwd_removed += before - shard.map.len();
        }
        shrink_map_if_sparse(&mut shard.map);
    }
    if fwd_removed > 0 {
        store
            .forward_hot_count
            .fetch_sub(fwd_removed, Ordering::Relaxed);
    }

    let covered_str_len = cut.covered_str_len;
    let mut str_removed = 0usize;
    for (j, shard_lock) in store.str_index_hot.iter().enumerate() {
        let cutoff = cut.str_shard_cutoff[j];
        let mut shard = write(shard_lock)?;
        let before = shard.map.len();
        shard.map.retain(|_, &mut (loc, seq, _)| {
            let in_cut =
                is_str_loc_covered(loc, covered_str_len, store.is_v8_dict).unwrap_or(false);
            !(in_cut && seq <= cutoff)
        });
        str_removed += before - shard.map.len();
        shrink_map_if_sparse(&mut shard.map);
    }
    if str_removed > 0 {
        store
            .str_index_hot_count
            .fetch_sub(str_removed, Ordering::Relaxed);
    }
    Ok(old_state)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn finalize_retired_checkpoint_dict(
    dir: &Path,
    current_gen: u64,
    keep_path: Option<&Path>,
    old_state: Arc<DictColdState>,
) {
    drop(old_state);
    cleanup_obsolete_checkpoint_rdi(dir, current_gen, keep_path);
}

pub(crate) fn shrink_map_if_sparse<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    if map.is_empty() {
        *map = HashMap::new();
    } else if map.capacity() > 64 && map.len().saturating_mul(4) < map.capacity() {
        map.shrink_to_fit();
    }
}
