//! Issue `#222`（`RENA-STORE-I222-01`）：`POS`/`GPOS` 精确谓词总数修正与稀有谓词无偏补采。
//! 仅在 `total_len > STATS_SAMPLE_THRESHOLD && !cold_runs.is_empty() && sampled_rows > 0` 采样路径运行；
//! 使用 `to_k4()` 键序、`valid_block_span` 空/越界防护、块间间隙推进与 `active`/`tomb` 双预算防墓碑饥饿。

use crate::cold::merge::{count_tiered_range, TieredRangeIter};
use crate::cold::tiered_graph::TieredGraphCore;
use crate::cold::tiered_triple::TieredTripleCore;
use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::cold::COLD_BLOCK_CAP;
use crate::dataset::{GraphPredicateStats, PredicateStat};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet};
use crate::stats_builder::{scale_count, BoundedDistinctU64, RawStatsBuilder};
use crate::stats_sketch::{ObjectMcvEntry, PredicateObjectSketch, RawInlineSketch, RawSpaceSaving};
use rena_rdf::term::{NamedNode, Term};
use std::collections::HashMap;

pub(crate) const MAX_POS_EXACT_PREDS: usize = 4_096;
pub(crate) const MAX_POS_TOMBSTONE_STEPS: usize = 16_384;
pub(crate) const RARE_PRED_EXACT_LIMIT: usize = 512;
pub(crate) const RARE_PRED_SAMPLE_BLOCKS: usize = 8;
const RARE_PRED_HOT_SAMPLE: usize = 256;

#[inline]
fn pred_ord(raw: u64, kind: &str) -> Result<u32, StorageError> {
    u32::try_from(raw).map_err(|_| {
        StorageError::Corruption(format!("stats_pos_exact {kind} pred {raw} overflow"))
    })
}

fn valid_block_span<K: ColdRecordKey>(
    sec: &ColdSection<K>,
    lo: K,
    hi: K,
) -> Result<Option<(u64, u64)>, StorageError> {
    let (lo_k, hi_k) = (lo.to_k4(), hi.to_k4());
    if sec.desc.record_count == 0
        || sec.desc.block_count == 0
        || hi_k < sec.desc.min_key
        || lo_k > sec.desc.max_key
    {
        return Ok(None);
    }
    let (bs, be) = sec.find_block_span(lo_k, hi_k)?;
    if be < bs || be >= sec.desc.block_count {
        return Err(StorageError::Corruption(
            "rcic non-monotonic or out-of-range block dir in stats_pos_exact".into(),
        ));
    }
    Ok(Some((bs, be)))
}

fn next_pred_from_cold_sec<K: ColdRecordKey>(
    sec: &ColdSection<K>,
    lo: K,
    hi: K,
    g_filter: Option<u64>,
    cur_p: u32,
    kind: &str,
) -> Result<Option<u32>, StorageError> {
    let Some((bs, _be)) = valid_block_span(sec, lo, hi)? else {
        return Ok(None);
    };
    let (mut scratch, mut buf) = (Vec::new(), [K::default(); COLD_BLOCK_CAP]);
    let cnt = sec.decode_blk_uncached(bs, &mut scratch, &mut buf)?;
    for rec in &buf[..cnt] {
        let k4 = rec.to_k4();
        if let Some(g) = g_filter {
            if k4[0] < g {
                continue;
            }
            if k4[0] > g {
                break;
            }
        }
        if k4[1] >= cur_p as u64 {
            return Ok(Some(pred_ord(k4[1], kind)?));
        }
    }
    if bs + 1 < sec.desc.block_count {
        let ent = sec.dir_entry(bs + 1)?;
        if ent.first_key < lo.to_k4() {
            return Err(StorageError::Corruption(
                "rcic non-monotonic block dir in stats_pos_exact".into(),
            ));
        }
        if g_filter.is_some_and(|g| ent.first_key[0] != g) {
            return Ok(None);
        }
        if ent.first_key[1] >= cur_p as u64 {
            return Ok(Some(pred_ord(ent.first_key[1], kind)?));
        }
    }
    Ok(None)
}

fn next_default_pred_ge(core: &TieredTripleCore, cur_p: u32) -> Result<Option<u32>, StorageError> {
    let (lo, hi) = (
        Rec24::new(cur_p as u64, 0, 0),
        Rec24::new(u32::MAX as u64, u64::MAX, u64::MAX),
    );
    let mut best = core
        .pos
        .range(lo..=hi)
        .next()
        .map(|r| pred_ord(r.a, "hot pos"))
        .transpose()?;
    for run in core.cold_runs_slice() {
        if let Some(c) = next_pred_from_cold_sec(&run.pos, lo, hi, None, cur_p, "cold pos")? {
            best = Some(best.map_or(c, |b| b.min(c)));
        }
    }
    Ok(best)
}

fn next_named_pred_ge(
    core: &TieredGraphCore,
    g_id: u64,
    cur_p: u32,
) -> Result<Option<u32>, StorageError> {
    let (lo, hi) = (
        Rec32::new(g_id, cur_p as u64, 0, 0),
        Rec32::new(g_id, u32::MAX as u64, u64::MAX, u64::MAX),
    );
    let mut best = core
        .gpos
        .range(lo..=hi)
        .next()
        .map(|r| pred_ord(r.a, "hot gpos"))
        .transpose()?;
    for run in core.cold_runs_slice() {
        if let Some(c) = next_pred_from_cold_sec(&run.gpos, lo, hi, Some(g_id), cur_p, "cold gpos")?
        {
            best = Some(best.map_or(c, |b| b.min(c)));
        }
    }
    Ok(best)
}

pub(crate) struct BackfilledPred {
    pub(crate) total: u64,
    pub(crate) sampled: u64,
    pub(crate) ds: BoundedDistinctU64,
    pub(crate) dobj: BoundedDistinctU64,
    pub(crate) mcv: RawSpaceSaving<u64>,
    pub(crate) sketch: RawInlineSketch,
}

impl BackfilledPred {
    fn new(total: u64) -> Self {
        Self {
            total,
            sampled: 0,
            ds: BoundedDistinctU64::new(),
            dobj: BoundedDistinctU64::new(),
            mcv: RawSpaceSaving::new(),
            sketch: RawInlineSketch::new(),
        }
    }

    #[inline]
    fn record(&mut self, s: u64, o: u64) {
        self.sampled += 1;
        self.ds.insert(s);
        self.dobj.insert(o);
        self.mcv.observe(o);
        self.sketch.observe(o);
    }
}

fn backfill_from_tiered<K: ColdRecordKey>(
    cold_secs: &[ColdSection<K>],
    hot: &RecSet<K>,
    hot_del: &RecSet<K>,
    lo: K,
    hi: K,
    target_p: u64,
    exact_total: u64,
) -> Result<BackfilledPred, StorageError> {
    let mut acc = BackfilledPred::new(exact_total);
    let scan_iter = |acc: &mut BackfilledPred, limit: usize| -> Result<(), StorageError> {
        let cold = cold_secs
            .iter()
            .map(|s| s.iter_range(lo, hi, false))
            .collect();
        for res in
            TieredRangeIter::new(cold, hot.clone(), hot_del.clone(), lo, hi, false).take(limit)
        {
            let k4 = res?.to_k4();
            acc.record(k4[3], k4[2]);
        }
        Ok(())
    };
    if exact_total <= RARE_PRED_EXACT_LIMIT as u64 {
        scan_iter(&mut acc, RARE_PRED_EXACT_LIMIT)?;
        return Ok(acc);
    }
    let (mut scratch, mut buf) = (Vec::new(), [K::default(); COLD_BLOCK_CAP]);
    for sec in cold_secs {
        let Some((bs, be)) = valid_block_span(sec, lo, hi)? else {
            continue;
        };
        let step = (be - bs + 1)
            .div_ceil(RARE_PRED_SAMPLE_BLOCKS as u64)
            .max(1);
        let mut blk = bs;
        while blk <= be {
            let cnt = sec.decode_blk_uncached(blk, &mut scratch, &mut buf)?;
            for rec in &buf[..cnt] {
                if *rec >= lo
                    && *rec <= hi
                    && (hot_del.is_empty() || !hot_del.contains(rec))
                    && rec.to_k4()[1] == target_p
                {
                    let k4 = rec.to_k4();
                    acc.record(k4[3], k4[2]);
                }
            }
            match blk.checked_add(step) {
                Some(next) if next <= be => blk = next,
                _ => break,
            }
        }
    }
    let hot_len = hot.range(lo..=hi).count();
    if hot_len > 0 {
        for rec in hot
            .range(lo..=hi)
            .step_by(hot_len.div_ceil(RARE_PRED_HOT_SAMPLE).max(1))
        {
            let k4 = rec.to_k4();
            acc.record(k4[3], k4[2]);
        }
    }
    // 极端墓碑兜底：采样块内全被 hot_del 过滤致 0 样本时，回退取前 512 条有效记录。
    if acc.sampled == 0 {
        scan_iter(&mut acc, RARE_PRED_EXACT_LIMIT)?;
    }
    Ok(acc)
}

fn backfill_default_pred(
    core: &TieredTripleCore,
    p: u32,
    exact_total: u64,
) -> Result<BackfilledPred, StorageError> {
    let cold: Vec<_> = core
        .cold_runs_slice()
        .iter()
        .map(|r| r.pos.clone())
        .collect();
    let (lo, hi) = (
        Rec24::new(p as u64, 0, 0),
        Rec24::new(p as u64, u64::MAX, u64::MAX),
    );
    backfill_from_tiered(
        &cold,
        &core.pos,
        &core.hot_del_pos,
        lo,
        hi,
        p as u64,
        exact_total,
    )
}

fn backfill_named_pred(
    core: &TieredGraphCore,
    g_id: u64,
    p: u32,
    exact_total: u64,
) -> Result<BackfilledPred, StorageError> {
    let cold: Vec<_> = core
        .cold_runs_slice()
        .iter()
        .map(|r| r.gpos.clone())
        .collect();
    let lo = Rec32::new(g_id, p as u64, 0, 0);
    let hi = Rec32::new(g_id, p as u64, u64::MAX, u64::MAX);
    backfill_from_tiered(
        &cold,
        &core.gpos,
        &core.hot_del_gpos,
        lo,
        hi,
        p as u64,
        exact_total,
    )
}

struct ExactSink<'a> {
    builder: Option<&'a RawStatsBuilder>,
    exact_out: &'a mut HashMap<u32, u64>,
    backfill_out: &'a mut HashMap<u32, BackfilledPred>,
}

fn step_preds_with_budget(
    active_budget: &mut usize,
    tomb_budget: &mut usize,
    sink: &mut ExactSink<'_>,
    next_ge: impl Fn(u32) -> Result<Option<u32>, StorageError>,
    count_pred: impl Fn(u32) -> Result<u64, StorageError>,
    backfill_pred: impl Fn(u32, u64) -> Result<BackfilledPred, StorageError>,
) -> Result<(), StorageError> {
    let mut cur_p = 0u32;
    while *active_budget > 0 && *tomb_budget > 0 {
        let Some(p) = next_ge(cur_p)? else { break };
        let exact = count_pred(p)?;
        if exact == 0 {
            *tomb_budget -= 1;
        } else {
            *active_budget -= 1;
            if sink.builder.is_some_and(|b| b.has_pred(p)) {
                sink.exact_out.insert(p, exact);
            } else {
                sink.backfill_out.insert(p, backfill_pred(p, exact)?);
            }
        }
        if p == u32::MAX {
            break;
        }
        cur_p = p + 1;
    }
    Ok(())
}

pub(crate) fn collect_default_exact_and_backfill(
    core: &TieredTripleCore,
    builder: &RawStatsBuilder,
    exact_totals: &mut HashMap<u32, u64>,
    backfilled: &mut HashMap<u32, BackfilledPred>,
    active_budget: &mut usize,
    tomb_budget: &mut usize,
) -> Result<(), StorageError> {
    let runs = core.cold_runs_slice();
    let mut sink = ExactSink {
        builder: Some(builder),
        exact_out: exact_totals,
        backfill_out: backfilled,
    };
    step_preds_with_budget(
        active_budget,
        tomb_budget,
        &mut sink,
        |cur_p| next_default_pred_ge(core, cur_p),
        |p| {
            let (lo, hi) = (
                Rec24::new(p as u64, 0, 0),
                Rec24::new(p as u64, u64::MAX, u64::MAX),
            );
            Ok(count_tiered_range(
                runs.iter().map(|r| &r.pos),
                &core.pos,
                &core.hot_del_pos,
                lo,
                hi,
            )? as u64)
        },
        |p, exact| backfill_default_pred(core, p, exact),
    )
}

pub(crate) fn collect_named_exact_and_backfill(
    core: &TieredGraphCore,
    builders: &HashMap<u64, RawStatsBuilder>,
    exact_named: &mut HashMap<u64, HashMap<u32, u64>>,
    backfilled_named: &mut HashMap<u64, HashMap<u32, BackfilledPred>>,
    active_budget: &mut usize,
    tomb_budget: &mut usize,
) -> Result<(), StorageError> {
    let runs = core.cold_runs_slice();
    for (&g_id, &exact_g) in &core.graph_counts {
        if exact_g == 0 {
            continue;
        }
        if *active_budget == 0 || *tomb_budget == 0 {
            break;
        }
        let (mut ex, mut bf) = (HashMap::new(), HashMap::new());
        let mut sink = ExactSink {
            builder: builders.get(&g_id),
            exact_out: &mut ex,
            backfill_out: &mut bf,
        };
        step_preds_with_budget(
            active_budget,
            tomb_budget,
            &mut sink,
            |cur_p| next_named_pred_ge(core, g_id, cur_p),
            |p| {
                let lo = Rec32::new(g_id, p as u64, 0, 0);
                let hi = Rec32::new(g_id, p as u64, u64::MAX, u64::MAX);
                Ok(count_tiered_range(
                    runs.iter().map(|r| &r.gpos),
                    &core.gpos,
                    &core.hot_del_gpos,
                    lo,
                    hi,
                )? as u64)
            },
            |p, exact| backfill_named_pred(core, g_id, p, exact),
        )?;
        if !ex.is_empty() {
            exact_named.insert(g_id, ex);
        }
        if !bf.is_empty() {
            backfilled_named.insert(g_id, bf);
        }
    }
    Ok(())
}

pub(crate) fn merge_backfilled_into(
    stats: &mut GraphPredicateStats,
    backfilled: HashMap<u32, BackfilledPred>,
    decode_p: &dyn Fn(u32) -> Result<Option<NamedNode>, StorageError>,
    decode_o: &dyn Fn(u64) -> Result<Term, StorageError>,
) -> Result<(), StorageError> {
    for (p_ord, bf) in backfilled {
        let Some(nn) = decode_p(p_ord)? else { continue };
        let p_scale = if bf.sampled == 0 {
            1.0
        } else {
            (bf.total as f64 / bf.sampled as f64).max(1.0)
        };
        let ds = bf
            .ds
            .estimate_population(bf.sampled, bf.total, p_scale)
            .min(bf.total);
        let do_cnt = bf
            .dobj
            .estimate_population(bf.sampled, bf.total, p_scale)
            .min(bf.total);
        stats.per_predicate.insert(
            nn.clone(),
            PredicateStat {
                total: bf.total,
                distinct_subject: ds,
                distinct_object: do_cnt,
            },
        );
        let (mut mcv, mut rem) = (Vec::new(), bf.total);
        for (oid, count, error) in bf.mcv.into_sorted_entries(bf.sampled) {
            let c = scale_count(count, p_scale).min(rem);
            if c == 0 {
                break;
            }
            rem = rem.saturating_sub(c);
            mcv.push(ObjectMcvEntry {
                term: decode_o(oid)?,
                count: c,
                error: scale_count(error, p_scale).min(c),
            });
        }
        let mut inline_histograms = bf.sketch.finalize();
        if p_scale > 1.0 + 1e-9 {
            for h in &mut inline_histograms {
                h.count = scale_count(h.count, p_scale).min(bf.total);
            }
        }
        if !mcv.is_empty() || !inline_histograms.is_empty() {
            stats.object_sketches.insert(
                nn,
                PredicateObjectSketch {
                    mcv,
                    inline_histograms,
                },
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "stats_pos_exact_tests.rs"]
mod tests;
