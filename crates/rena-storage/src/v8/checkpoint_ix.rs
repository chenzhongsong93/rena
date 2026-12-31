//! `#194` `v8` 检查点三元组/命名图索引准备（`RCIC v1` 权威增量 `0..=4` + `RCDL v1` 墓碑筛选）

use crate::cold::format::{
    read_and_validate_rcic_meta, read_graph_summary_entries, RcicWriteParams,
    FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE,
};
use crate::cold::lifecycle::{
    build_graph_run, build_triple_run, checkpoint_rci_paths, named_graph_counts_pairs,
    partial_named_graph_counts, pick_partial_compact_split,
};
use crate::cold::merge::TieredRangeIter;
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::tiered_graph::{FrozenGraphRun, TieredGraphCore};
use crate::cold::tiered_triple::{FrozenTripleRun, TieredTripleCore};
use crate::cold::view::{ColdSection24, ColdSection32};
use crate::cold::writer::write_rcic_from_sorted;
use crate::cold::{ColdReadMode, ColdRuntimeCounters, DEFAULT_COLD_FREEZE_THRESHOLD};
use crate::error::StorageError;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::{Rec24, Rec32, RecSet};
use crate::v8::cold_del::write_cold_del_file;
use crate::v8::MAX_V8_RUNS;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub(crate) struct PreparedIxV8 {
    pub(crate) kept_def: Vec<FrozenTripleRun>,
    pub(crate) kept_nam: Vec<FrozenGraphRun>,
    pub(crate) kept_hot_del_spo: RecSet<Rec24>,
    pub(crate) kept_hot_del_pos: RecSet<Rec24>,
    pub(crate) kept_hot_del_osp: RecSet<Rec24>,
    pub(crate) kept_hot_del_gspo: RecSet<Rec32>,
    pub(crate) kept_hot_del_gosp: RecSet<Rec32>,
    pub(crate) kept_hot_del_gpos: RecSet<Rec32>,
    pub(crate) new_rci: Option<(u64, PathBuf, bool, bool)>,
    pub(crate) new_rcd: Option<(u64, PathBuf, u64, u32, u32, usize)>,
    pub(crate) cold_graph_counts: BTreeMap<u64, usize>,
    pub(crate) cold_tier_enabled: bool,
}

fn tomb_limit_exceeded(hot_del: usize, cold_len: usize, freeze_threshold: usize) -> bool {
    if hot_del == 0 {
        return false;
    }
    let eff_thr = if freeze_threshold == 0 {
        DEFAULT_COLD_FREEZE_THRESHOLD
    } else {
        freeze_threshold
    };
    hot_del >= (eff_thr / 4).max(1) || (hot_del >= 1024 && hot_del.saturating_mul(2) >= cold_len)
}

type DefHotDelSets = (RecSet<Rec24>, RecSet<Rec24>, RecSet<Rec24>);
type NamHotDelSets = (RecSet<Rec32>, RecSet<Rec32>, RecSet<Rec32>);

fn filter_def_hot_del(
    kept: &[FrozenTripleRun],
    hot_del_spo: &RecSet<Rec24>,
) -> Result<DefHotDelSets, StorageError> {
    if kept.is_empty() || hot_del_spo.is_empty() {
        return Ok((RecSet::new(), RecSet::new(), RecSet::new()));
    }
    let (mut ds, mut dp, mut do_) = (RecSet::new(), RecSet::new(), RecSet::new());
    for &r in hot_del_spo.iter() {
        let mut hit = false;
        for run in kept {
            if run.spo.contains(&r)? {
                hit = true;
                break;
            }
        }
        if hit {
            ds.insert(r);
            dp.insert(Rec24::new(r.b, r.c, r.a));
            do_.insert(Rec24::new(r.c, r.a, r.b));
        }
    }
    Ok((ds, dp, do_))
}

fn filter_nam_hot_del(
    kept: &[FrozenGraphRun],
    hot_del_gspo: &RecSet<Rec32>,
) -> Result<NamHotDelSets, StorageError> {
    if kept.is_empty() || hot_del_gspo.is_empty() {
        return Ok((RecSet::new(), RecSet::new(), RecSet::new()));
    }
    let (mut dg, mut dgo, mut dgp) = (RecSet::new(), RecSet::new(), RecSet::new());
    for &r in hot_del_gspo.iter() {
        let mut hit = false;
        for run in kept {
            if run.gspo.contains(&r)? {
                hit = true;
                break;
            }
        }
        if hit {
            dg.insert(r);
            dgo.insert(Rec32::new(r.g, r.c, r.a, r.b));
            dgp.insert(Rec32::new(r.g, r.b, r.c, r.a));
        }
    }
    Ok((dg, dgo, dgp))
}

fn choose_side_split(
    run_meta: &[(bool, usize)],
    hot_ins_len: usize,
    hot_del_len: usize,
    cold_total_len: usize,
    full_compact: bool,
    cold_tier_enabled: bool,
    freeze_threshold: usize,
) -> (usize, bool) {
    let durable_cnt = run_meta.iter().take_while(|(d, _)| *d).count();
    let tomb_over = tomb_limit_exceeded(hot_del_len, cold_total_len, freeze_threshold);
    if full_compact || !cold_tier_enabled || tomb_over {
        return (0, !run_meta.is_empty() || hot_ins_len > 0);
    }
    let has_tail_work = hot_ins_len > 0 || durable_cnt < run_meta.len();
    if !has_tail_work && durable_cnt <= MAX_V8_RUNS {
        return (durable_cnt, false);
    }
    let split = if durable_cnt >= MAX_V8_RUNS {
        let lens: Vec<usize> = run_meta[..durable_cnt].iter().map(|(_, l)| *l).collect();
        let tail_hot = hot_ins_len
            + run_meta[durable_cnt..]
                .iter()
                .map(|(_, l)| *l)
                .sum::<usize>();
        pick_partial_compact_split(&lens, true, tail_hot).min(MAX_V8_RUNS - 1)
    } else {
        durable_cnt
    };
    (split, true)
}

fn live_cold_graph_counts(
    core: &TieredGraphCore,
    kept_del_gspo: &RecSet<Rec32>,
) -> BTreeMap<u64, usize> {
    let mut m = BTreeMap::new();
    for (&g, &cnt) in &core.graph_counts {
        if cnt > 0 {
            m.insert(g, cnt);
        }
    }
    for r in kept_del_gspo {
        *m.entry(r.g).or_insert(0) += 1;
    }
    m
}

fn compute_kept_run_graph_totals(
    kept_nam: &[FrozenGraphRun],
) -> Result<BTreeMap<u64, u64>, StorageError> {
    let mut totals = BTreeMap::new();
    for run in kept_nam {
        let region = run.handle.region()?;
        let meta = read_and_validate_rcic_meta(region)?;
        for (gid, cnt) in read_graph_summary_entries(region, meta.graph_summary_count)? {
            if cnt > 0 {
                *totals.entry(gid).or_insert(0) += cnt as u64;
            }
        }
    }
    Ok(totals)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_v8_ix_checkpoint(
    dir: &Path,
    tenant: u32,
    new_manifest_gen: u64,
    last_ckpt_txid: u64,
    default_core: &TieredTripleCore,
    named_core: &TieredGraphCore,
    full_compact: bool,
    cold_tier_enabled: bool,
    freeze_threshold: usize,
    cold_seq: &AtomicU64,
) -> Result<PreparedIxV8, StorageError> {
    let def_meta: Vec<(bool, usize)> = default_core
        .cold_runs_slice()
        .iter()
        .map(|r| (r.handle.is_checkpoint_bound, r.cold_len))
        .collect();
    let nam_meta: Vec<(bool, usize)> = named_core
        .cold_runs_slice()
        .iter()
        .map(|r| (r.handle.is_checkpoint_bound, r.cold_len))
        .collect();
    let (def_split, def_write) = choose_side_split(
        &def_meta,
        default_core.spo.len(),
        default_core.hot_del_spo.len(),
        default_core.cold_total_len,
        full_compact,
        cold_tier_enabled,
        freeze_threshold,
    );
    let (nam_split, nam_write) = choose_side_split(
        &nam_meta,
        named_core.gspo.len(),
        named_core.hot_del_gspo.len(),
        named_core.cold_total_len,
        full_compact,
        cold_tier_enabled,
        freeze_threshold,
    );

    let kept_def = default_core.cold_runs_slice()[..def_split].to_vec();
    let kept_nam = named_core.cold_runs_slice()[..nam_split].to_vec();

    let (kept_hot_del_spo, kept_hot_del_pos, kept_hot_del_osp) = if def_split == 0 {
        (RecSet::new(), RecSet::new(), RecSet::new())
    } else {
        filter_def_hot_del(&kept_def, &default_core.hot_del_spo)?
    };
    let (kept_hot_del_gspo, kept_hot_del_gosp, kept_hot_del_gpos) = if nam_split == 0 {
        (RecSet::new(), RecSet::new(), RecSet::new())
    } else {
        filter_nam_hot_del(&kept_nam, &named_core.hot_del_gspo)?
    };

    let def_tail = &default_core.cold_runs_slice()[def_split..];
    let nam_tail = &named_core.cold_runs_slice()[nam_split..];
    let merged_def_cnt = if def_write {
        let removed_in_tail = default_core.hot_del_spo.len() - kept_hot_del_spo.len();
        let raw = def_tail.iter().map(|r| r.cold_len).sum::<usize>() + default_core.spo.len();
        raw.checked_sub(removed_in_tail).ok_or_else(|| {
            StorageError::Corruption("v8 default_ix merged_def_cnt underflow".into())
        })? as u64
    } else {
        0
    };

    let cold_graph_counts = live_cold_graph_counts(named_core, &kept_hot_del_gspo);
    let (summaries, merged_nam_cnt) = if nam_write {
        if nam_split == 0 {
            let s = named_graph_counts_pairs(named_core);
            let cnt = s.iter().map(|&(_, c)| c).sum::<u64>();
            (s, cnt)
        } else {
            let kept_totals = compute_kept_run_graph_totals(&kept_nam)?;
            let mut s: Vec<(u64, u64)> = Vec::new();
            for (&g, &total_live_plus_kept_del) in &cold_graph_counts {
                let k = kept_totals.get(&g).copied().unwrap_or(0);
                let tail_cnt = (total_live_plus_kept_del as u64)
                    .checked_sub(k)
                    .ok_or_else(|| {
                        StorageError::Corruption(format!(
                            "v8 named graph {g:#x} tail count underflow"
                        ))
                    })?;
                if tail_cnt > 0 {
                    s.push((g, tail_cnt));
                }
            }
            let cnt = s.iter().map(|&(_, c)| c).sum::<u64>();
            let _ = partial_named_graph_counts(nam_tail, &named_core.gspo)?;
            (s, cnt)
        }
    } else {
        (Vec::new(), 0)
    };

    let emit_def = def_write && merged_def_cnt > 0;
    let emit_nam = nam_write && merged_nam_cnt > 0;
    let new_rci = if emit_def || emit_nam {
        let seq = cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tmp_rci, fin_rci) = checkpoint_rci_paths(dir, new_manifest_gen, seq);
        let params = RcicWriteParams {
            flags: FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE,
            tenant,
            super_gen: new_manifest_gen,
            last_ckpt_txid,
            spo_pages: 0,
            gspo_pages: 0,
            spo_digest: 0,
            gspo_digest: 0,
        };
        let (lo24, hi24) = (
            Rec24::new(0, 0, 0),
            Rec24::new(u64::MAX, u64::MAX, u64::MAX),
        );
        let (lo32, hi32) = (
            Rec32::new(0, 0, 0, 0),
            Rec32::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
        );
        let empty24 = RecSet::new();
        let empty32 = RecSet::new();
        let def_iter = |sec: fn(&FrozenTripleRun) -> &ColdSection24,
                        hot: &RecSet<Rec24>,
                        del: &RecSet<Rec24>| {
            if emit_def {
                let runs = def_tail
                    .iter()
                    .map(|r| sec(r).iter_range(lo24, hi24, false))
                    .collect();
                TieredRangeIter::new(runs, hot.clone(), del.clone(), lo24, hi24, false)
            } else {
                TieredRangeIter::new(
                    Vec::new(),
                    empty24.clone(),
                    empty24.clone(),
                    lo24,
                    hi24,
                    false,
                )
            }
        };
        let nam_iter = |sec: fn(&FrozenGraphRun) -> &ColdSection32,
                        hot: &RecSet<Rec32>,
                        del: &RecSet<Rec32>| {
            if emit_nam {
                let runs = nam_tail
                    .iter()
                    .map(|r| sec(r).iter_range(lo32, hi32, false))
                    .collect();
                TieredRangeIter::new(runs, hot.clone(), del.clone(), lo32, hi32, false)
            } else {
                TieredRangeIter::new(
                    Vec::new(),
                    empty32.clone(),
                    empty32.clone(),
                    lo32,
                    hi32,
                    false,
                )
            }
        };
        write_rcic_from_sorted(
            &tmp_rci,
            &fin_rci,
            &params,
            merged_def_cnt,
            merged_nam_cnt,
            &summaries,
            def_iter(|r| &r.spo, &default_core.spo, &default_core.hot_del_spo),
            def_iter(|r| &r.pos, &default_core.pos, &default_core.hot_del_pos),
            def_iter(|r| &r.osp, &default_core.osp, &default_core.hot_del_osp),
            nam_iter(|r| &r.gspo, &named_core.gspo, &named_core.hot_del_gspo),
            nam_iter(|r| &r.gosp, &named_core.gosp, &named_core.hot_del_gosp),
            nam_iter(|r| &r.gpos, &named_core.gpos, &named_core.hot_del_gpos),
        )?;
        Some((seq, fin_rci, emit_def, emit_nam))
    } else {
        None
    };

    let del_cnt = kept_hot_del_spo.len() + kept_hot_del_gspo.len();
    let new_rcd = if del_cnt > 0 {
        let seq = cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (path, bytes, hcrc, fcrc) = write_cold_del_file(
            dir,
            tenant,
            new_manifest_gen,
            seq,
            &kept_hot_del_spo,
            &kept_hot_del_gspo,
        )?;
        Some((seq, path, bytes, hcrc, fcrc, del_cnt))
    } else {
        None
    };

    Ok(PreparedIxV8 {
        kept_def,
        kept_nam,
        kept_hot_del_spo,
        kept_hot_del_pos,
        kept_hot_del_osp,
        kept_hot_del_gspo,
        kept_hot_del_gosp,
        kept_hot_del_gpos,
        new_rci,
        new_rcd,
        cold_graph_counts,
        cold_tier_enabled,
    })
}

pub(crate) type V8IxCommitResult = (
    Option<(TripleIndex, GraphIndexes)>,
    Vec<Arc<ColdSegmentHandle>>,
);

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_v8_ix_checkpoint(
    prep: PreparedIxV8,
    old_def: &TieredTripleCore,
    old_nam: &TieredGraphCore,
    new_manifest_gen: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    counters: &Arc<ColdRuntimeCounters>,
) -> Result<V8IxCommitResult, StorageError> {
    let mut new_handle_opt: Option<Arc<ColdSegmentHandle>> = None;
    let mut new_meta_opt: Option<crate::cold::format::RcicMeta> = None;
    if let Some((seq, fin_p, _, _)) = prep.new_rci {
        if prep.cold_tier_enabled {
            let (rci_region_cache_bytes, _) =
                crate::cold::split_cold_cache_budget(read_mode, cache_max_bytes);
            let region = ColdRegion::open(&fin_p, read_mode, rci_region_cache_bytes)?;
            let meta = read_and_validate_rcic_meta(&region)?;
            let len = region.len();
            let h = Arc::new(
                ColdSegmentHandle::new(fin_p, region, len, true, new_manifest_gen, seq, false)
                    .with_block_cache(Arc::clone(&counters.block_cache)),
            );
            new_handle_opt = Some(h);
            new_meta_opt = Some(meta);
        }
    }
    if !prep.cold_tier_enabled {
        return Ok((None, Vec::new()));
    }

    let mut def_runs = prep.kept_def;
    let mut nam_runs = prep.kept_nam;
    if let (Some(ref h), Some(ref meta)) = (&new_handle_opt, &new_meta_opt) {
        if meta.default_count > 0 {
            def_runs.push(build_triple_run(h, meta, &counters.block_decode_count));
        }
        if meta.named_count > 0 {
            nam_runs.push(build_graph_run(h, meta, &counters.block_decode_count));
        }
    }

    let kept_ptrs: HashSet<usize> = def_runs
        .iter()
        .map(|r| Arc::as_ptr(&r.handle) as usize)
        .chain(nam_runs.iter().map(|r| Arc::as_ptr(&r.handle) as usize))
        .collect();
    let mut retired = Vec::new();
    let mut seen_old: HashSet<usize> = HashSet::new();
    for h in old_def
        .cold_runs_slice()
        .iter()
        .map(|r| &r.handle)
        .chain(old_nam.cold_runs_slice().iter().map(|r| &r.handle))
    {
        let p = Arc::as_ptr(h) as usize;
        if seen_old.insert(p) && !kept_ptrs.contains(&p) {
            h.set_retire_on_drop(true);
            h.mark_retired();
            retired.push(Arc::clone(h));
        }
    }

    let mut new_def_ix = TripleIndex::default();
    new_def_ix.core.replace_cold_and_hot(
        def_runs,
        RecSet::new(),
        RecSet::new(),
        RecSet::new(),
        prep.kept_hot_del_spo,
        prep.kept_hot_del_pos,
        prep.kept_hot_del_osp,
    );
    let mut new_nam_ix = GraphIndexes::default();
    new_nam_ix.core.replace_cold_and_hot(
        nam_runs,
        prep.cold_graph_counts,
        RecSet::new(),
        RecSet::new(),
        RecSet::new(),
        prep.kept_hot_del_gspo,
        prep.kept_hot_del_gosp,
        prep.kept_hot_del_gpos,
    );
    Ok((Some((new_def_ix, new_nam_ix)), retired))
}

/// 预先归集所有激活后仍然存在的 `.rci` 段及其 `0x01`/`0x02`/`0x03` 权限掩码，供 `RMNF v1` 登记
pub(crate) fn collect_manifest_rci_flags(
    prep: &PreparedIxV8,
    existing_dir: &Path,
) -> Vec<(u64, PathBuf, u8)> {
    let mut by_path: HashMap<PathBuf, (u64, u8)> = HashMap::new();
    for r in &prep.kept_def {
        let e = by_path
            .entry(r.handle.path.clone())
            .or_insert((r.handle.seq, 0));
        e.1 |= crate::v8::manifest::COLD_IX_FLAG_DEFAULT;
    }
    for r in &prep.kept_nam {
        let e = by_path
            .entry(r.handle.path.clone())
            .or_insert((r.handle.seq, 0));
        e.1 |= crate::v8::manifest::COLD_IX_FLAG_NAMED;
    }
    if let Some((seq, ref fin, emit_def, emit_nam)) = prep.new_rci {
        let mut f = 0u8;
        if emit_def {
            f |= crate::v8::manifest::COLD_IX_FLAG_DEFAULT;
        }
        if emit_nam {
            f |= crate::v8::manifest::COLD_IX_FLAG_NAMED;
        }
        if f != 0 {
            let e = by_path.entry(fin.clone()).or_insert((seq, 0));
            e.1 |= f;
        }
    }
    let _ = existing_dir;
    let mut items: Vec<(u64, PathBuf, u8)> = by_path
        .into_iter()
        .map(|(p, (seq, f))| (seq, p, f))
        .collect();
    items.sort_by_key(|a| a.0);
    items
}
