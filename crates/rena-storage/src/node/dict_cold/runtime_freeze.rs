#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#191` 运行期 5 阶段无锁 I/O `minor_freeze(e*.rdi)` 与 `major_compact`

use crate::error::StorageError;
use crate::node::dict_cold::builder::{
    build_rdic_file, FwdMergeInput, RdicBuildMeta, StrMergeInput,
};
use crate::node::dict_cold::builder_v2::{build_rdic_v2_file, RdicV2BuildOpts};
use crate::node::dict_cold::dirty_spill::{
    build_dirty_spill_file, runtime_rdl_paths, DirtyMergeInput, DirtySpillRec, FrozenDirtyRun,
    CDLT_VERSION, CDLT_VERSION_V2, MAX_DIRTY_COLD_RUNS,
};
use crate::node::dict_cold::freeze::shrink_map_if_sparse;
use crate::node::dict_cold::lifecycle::runtime_rdi_paths;
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::node::dict_cold::{DictColdState, DICT_TOMBSTONE_SENTINEL, MAX_DICT_COLD_RUNS};
use crate::node::{enc_shard, read, write, NodeStore, NODE_LOCK_SHARDS};
use rena_rdf::encoded::EncodedTerm;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// 运行期 `DiskTx::commit` 后调用：5 阶段锁外 `minor_freeze(e*.rdi)` / `major_compact(e*.rdi)`
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn maybe_dict_freeze_impl(store: &NodeStore) -> Result<(), StorageError> {
    let opts = store.dict_cold_opts;
    if store.readonly || !opts.cold_tier_enabled || opts.dict_freeze_threshold == 0 {
        return Ok(());
    }
    let hot_total = store.forward_hot_count.load(Ordering::Relaxed)
        + store.str_index_hot_count.load(Ordering::Relaxed);
    let dirty_count = store.dirty_count.load(Ordering::Acquire);
    let dirty_spill_threshold =
        if opts.dict_freeze_threshold >= crate::node::DEFAULT_DICT_FREEZE_THRESHOLD {
            opts.dict_freeze_threshold.saturating_mul(2)
        } else {
            opts.dict_freeze_threshold
        };
    let standalone_dirty_threshold =
        dirty_spill_threshold.max(crate::node::DEFAULT_DICT_FREEZE_THRESHOLD);
    let freezes = store.dict_cold_counters.freezes.load(Ordering::Relaxed);
    if hot_total < opts.dict_freeze_threshold
        && dirty_count < standalone_dirty_threshold
        && freezes == 0
        && store.dirty_cold_run_count() == 0
    {
        return Ok(());
    }
    let cur_runs = read(&store.cold_dict)?.runtime_runs.len();
    let cur_dirty_runs = store.dirty_cold_run_count();
    if hot_total < opts.dict_freeze_threshold
        && dirty_count < standalone_dirty_threshold
        && cur_runs < MAX_DICT_COLD_RUNS
        && cur_dirty_runs < MAX_DIRTY_COLD_RUNS
    {
        return Ok(());
    }
    let Ok(freeze_guard) = store.dict_freeze_lock.try_lock() else {
        return Ok(());
    };
    let old_state = Arc::clone(&*read(&store.cold_dict)?);
    let hot_total = store.forward_hot_count.load(Ordering::Relaxed)
        + store.str_index_hot_count.load(Ordering::Relaxed);
    let dirty_count = store.dirty_count.load(Ordering::Acquire);
    let cur_runs = old_state.runtime_runs.len();
    let cur_dirty_runs = store.dirty_cold_run_count();
    let hot_tombstones = count_hot_tombstones(store)?;
    let need_compact = cur_runs >= MAX_DICT_COLD_RUNS
        || (cur_runs > 0
            && (hot_tombstones >= opts.dict_freeze_threshold / 4
                || (hot_tombstones >= 1024 && hot_tombstones * 2 >= hot_total.max(1))));
    let need_dict_freeze = hot_total >= opts.dict_freeze_threshold || need_compact;
    let need_standalone_dirty_spill =
        dirty_count >= standalone_dirty_threshold || cur_dirty_runs >= MAX_DIRTY_COLD_RUNS;
    if !need_dict_freeze && !need_standalone_dirty_spill {
        return Ok(());
    }

    // Phase 1：短读锁按分片采样 cutoff 与快照（先采样 str_index_hot 再采样 forward_hot，严保并发剪枝闭环）
    let mut fwd_cutoff = [0u64; NODE_LOCK_SHARDS];
    let mut str_cutoff = [0u64; NODE_LOCK_SHARDS];
    let collect_dict = need_dict_freeze || (need_standalone_dirty_spill && hot_total > 0);
    let mut hot_str = Vec::new();
    if collect_dict {
        for (j, shard_lock) in store.str_index_hot.iter().enumerate() {
            let shard = read(shard_lock)?;
            str_cutoff[j] = shard.seq;
            for (&hash, &(loc, _, persist_cold)) in shard.map.iter() {
                if !store.is_v8_dict || persist_cold {
                    hot_str.push((hash, loc));
                }
            }
        }
        hot_str.sort_unstable_by_key(|a| a.0.to_be_bytes());
    }
    let mut hot_fwd = Vec::new();
    let mut tombstone_keys = Vec::new();
    for (s, shard_lock) in store.forward_hot.iter().enumerate() {
        let shard = read(shard_lock)?;
        fwd_cutoff[s] = shard.seq;
        if collect_dict {
            for (enc, &(opt_id, _)) in shard.map.iter() {
                let bytes = enc.to_bytes();
                let val = match opt_id {
                    Some(id) => id,
                    None => {
                        tombstone_keys.push(bytes);
                        DICT_TOMBSTONE_SENTINEL
                    }
                };
                hot_fwd.push((bytes, val));
            }
        }
    }
    hot_fwd.sort_unstable_by_key(|a| a.0);
    let mut did_dict_freeze = false;
    if collect_dict && (need_compact || !hot_fwd.is_empty() || !hot_str.is_empty()) {
        did_dict_freeze = true;

        // Phase 2：锁外零 sync_all 构建 cold_dict_e<seq>.rdi
        let seq = store.dict_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tmp_path, final_path) = runtime_rdi_paths(&store.dict_dir, seq);
        let mut fwd_inputs: Vec<(u16, FwdMergeInput<'_>)> = Vec::new();
        let mut str_inputs: Vec<(u16, StrMergeInput<'_>)> = Vec::new();
        if need_compact {
            // 严格仅归并 runtime_runs + hot，绝不碰 base_run 且保留 0 墓碑遮蔽基线
            for (i, r) in old_state.runtime_runs.iter().enumerate() {
                fwd_inputs.push((10 + i as u16, FwdMergeInput::Cold(r.fwd_cursor()?)));
                str_inputs.push((10 + i as u16, StrMergeInput::Cold(r.str_cursor()?)));
            }
        }
        if !hot_fwd.is_empty() {
            fwd_inputs.push((100, FwdMergeInput::Slice(&hot_fwd)));
        }
        if !hot_str.is_empty() {
            str_inputs.push((100, StrMergeInput::Slice(&hot_str)));
        }
        let meta = RdicBuildMeta {
            checkpoint_bound: false,
            inline_scalars: store.inline_scalars,
            sync_file: false,
            super_gen: 0,
            salt: store.salt,
            covered_nodes_pages: 0,
            covered_next_ordinal: 0,
            covered_generation: 0,
            covered_str_len: 0,
            nodes_digest: 0,
            str_digest: 0,
        };
        if store.is_v8_dict {
            let v2_opts = RdicV2BuildOpts {
                allow_tombstones: true,
                strip_tombstones: false,
                v8_no_digest: true,
                omit_str_index: true,
            };
            build_rdic_v2_file(
                &tmp_path,
                &final_path,
                &meta,
                v2_opts,
                fwd_inputs,
                str_inputs,
            )?;
        } else {
            build_rdic_file(&tmp_path, &final_path, &meta, fwd_inputs, str_inputs)?;
        }
        let counters = &store.dict_cold_counters;
        let new_run = Arc::new(FrozenDictRun::open_file(
            &final_path,
            opts.cold_read_mode,
            opts.cold_cache_max_bytes,
            false,
            0,
            seq,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )?);

        // Phase 3：短写锁原子切段并推进双 epoch
        {
            let mut cd = write(&store.cold_dict)?;
            let mut runs = if need_compact {
                Vec::new()
            } else {
                cd.runtime_runs.clone()
            };
            runs.push(new_run);
            *cd = Arc::new(DictColdState {
                base_run: cd.base_run.clone(),
                ckpt_extra_runs: cd.ckpt_extra_runs.clone(),
                runtime_runs: runs,
            });
        }
        store.cold_dict_epoch.fetch_add(1, Ordering::SeqCst);
        store.forward_cache_epoch.fetch_add(1, Ordering::SeqCst);
        if !tombstone_keys.is_empty() {
            for bytes in &tombstone_keys {
                let enc = EncodedTerm::from_bytes(bytes);
                write(&store.forward_cache[enc_shard(&enc)])?.remove(bytes);
            }
        }

        // Phase 4：按每分片独立 shard_cutoff_seq[s] 精确剪枝与缩容
        let mut fwd_removed = 0usize;
        for (s, shard_lock) in store.forward_hot.iter().enumerate() {
            let cutoff = fwd_cutoff[s];
            let mut shard = write(shard_lock)?;
            let before = shard.map.len();
            shard.map.retain(|_, &mut (_, seq)| seq > cutoff);
            fwd_removed += before - shard.map.len();
            shrink_map_if_sparse(&mut shard.map);
        }
        if fwd_removed > 0 {
            store
                .forward_hot_count
                .fetch_sub(fwd_removed, Ordering::Relaxed);
        }
        let mut str_removed = 0usize;
        for (j, shard_lock) in store.str_index_hot.iter().enumerate() {
            let cutoff = str_cutoff[j];
            let mut shard = write(shard_lock)?;
            let before = shard.map.len();
            shard.map.retain(|_, &mut (_, seq, _)| seq > cutoff);
            str_removed += before - shard.map.len();
            shrink_map_if_sparse(&mut shard.map);
        }
        if str_removed > 0 {
            store
                .str_index_hot_count
                .fetch_sub(str_removed, Ordering::Relaxed);
        }

        // Phase 5：收集被 major_compact 替代的旧 runtime_runs，统一延迟至 dict_freeze_lock 外标退休并 Drop
        counters.freezes.fetch_add(1, Ordering::Relaxed);
        if need_compact {
            counters.compactions.fetch_add(1, Ordering::Relaxed);
        }
    }
    let retired_dict_state = if need_compact { Some(old_state) } else { None };

    // Phase 4.5（同一 dict_freeze_lock）：将已被 e*.rdi 权威覆盖的脏槽写为不可变 cold_dirty_e<seq>.rdl，零改运行期 nodes.dat
    let dirty_now = store.dirty_count.load(Ordering::Acquire);
    let dirty_runs_now = store.dirty_cold_run_count();
    let allow_dirty_spill = (did_dict_freeze && dirty_now >= dirty_spill_threshold)
        || dirty_now >= standalone_dirty_threshold
        || dirty_runs_now >= MAX_DIRTY_COLD_RUNS;
    let retired_dirty = if allow_dirty_spill && (did_dict_freeze || hot_fwd.is_empty()) {
        phase4_5_dirty_spill(store, &opts, &fwd_cutoff)?
    } else {
        Vec::new()
    };
    drop(freeze_guard);
    if let Some(old_st) = retired_dict_state {
        for run in &old_st.runtime_runs {
            run.handle.set_retire_on_drop(true);
            run.handle.mark_retired();
        }
        drop(old_st);
    }
    if !retired_dirty.is_empty() {
        for r in &retired_dirty {
            r.handle.set_retire_on_drop(true);
            r.handle.mark_retired();
        }
        drop(retired_dirty);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn phase4_5_dirty_spill(
    store: &NodeStore,
    opts: &crate::node::DictColdOptions,
    fwd_cutoff: &[u64; NODE_LOCK_SHARDS],
) -> Result<Vec<Arc<FrozenDirtyRun>>, StorageError> {
    let mut spill_recs: Vec<DirtySpillRec> = Vec::new();
    let mut spilled_by_shard: [Vec<(u32, u64)>; NODE_LOCK_SHARDS] =
        std::array::from_fn(|_| Vec::new());
    for (shard_idx, shard) in store.dirty_slots.iter().enumerate() {
        let guard = read(&shard.0)?;
        for (&ord, &(id, flags, ref enc, dirty_seq, hot_seq, str_off)) in guard.iter() {
            if hot_seq <= fwd_cutoff[enc_shard(enc)] {
                spill_recs.push((ord, id, flags, str_off, enc.to_bytes()));
                spilled_by_shard[shard_idx].push((ord, dirty_seq));
            }
        }
    }
    spill_recs.sort_unstable_by_key(|r| r.0);
    let old_dirty = Arc::clone(&*read(&store.dirty_cold_runs)?);
    let need_dirty_compact = old_dirty.len() >= MAX_DIRTY_COLD_RUNS;
    if spill_recs.is_empty() && !need_dirty_compact {
        return Ok(Vec::new());
    }
    let seq = store.dict_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_rdl, final_rdl) = runtime_rdl_paths(&store.dict_dir, seq);
    let mut inputs: Vec<(u16, DirtyMergeInput<'_>)> = Vec::new();
    if need_dirty_compact {
        for (i, r) in old_dirty.iter().enumerate() {
            inputs.push((10 + i as u16, DirtyMergeInput::Cold(r.cursor())));
        }
    }
    if !spill_recs.is_empty() {
        inputs.push((100, DirtyMergeInput::Slice(&spill_recs)));
    }
    let cdlt_ver = if store.is_v8_dict {
        CDLT_VERSION_V2
    } else {
        CDLT_VERSION
    };
    build_dirty_spill_file(&tmp_rdl, &final_rdl, inputs, cdlt_ver)?;
    drop(spill_recs);
    let new_run = Arc::new(FrozenDirtyRun::open_file(
        &final_rdl,
        opts.cold_read_mode,
        opts.cold_cache_max_bytes,
        seq,
        false,
    )?);
    {
        let mut dr = write(&store.dirty_cold_runs)?;
        let next_runs: Arc<[Arc<FrozenDirtyRun>]> = if need_dirty_compact {
            Arc::from([new_run])
        } else {
            let mut v = dr.to_vec();
            v.push(new_run);
            Arc::from(v)
        };
        let total_bytes: u64 = next_runs.iter().map(|r| r.handle.file_bytes).sum();
        store
            .dirty_cold_count
            .store(next_runs.len(), Ordering::Release);
        store.dirty_cold_bytes.store(total_bytes, Ordering::Release);
        *dr = next_runs;
    }
    store.dirty_cold_epoch.fetch_add(1, Ordering::SeqCst);

    let mut removed = 0usize;
    for (shard_idx, items) in spilled_by_shard.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        let mut guard = write(&store.dirty_slots[shard_idx].0)?;
        for (ord, expected_seq) in items {
            if guard.get(&ord).is_some_and(|e| e.3 == expected_seq) {
                guard.remove(&ord);
                removed += 1;
            }
        }
        shrink_map_if_sparse(&mut guard);
    }
    if removed > 0 {
        store.dirty_count.fetch_sub(removed, Ordering::AcqRel);
    }
    if need_dirty_compact {
        Ok(old_dirty.to_vec())
    } else {
        Ok(Vec::new())
    }
}

fn count_hot_tombstones(store: &NodeStore) -> Result<usize, StorageError> {
    let mut count = 0usize;
    for s in store.forward_hot.iter() {
        count += read(s)?.map.values().filter(|(id, _)| id.is_none()).count();
    }
    Ok(count)
}
