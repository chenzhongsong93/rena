//! `#154` 冷热分层生命周期管理：安全挂载、checkpoint 重建与运行期微冻结/全合并

#[path = "lifecycle_fs.rs"]
mod lifecycle_fs;

pub(crate) use lifecycle_fs::{build_graph_run, build_triple_run};
pub use lifecycle_fs::{
    checkpoint_rci_paths, cleanup_obsolete_checkpoint_rci, cleanup_orphan_cold_files,
    compute_page_store_digest, max_cold_seq_in_dir, MountedColdBaseline,
};

use crate::cold::format::{
    read_and_validate_rcic_meta, read_graph_summary_entries, RcicWriteParams, FLAG_CHECKPOINT_BOUND,
};
use crate::cold::merge::TieredRangeIter;
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::tiered_graph::{FrozenGraphRun, TieredGraphCore};
use crate::cold::tiered_triple::{FrozenTripleRun, TieredTripleCore};
use crate::cold::view::{ColdSection24, ColdSection32};
use crate::cold::writer::{write_rcic_from_sorted, write_rcic_to_tmp};
use crate::cold::{ColdReadMode, ColdRuntimeCounters, MAX_COLD_RUNS};
use crate::error::StorageError;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::{Rec24, Rec32, RecSet};
use crate::page::PageStore;
use crate::tx::mvcc::MvccCore;
use lifecycle_fs::{find_checkpoint_rci_candidates, open_single_segment_pair, runtime_rci_paths};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 尝试在安全窗口内零堆挂载 `cold_ix_c<super_gen>_*.rci`（权威页坏必立即返回 Err）。
#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_cold(
    dir: &Path,
    tenant: u32,
    super_gen: u64,
    base_txid: u64,
    spo: &PageStore,
    spo_pages: u32,
    gspo: &PageStore,
    gspo_pages: u32,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_decode_counter: &Arc<AtomicU64>,
) -> Result<Option<MountedColdBaseline>, StorageError> {
    try_mount_checkpoint_cold_with_cache(
        dir,
        tenant,
        super_gen,
        base_txid,
        spo,
        spo_pages,
        gspo,
        gspo_pages,
        read_mode,
        cache_max_bytes,
        block_decode_counter,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_cold_with_cache(
    dir: &Path,
    tenant: u32,
    super_gen: u64,
    base_txid: u64,
    spo: &PageStore,
    spo_pages: u32,
    gspo: &PageStore,
    gspo_pages: u32,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_decode_counter: &Arc<AtomicU64>,
    block_cache: Option<&Arc<crate::cold::block_cache::ColdBlockCache>>,
) -> Result<Option<MountedColdBaseline>, StorageError> {
    let candidates = find_checkpoint_rci_candidates(dir, super_gen);
    if candidates.is_empty() {
        return Ok(None);
    }
    let spo_digest = compute_page_store_digest(spo, spo_pages)?;
    let gspo_digest = compute_page_store_digest(gspo, gspo_pages)?;

    for (seq, path) in candidates {
        match open_single_segment_pair(
            &path,
            true,
            super_gen,
            seq,
            false,
            read_mode,
            cache_max_bytes,
            block_decode_counter,
            block_cache,
            Some((
                tenant,
                base_txid,
                spo_pages,
                gspo_pages,
                spo_digest,
                gspo_digest,
            )),
        ) {
            Ok(mounted) => return Ok(Some(mounted)),
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "checkpoint .rci 校验失败，回退权威页重建"
                );
            }
        }
    }
    Ok(None)
}

pub(crate) fn named_graph_counts_pairs(core: &TieredGraphCore) -> Vec<(u64, u64)> {
    core.graph_counts
        .iter()
        .filter(|&(_, &c)| c > 0)
        .map(|(&g, &c)| (g, c as u64))
        .collect()
}

fn hot_gspo_graph_counts(gspo: &RecSet<Rec32>) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for r in gspo.iter() {
        if let Some(last) = out.last_mut() {
            if last.0 == r.g {
                last.1 += 1;
                continue;
            }
        }
        out.push((r.g, 1));
    }
    out
}

/// 几何分层选择运行期局部压缩切分点：保留索引 `0` 处 checkpoint `base_run` 与更大冷段，仅归并尾部较小组
pub(crate) fn pick_partial_compact_split(
    run_lens: &[usize],
    has_base: bool,
    hot_len: usize,
) -> usize {
    if run_lens.len() < MAX_COLD_RUNS {
        return run_lens.len();
    }
    let base_end = usize::from(has_base).min(run_lens.len());
    let mut split = run_lens.len().saturating_sub(2).max(base_end);
    let mut merged_len = hot_len.saturating_add(run_lens[split..].iter().sum());
    while split > base_end && run_lens[split - 1] <= merged_len.saturating_mul(2) {
        split -= 1;
        merged_len = merged_len.saturating_add(run_lens[split]);
    }
    split
}

pub(crate) fn partial_named_graph_counts(
    runs: &[FrozenGraphRun],
    hot_gspo: &RecSet<Rec32>,
) -> Result<Vec<(u64, u64)>, StorageError> {
    let mut totals: BTreeMap<u64, u64> = BTreeMap::new();
    for run in runs {
        let region = run.handle.region()?;
        let meta = read_and_validate_rcic_meta(region)?;
        for (gid, cnt) in read_graph_summary_entries(region, meta.graph_summary_count)? {
            if cnt > 0 {
                *totals.entry(gid).or_insert(0) += cnt as u64;
            }
        }
    }
    for (gid, cnt) in hot_gspo_graph_counts(hot_gspo) {
        if cnt > 0 {
            *totals.entry(gid).or_insert(0) += cnt;
        }
    }
    Ok(totals.into_iter().collect())
}

// 新冷总计 = s0.graph_counts + s0.hot_del_gspo，与不变 hot_del 相抵即严格等于 s0.graph_counts
pub(crate) fn cold_counts_preserving_hot_del(core: &TieredGraphCore) -> BTreeMap<u64, usize> {
    let mut cold_counts = BTreeMap::new();
    for (&g, &cnt) in &core.graph_counts {
        if cnt > 0 {
            cold_counts.insert(g, cnt);
        }
    }
    for r in &core.hot_del_gspo {
        *cold_counts.entry(r.g).or_insert(0) += 1;
    }
    cold_counts
}

pub(crate) fn partial_triple_iter(
    runs: &[FrozenTripleRun],
    pick: impl Fn(&FrozenTripleRun) -> &ColdSection24,
    hot: &RecSet<Rec24>,
) -> TieredRangeIter<Rec24> {
    let (lo, hi) = (
        Rec24::new(0, 0, 0),
        Rec24::new(u64::MAX, u64::MAX, u64::MAX),
    );
    TieredRangeIter::new(
        runs.iter()
            .map(|r| pick(r).iter_range(lo, hi, false))
            .collect(),
        hot.clone(),
        RecSet::new(),
        lo,
        hi,
        false,
    )
}

pub(crate) fn partial_graph_iter(
    runs: &[FrozenGraphRun],
    pick: impl Fn(&FrozenGraphRun) -> &ColdSection32,
    hot: &RecSet<Rec32>,
) -> TieredRangeIter<Rec32> {
    let (lo, hi) = (
        Rec32::new(0, 0, 0, 0),
        Rec32::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    );
    TieredRangeIter::new(
        runs.iter()
            .map(|r| pick(r).iter_range(lo, hi, false))
            .collect(),
        hot.clone(),
        RecSet::new(),
        lo,
        hi,
        false,
    )
}

/// 在 checkpoint Phase 1（写完 `spo.dat.tmp` 与 `gspo.dat.tmp` 之后）流式构造 `cold_ix_c<gen>_<seq>.rci.tmp`
#[allow(clippy::too_many_arguments)]
pub fn build_checkpoint_rci_tmp(
    tmp_path: &Path,
    tenant: u32,
    gen: u64,
    last_txid: u64,
    spo_tmp_path: &Path,
    spo_pages: u32,
    gspo_tmp_path: &Path,
    gspo_pages: u32,
    default_core: &TieredTripleCore,
    named_core: &TieredGraphCore,
) -> Result<(), StorageError> {
    let spo_ps = PageStore::open_readonly(spo_tmp_path)?;
    let gspo_ps = PageStore::open_readonly(gspo_tmp_path)?;
    let spo_digest = compute_page_store_digest(&spo_ps, spo_pages)?;
    let gspo_digest = compute_page_store_digest(&gspo_ps, gspo_pages)?;
    let params = RcicWriteParams {
        flags: FLAG_CHECKPOINT_BOUND,
        tenant,
        super_gen: gen,
        last_ckpt_txid: last_txid,
        spo_pages,
        gspo_pages,
        spo_digest,
        gspo_digest,
    };
    let summaries = named_graph_counts_pairs(named_core);
    write_rcic_to_tmp(
        tmp_path,
        &params,
        default_core.len() as u64,
        named_core.total_len() as u64,
        &summaries,
        default_core.try_iter_spo(),
        default_core.try_iter_pos(),
        default_core.try_iter_osp(),
        named_core.try_iter_gspo(),
        named_core.try_iter_gosp(),
        named_core.try_iter_gpos(),
    )?;
    Ok(())
}

/// Phase 4 `superblock.sync()` 成功后原子重命名并挂载新的 checkpoint `.rci` 基线
pub fn mount_checkpoint_rci_after_sync(
    tmp_path: &Path,
    final_path: &Path,
    super_gen: u64,
    seq: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_decode_counter: &Arc<AtomicU64>,
) -> Result<(TripleIndex, GraphIndexes), StorageError> {
    mount_checkpoint_rci_after_sync_with_cache(
        tmp_path,
        final_path,
        super_gen,
        seq,
        read_mode,
        cache_max_bytes,
        block_decode_counter,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn mount_checkpoint_rci_after_sync_with_cache(
    tmp_path: &Path,
    final_path: &Path,
    super_gen: u64,
    seq: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_decode_counter: &Arc<AtomicU64>,
    block_cache: Option<&Arc<crate::cold::block_cache::ColdBlockCache>>,
) -> Result<(TripleIndex, GraphIndexes), StorageError> {
    std::fs::rename(tmp_path, final_path)?;
    let mounted = open_single_segment_pair(
        final_path,
        true,
        super_gen,
        seq,
        false,
        read_mode,
        cache_max_bytes,
        block_decode_counter,
        block_cache,
        None,
    )?;
    Ok((mounted.default_ix, mounted.named_ix))
}

/// 组提交释门后触发：按 `freeze_lock.try_lock()` 去惊群执行 `minor_freeze` / `major_compact` 写 `cold_ix_e<seq>.rci`
#[allow(clippy::too_many_arguments)]
pub fn maybe_cold_freeze(
    dir: &Path,
    tenant: u32,
    threshold: usize,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    mvcc: &MvccCore,
    freeze_lock: &Mutex<()>,
    cold_seq: &AtomicU64,
    counters: &ColdRuntimeCounters,
) -> Result<(), StorageError> {
    if threshold == 0 {
        return Ok(());
    }
    let Ok(_freeze_guard) = freeze_lock.try_lock() else {
        return Ok(());
    };
    let s0 = mvcc.snapshot()?;
    let def_hot = s0.default_ix.core.spo.len();
    let def_del = s0.default_ix.core.hot_del_spo.len();
    let def_runs = s0.default_ix.core.cold_runs_slice().len();
    let def_cold = s0.default_ix.core.cold_total_len;

    let nam_hot = s0.named_ix.core.gspo.len();
    let nam_del = s0.named_ix.core.hot_del_gspo.len();
    let nam_runs = s0.named_ix.core.cold_runs_slice().len();
    let nam_cold = s0.named_ix.core.cold_total_len;

    let hot_ins = def_hot + nam_hot;
    let hot_del = def_del + nam_del;
    let cold_len = def_cold + nam_cold;
    let tomb_over_limit = hot_del > 0
        && (hot_del >= (threshold / 4).max(1)
            || (hot_del >= 1024 && hot_del.saturating_mul(2) >= cold_len));
    let need_freeze = hot_ins >= threshold;
    let need_compact = tomb_over_limit
        || (need_freeze && (def_runs >= MAX_COLD_RUNS || nam_runs >= MAX_COLD_RUNS));
    if !need_freeze && !need_compact {
        return Ok(());
    }

    let seq = cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_path, final_path) = runtime_rci_paths(dir, seq);
    let params = RcicWriteParams {
        flags: 0,
        tenant,
        super_gen: 0,
        last_ckpt_txid: s0.last_txid,
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };

    let (frozen_def, frozen_nam, new_handle) = if tomb_over_limit {
        let def_cnt = s0.default_ix.len() as u64;
        let nam_cnt = s0.named_ix.total_len() as u64;
        let summaries = named_graph_counts_pairs(&s0.named_ix.core);
        write_rcic_from_sorted(
            &tmp_path,
            &final_path,
            &params,
            def_cnt,
            nam_cnt,
            &summaries,
            s0.default_ix.core.try_iter_spo(),
            s0.default_ix.core.try_iter_pos(),
            s0.default_ix.core.try_iter_osp(),
            s0.named_ix.core.try_iter_gspo(),
            s0.named_ix.core.try_iter_gosp(),
            s0.named_ix.core.try_iter_gpos(),
        )?;
        let mounted = open_single_segment_pair(
            &final_path,
            false,
            0,
            seq,
            true,
            read_mode,
            cache_max_bytes,
            &counters.block_decode_count,
            Some(&counters.block_cache),
            None,
        )?;
        (mounted.default_ix, mounted.named_ix, mounted.handle)
    } else {
        let def_slice = s0.default_ix.core.cold_runs_slice();
        let def_split = if need_compact {
            let def_lens: Vec<usize> = def_slice.iter().map(|r| r.cold_len).collect();
            let def_has_base = def_slice
                .first()
                .is_some_and(|r| r.handle.is_checkpoint_bound);
            pick_partial_compact_split(&def_lens, def_has_base, def_hot)
        } else {
            def_slice.len()
        };

        let nam_slice = s0.named_ix.core.cold_runs_slice();
        let nam_split = if need_compact {
            let nam_lens: Vec<usize> = nam_slice.iter().map(|r| r.cold_len).collect();
            let nam_has_base = nam_slice
                .first()
                .is_some_and(|r| r.handle.is_checkpoint_bound);
            pick_partial_compact_split(&nam_lens, nam_has_base, nam_hot)
        } else {
            nam_slice.len()
        };

        let def_tail = &def_slice[def_split..];
        let nam_tail = &nam_slice[nam_split..];
        let merged_def_cnt =
            def_tail.iter().map(|r| r.cold_len as u64).sum::<u64>() + def_hot as u64;
        let merged_nam_cnt =
            nam_tail.iter().map(|r| r.cold_len as u64).sum::<u64>() + nam_hot as u64;
        let summaries = partial_named_graph_counts(nam_tail, &s0.named_ix.core.gspo)?;
        write_rcic_from_sorted(
            &tmp_path,
            &final_path,
            &params,
            merged_def_cnt,
            merged_nam_cnt,
            &summaries,
            partial_triple_iter(def_tail, |r| &r.spo, &s0.default_ix.core.spo),
            partial_triple_iter(def_tail, |r| &r.pos, &s0.default_ix.core.pos),
            partial_triple_iter(def_tail, |r| &r.osp, &s0.default_ix.core.osp),
            partial_graph_iter(nam_tail, |r| &r.gspo, &s0.named_ix.core.gspo),
            partial_graph_iter(nam_tail, |r| &r.gosp, &s0.named_ix.core.gosp),
            partial_graph_iter(nam_tail, |r| &r.gpos, &s0.named_ix.core.gpos),
        )?;
        let region = ColdRegion::open(&final_path, read_mode, cache_max_bytes)?;
        let meta = read_and_validate_rcic_meta(&region)?;
        let file_bytes = region.len();
        let handle = Arc::new(
            ColdSegmentHandle::new(final_path, region, file_bytes, false, 0, seq, true)
                .with_block_cache(Arc::clone(&counters.block_cache)),
        );
        let mut new_def_runs = def_slice[..def_split].to_vec();
        if merged_def_cnt > 0 {
            new_def_runs.push(build_triple_run(
                &handle,
                &meta,
                &counters.block_decode_count,
            ));
        }
        let mut f_def = TripleIndex::default();
        f_def.core.replace_cold_and_hot(
            new_def_runs,
            RecSet::new(),
            RecSet::new(),
            RecSet::new(),
            s0.default_ix.core.hot_del_spo.clone(),
            s0.default_ix.core.hot_del_pos.clone(),
            s0.default_ix.core.hot_del_osp.clone(),
        );
        let mut new_nam_runs = nam_slice[..nam_split].to_vec();
        if merged_nam_cnt > 0 {
            new_nam_runs.push(build_graph_run(
                &handle,
                &meta,
                &counters.block_decode_count,
            ));
        }
        let mut f_nam = GraphIndexes::default();
        f_nam.core.replace_cold_and_hot(
            new_nam_runs,
            cold_counts_preserving_hot_del(&s0.named_ix.core),
            RecSet::new(),
            RecSet::new(),
            RecSet::new(),
            s0.named_ix.core.hot_del_gspo.clone(),
            s0.named_ix.core.hot_del_gosp.clone(),
            s0.named_ix.core.hot_del_gpos.clone(),
        );
        (f_def, f_nam, handle)
    };

    let kept_ptrs: HashSet<usize> = frozen_def
        .core
        .cold_runs_slice()
        .iter()
        .map(|r| Arc::as_ptr(&r.handle) as usize)
        .chain(
            frozen_nam
                .core
                .cold_runs_slice()
                .iter()
                .map(|r| Arc::as_ptr(&r.handle) as usize),
        )
        .collect();
    let old_handles = crate::cold::collect_snapshot_handles(&s0.default_ix.core, &s0.named_ix.core);
    let base_txid = s0.last_txid;
    let base_cold_epoch = s0.cold_epoch;
    drop(s0);

    let installed = {
        let _commit = mvcc.lock_commit()?;
        mvcc.install_cold_baseline(
            base_txid,
            base_cold_epoch,
            frozen_def,
            frozen_nam,
            None,
            None,
        )?
    };

    if installed {
        if need_compact {
            counters.major_compact_count.fetch_add(1, Ordering::Relaxed);
            for h in &old_handles {
                if !h.is_checkpoint_bound && !kept_ptrs.contains(&(Arc::as_ptr(h) as usize)) {
                    h.mark_retired();
                }
            }
        } else {
            counters.minor_freeze_count.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        new_handle.mark_retired();
    }
    drop(old_handles);
    drop(new_handle);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::pick_partial_compact_split;

    #[test]
    fn partial_compact_split_preserves_base_and_large_runs() {
        assert_eq!(pick_partial_compact_split(&[100, 100, 100], true, 50), 3);
        assert_eq!(
            pick_partial_compact_split(&[50_000_000, 250_000, 250_000, 250_000], true, 250_000),
            1
        );
        assert_eq!(
            pick_partial_compact_split(&[50_000_000, 10_000_000, 250_000, 250_000], true, 250_000),
            2
        );
        assert_eq!(
            pick_partial_compact_split(&[100, 100, 100, 100], false, 100),
            0
        );
        assert_eq!(
            pick_partial_compact_split(&[10_000_000, 250_000, 250_000, 250_000], false, 250_000),
            1
        );
        assert_eq!(
            pick_partial_compact_split(&[100, 100, 100, 100], true, 100),
            1
        );
    }
}
