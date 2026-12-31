//! `#194` `v8` 检查点词典准备与激活（`RDIC v2` 增量 `0..=4` 多段与全量合并）

use crate::cold::lifecycle::pick_partial_compact_split;
use crate::cold::region::ColdSegmentHandle;
use crate::error::StorageError;
use crate::node::dict_cold::builder::{FwdMergeInput, RdicBuildMeta, StrMergeInput};
use crate::node::dict_cold::builder_v2::{build_rdic_v2_file, RdicV2BuildOpts};
use crate::node::dict_cold::format_v2::RDIC_VERSION_V2;
use crate::node::dict_cold::freeze::{apply_checkpoint_dict_runs, CheckpointDictCut};
use crate::node::dict_cold::lifecycle::checkpoint_rdi_paths;
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::node::dict_cold::DICT_TOMBSTONE_SENTINEL;
use crate::node::{lock, read, NodeStore};
use rena_rdf::dict::TermId;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

pub(crate) struct PreparedDictV8 {
    pub(crate) cut: CheckpointDictCut,
    pub(crate) kept_runs: Vec<Arc<FrozenDictRun>>,
    pub(crate) new_run_path: Option<(u64, PathBuf)>,
    pub(crate) retired_dirty_runs: Vec<Arc<crate::node::dict_cold::dirty_spill::FrozenDirtyRun>>,
    pub(crate) compact_all_hot_mode: bool,
}

impl PreparedDictV8 {
    /// 构建本轮检查点完成后的持久 `ColdDict` 文件清单 `(seq, final_path)`
    pub(crate) fn target_files(&self) -> Vec<(u64, PathBuf)> {
        let mut out: Vec<(u64, PathBuf)> = self
            .kept_runs
            .iter()
            .map(|r| (r.handle.seq, r.handle.path.clone()))
            .collect();
        if let Some((seq, ref fin)) = self.new_run_path {
            out.push((seq, fin.clone()));
        }
        out
    }
}

fn collect_all_hot_forward(store: &NodeStore) -> Result<Vec<([u8; 40], TermId)>, StorageError> {
    let mut out = Vec::new();
    for shard in store.forward_hot.iter() {
        let guard = read(shard)?;
        for (enc, &(opt_id, _)) in guard.map.iter() {
            if let Some(id) = opt_id {
                out.push((enc.to_bytes(), id));
            }
        }
    }
    out.sort_unstable_by_key(|a| a.0);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_v8_dict_checkpoint(
    store: &NodeStore,
    mut cut: CheckpointDictCut,
    new_manifest_gen: u64,
    full_compact: bool,
    cold_tier_enabled: bool,
    _freeze_guard: &MutexGuard<'_, ()>,
) -> Result<PreparedDictV8, StorageError> {
    let retired_dirty_runs = std::mem::take(&mut cut.retired_dirty_runs);
    let ckpt_runs = cut.old_state.ckpt_runs_vec();

    if !cold_tier_enabled {
        let all_hot_fwd = collect_all_hot_forward(store)?;
        let has_any = !all_hot_fwd.is_empty() || !cut.str_cut.is_empty();
        if !has_any {
            return Ok(PreparedDictV8 {
                cut,
                kept_runs: Vec::new(),
                new_run_path: None,
                retired_dirty_runs,
                compact_all_hot_mode: true,
            });
        }
        let seq = store.dict_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tmp_path, final_path) = checkpoint_rdi_paths(&store.dict_dir, new_manifest_gen, seq);
        let fwd_inputs = vec![(100u16, FwdMergeInput::Slice(&all_hot_fwd))];
        let str_inputs = if cut.str_cut.is_empty() {
            Vec::new()
        } else {
            vec![(100u16, StrMergeInput::Slice(&cut.str_cut))]
        };
        let meta = RdicBuildMeta {
            checkpoint_bound: true,
            inline_scalars: store.inline_scalars,
            sync_file: true,
            super_gen: new_manifest_gen,
            salt: store.salt,
            covered_nodes_pages: cut.covered_nodes_pages,
            covered_next_ordinal: cut.covered_next_ordinal,
            covered_generation: cut.covered_generation,
            covered_str_len: cut.covered_str_len,
            nodes_digest: 0,
            str_digest: 0,
        };
        build_rdic_v2_file(
            &tmp_path,
            &final_path,
            &meta,
            RdicV2BuildOpts {
                allow_tombstones: false,
                strip_tombstones: true,
                v8_no_digest: true,
                omit_str_index: true,
            },
            fwd_inputs,
            str_inputs,
        )?;
        drop(all_hot_fwd);
        cut.open_loaded_fwd = Vec::new();
        cut.str_cut = Vec::new();
        return Ok(PreparedDictV8 {
            cut,
            kept_runs: Vec::new(),
            new_run_path: Some((seq, final_path)),
            retired_dirty_runs,
            compact_all_hot_mode: true,
        });
    }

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

    let has_delta = !cut.open_loaded_fwd.is_empty()
        || !cut.str_cut.is_empty()
        || !merged_delta_fwd.is_empty()
        || !cut.old_state.runtime_runs.is_empty();
    let need_compact = full_compact
        || ckpt_runs.len() > crate::v8::MAX_V8_RUNS
        || (has_delta && ckpt_runs.len() >= crate::v8::MAX_V8_RUNS)
        || ckpt_runs.iter().any(|r| r.version != RDIC_VERSION_V2);

    if !has_delta && !need_compact {
        return Ok(PreparedDictV8 {
            cut,
            kept_runs: ckpt_runs,
            new_run_path: None,
            retired_dirty_runs,
            compact_all_hot_mode: false,
        });
    }

    let split = if full_compact || ckpt_runs.iter().any(|r| r.version != RDIC_VERSION_V2) {
        0usize
    } else if has_delta && ckpt_runs.len() >= crate::v8::MAX_V8_RUNS {
        let run_lens: Vec<usize> = ckpt_runs
            .iter()
            .map(|r| r.header.fwd_count as usize)
            .collect();
        let hot_len = cut.open_loaded_fwd.len()
            + merged_delta_fwd.len()
            + cut
                .old_state
                .runtime_runs
                .iter()
                .map(|r| r.header.fwd_count as usize)
                .sum::<usize>();
        pick_partial_compact_split(&run_lens, !ckpt_runs.is_empty(), hot_len)
            .min(crate::v8::MAX_V8_RUNS - 1)
    } else if ckpt_runs.len() > crate::v8::MAX_V8_RUNS {
        0usize
    } else {
        ckpt_runs.len()
    };

    let kept_runs = ckpt_runs[..split].to_vec();
    let merged_tail = &ckpt_runs[split..];

    let mut fwd_inputs: Vec<(u16, FwdMergeInput<'_>)> = Vec::new();
    for (i, r) in merged_tail.iter().enumerate() {
        fwd_inputs.push((i as u16, FwdMergeInput::Cold(r.fwd_cursor()?)));
    }
    if !cut.open_loaded_fwd.is_empty() {
        fwd_inputs.push((100, FwdMergeInput::Slice(&cut.open_loaded_fwd)));
    }
    for (i, r) in cut.old_state.runtime_runs.iter().enumerate() {
        fwd_inputs.push((200 + i as u16, FwdMergeInput::Cold(r.fwd_cursor()?)));
    }
    if !merged_delta_fwd.is_empty() {
        fwd_inputs.push((300, FwdMergeInput::Slice(&merged_delta_fwd)));
    }

    let mut str_inputs: Vec<(u16, StrMergeInput<'_>)> = Vec::new();
    for (i, r) in merged_tail.iter().enumerate() {
        str_inputs.push((i as u16, StrMergeInput::Cold(r.str_cursor()?)));
    }
    for (i, r) in cut.old_state.runtime_runs.iter().enumerate() {
        str_inputs.push((200 + i as u16, StrMergeInput::Cold(r.str_cursor()?)));
    }
    if !cut.str_cut.is_empty() {
        str_inputs.push((300, StrMergeInput::Slice(&cut.str_cut)));
    }

    if fwd_inputs.is_empty() && str_inputs.is_empty() {
        return Ok(PreparedDictV8 {
            cut,
            kept_runs,
            new_run_path: None,
            retired_dirty_runs,
            compact_all_hot_mode: false,
        });
    }

    let seq = store.dict_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_path, final_path) = checkpoint_rdi_paths(&store.dict_dir, new_manifest_gen, seq);
    let meta = RdicBuildMeta {
        checkpoint_bound: true,
        inline_scalars: store.inline_scalars,
        sync_file: true,
        super_gen: new_manifest_gen,
        salt: store.salt,
        covered_nodes_pages: cut.covered_nodes_pages,
        covered_next_ordinal: cut.covered_next_ordinal,
        covered_generation: cut.covered_generation,
        covered_str_len: cut.covered_str_len,
        nodes_digest: 0,
        str_digest: 0,
    };
    build_rdic_v2_file(
        &tmp_path,
        &final_path,
        &meta,
        RdicV2BuildOpts {
            allow_tombstones: split > 0,
            strip_tombstones: split == 0,
            v8_no_digest: true,
            omit_str_index: true,
        },
        fwd_inputs,
        str_inputs,
    )?;
    drop(merged_delta_fwd);
    cut.open_loaded_fwd = Vec::new();
    cut.str_cut = Vec::new();

    Ok(PreparedDictV8 {
        cut,
        kept_runs,
        new_run_path: Some((seq, final_path)),
        retired_dirty_runs,
        compact_all_hot_mode: false,
    })
}

pub(crate) fn commit_v8_dict_checkpoint(
    store: &NodeStore,
    prepared: PreparedDictV8,
    new_manifest_gen: u64,
    freeze_guard: &MutexGuard<'_, ()>,
) -> Result<
    (
        Arc<crate::node::dict_cold::DictColdState>,
        Vec<Arc<ColdSegmentHandle>>,
    ),
    StorageError,
> {
    if prepared.compact_all_hot_mode {
        let old_state = apply_checkpoint_dict_runs(
            store,
            &prepared.cut,
            None,
            Vec::new(),
            false,
            freeze_guard,
        )?;
        let ret = old_state.unique_handles();
        for h in &ret {
            h.set_retire_on_drop(true);
            h.mark_retired();
        }
        return Ok((old_state, ret));
    }

    let mut runs = prepared.kept_runs;
    if let Some((seq, fin)) = prepared.new_run_path {
        let new_run = Arc::new(FrozenDictRun::open_file(
            &fin,
            store.dict_cold_opts.cold_read_mode,
            store.dict_cold_opts.cold_cache_max_bytes,
            true,
            new_manifest_gen,
            seq,
            false,
            Arc::clone(&store.dict_cold_counters.bloom_rejects),
            Arc::clone(&store.dict_cold_counters.block_reads),
        )?);
        runs.push(new_run);
    }

    let keep_ptrs: HashSet<usize> = runs
        .iter()
        .map(|r| Arc::as_ptr(&r.handle) as usize)
        .collect();
    let new_base = runs.first().cloned();
    let new_extra = if runs.len() > 1 {
        runs.split_off(1)
    } else {
        Vec::new()
    };
    let old_state = apply_checkpoint_dict_runs(
        store,
        &prepared.cut,
        new_base,
        new_extra,
        true,
        freeze_guard,
    )?;
    let retired: Vec<Arc<ColdSegmentHandle>> = old_state
        .unique_handles()
        .into_iter()
        .filter(|h| !keep_ptrs.contains(&(Arc::as_ptr(h) as usize)))
        .collect();
    for h in &retired {
        h.set_retire_on_drop(true);
        h.mark_retired();
    }
    Ok((old_state, retired))
}
