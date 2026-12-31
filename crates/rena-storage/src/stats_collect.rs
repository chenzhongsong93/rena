//! `#192` 持久引擎谓语统计调度与大图冷块步长抽样收集器

use crate::cold::COLD_BLOCK_CAP;
use crate::dataset::{GraphPredicateStats, RawPredicateStats};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use crate::node::NodeStore;
use crate::stats_builder::RawStatsBuilder;
use crate::stats_pos_exact::{
    collect_default_exact_and_backfill, collect_named_exact_and_backfill, merge_backfilled_into,
    MAX_POS_EXACT_PREDS, MAX_POS_TOMBSTONE_STEPS,
};
use crate::tx::mvcc::Snapshot;
use rena_rdf::term::{NamedNode, Term};
use std::collections::HashMap;

pub(crate) const STATS_SAMPLE_THRESHOLD: usize = 2_000_000;
const STATS_TARGET_BLOCKS: usize = 2_048;
const MAX_HOT_SAMPLE: usize = 65_536;

#[inline]
fn pred_ord(raw: u64, kind: &str) -> Result<u32, StorageError> {
    u32::try_from(raw).map_err(|_| {
        StorageError::Corruption(format!("raw_stats {kind} predicate ordinal {raw} overflow"))
    })
}

fn collect_default_stats(
    snap: &Snapshot,
    decode_p: &dyn Fn(u32) -> Result<Option<NamedNode>, StorageError>,
    decode_o: &dyn Fn(u64) -> Result<Term, StorageError>,
    active_budget: &mut usize,
    tomb_budget: &mut usize,
) -> Result<GraphPredicateStats, StorageError> {
    let total_len = snap.default_ix.len();
    if total_len > STATS_SAMPLE_THRESHOLD && !snap.default_ix.core.cold_runs_slice().is_empty() {
        let core = &snap.default_ix.core;
        let runs = core.cold_runs_slice();
        let total_blocks: u64 = runs.iter().map(|r| r.spo.desc.block_count).sum();
        let step = total_blocks.div_ceil(STATS_TARGET_BLOCKS as u64).max(1);
        let mut db = RawStatsBuilder::new();
        let mut scratch = Vec::new();
        let mut buf = [Rec24::default(); COLD_BLOCK_CAP];
        let mut g_blk = 0u64;
        for run in runs {
            db.flush_subject();
            let mut last_decoded: Option<u64> = None;
            for blk in 0..run.spo.desc.block_count {
                if g_blk.is_multiple_of(step) {
                    if last_decoded.is_some_and(|prev| blk != prev + 1) {
                        db.flush_subject();
                    }
                    let cnt = run.spo.decode_blk_uncached(blk, &mut scratch, &mut buf)?;
                    for rec in &buf[..cnt] {
                        if !core.hot_del_spo.is_empty() && core.hot_del_spo.contains(rec) {
                            continue;
                        }
                        db.ingest(rec.a, pred_ord(rec.b, "default_ix")?, rec.c);
                    }
                    last_decoded = Some(blk);
                }
                g_blk += 1;
            }
        }
        let hot_len = core.spo.len();
        if hot_len > 0 {
            db.flush_subject();
            let hot_step = hot_len.div_ceil(MAX_HOT_SAMPLE).max(1);
            for rec in core.spo.iter().step_by(hot_step) {
                if hot_step > 1 {
                    db.flush_subject();
                }
                db.ingest(rec.a, pred_ord(rec.b, "hot default_ix")?, rec.c);
            }
        }
        if db.sampled_rows > 0 {
            let scale = ((total_len as f64) / (db.sampled_rows as f64)).max(1.0);
            let mut exact_totals = HashMap::new();
            let mut backfilled = HashMap::new();
            collect_default_exact_and_backfill(
                core,
                &db,
                &mut exact_totals,
                &mut backfilled,
                active_budget,
                tomb_budget,
            )?;
            let mut stats =
                db.finalize_scaled_with_exact(scale, &exact_totals, decode_p, decode_o)?;
            merge_backfilled_into(&mut stats, backfilled, decode_p, decode_o)?;
            return Ok(stats);
        }
    }

    let mut db = RawStatsBuilder::new();
    for r_res in snap.default_ix.try_iter_spo() {
        let r = r_res?;
        db.ingest(r.a, pred_ord(r.b, "default_ix")?, r.c);
    }
    db.finalize_scaled(1.0, decode_p, decode_o)
}

fn decode_graph_name(nodes: &NodeStore, g: u64) -> Result<String, StorageError> {
    match nodes.decode_to_term(g)? {
        Some(Term::NamedNode(nn)) => Ok(nn.0),
        _ => Err(StorageError::Corruption(format!(
            "raw_stats 命名图 {g:#x} 缺失或非 NamedNode"
        ))),
    }
}

fn collect_named_stats(
    snap: &Snapshot,
    nodes: &NodeStore,
    decode_p: &dyn Fn(u32) -> Result<Option<NamedNode>, StorageError>,
    decode_o: &dyn Fn(u64) -> Result<Term, StorageError>,
    active_budget: &mut usize,
    tomb_budget: &mut usize,
) -> Result<HashMap<String, GraphPredicateStats>, StorageError> {
    let total_named = snap.named_ix.total_len();
    if total_named > STATS_SAMPLE_THRESHOLD && !snap.named_ix.core.cold_runs_slice().is_empty() {
        let core = &snap.named_ix.core;
        let runs = core.cold_runs_slice();
        let total_blocks: u64 = runs.iter().map(|r| r.gspo.desc.block_count).sum();
        let step = total_blocks.div_ceil(STATS_TARGET_BLOCKS as u64).max(1);
        let mut builders: HashMap<u64, RawStatsBuilder> = HashMap::new();
        let mut scratch = Vec::new();
        let mut buf = [Rec32::default(); COLD_BLOCK_CAP];
        let mut g_blk = 0u64;
        for run in runs {
            for b in builders.values_mut() {
                b.flush_subject();
            }
            for blk in 0..run.gspo.desc.block_count {
                if g_blk.is_multiple_of(step) {
                    if step > 1 {
                        for b in builders.values_mut() {
                            b.flush_subject();
                        }
                    }
                    let cnt = run.gspo.decode_blk_uncached(blk, &mut scratch, &mut buf)?;
                    for rec in &buf[..cnt] {
                        if !core.hot_del_gspo.is_empty() && core.hot_del_gspo.contains(rec) {
                            continue;
                        }
                        let p = pred_ord(rec.b, "named_ix")?;
                        builders
                            .entry(rec.g)
                            .or_insert_with(RawStatsBuilder::new)
                            .ingest(rec.a, p, rec.c);
                    }
                }
                g_blk += 1;
            }
        }
        let hot_len = core.gspo.len();
        if hot_len > 0 {
            let hot_step = hot_len.div_ceil(MAX_HOT_SAMPLE).max(1);
            for rec in core.gspo.iter().step_by(hot_step) {
                let b = builders.entry(rec.g).or_insert_with(RawStatsBuilder::new);
                if hot_step > 1 {
                    b.flush_subject();
                }
                b.ingest(rec.a, pred_ord(rec.b, "hot named_ix")?, rec.c);
            }
        }
        let total_sampled: usize = builders.values().map(|b| b.sampled_rows).sum();
        if total_sampled > 0 {
            let fallback_scale = ((total_named as f64) / (total_sampled as f64)).max(1.0);
            let mut exact_named = HashMap::new();
            let mut backfilled_named = HashMap::new();
            collect_named_exact_and_backfill(
                core,
                &builders,
                &mut exact_named,
                &mut backfilled_named,
                active_budget,
                tomb_budget,
            )?;
            let mut out = HashMap::with_capacity(builders.len() + backfilled_named.len());
            for (g_id, b) in builders {
                let name = decode_graph_name(nodes, g_id)?;
                let scale = match core.graph_counts.get(&g_id) {
                    Some(&exact_g) if b.sampled_rows > 0 => {
                        ((exact_g as f64) / (b.sampled_rows as f64)).max(1.0)
                    }
                    _ => fallback_scale,
                };
                let ex = exact_named.remove(&g_id).unwrap_or_default();
                let mut stats = b.finalize_scaled_with_exact(scale, &ex, decode_p, decode_o)?;
                if let Some(bf) = backfilled_named.remove(&g_id) {
                    merge_backfilled_into(&mut stats, bf, decode_p, decode_o)?;
                }
                out.insert(name, stats);
            }
            for (g_id, bf) in backfilled_named {
                if bf.is_empty() {
                    continue;
                }
                let name = decode_graph_name(nodes, g_id)?;
                let mut stats = GraphPredicateStats::default();
                merge_backfilled_into(&mut stats, bf, decode_p, decode_o)?;
                out.insert(name, stats);
            }
            return Ok(out);
        }
    }

    let mut named: HashMap<String, GraphPredicateStats> = HashMap::new();
    let mut cur_g = u64::MAX;
    let mut cur_name: Option<String> = None;
    let mut cur_b = RawStatsBuilder::new();
    for r_res in snap.named_ix.try_iter_gspo() {
        let r = r_res?;
        if r.g != cur_g {
            if let Some(name) = cur_name.take() {
                let stats = std::mem::replace(&mut cur_b, RawStatsBuilder::new())
                    .finalize_scaled(1.0, decode_p, decode_o)?;
                named.insert(name, stats);
            }
            cur_g = r.g;
            cur_name = Some(decode_graph_name(nodes, r.g)?);
        }
        if cur_name.is_some() {
            cur_b.ingest(r.a, pred_ord(r.b, "named_ix")?, r.c);
        }
    }
    if let Some(name) = cur_name.take() {
        named.insert(name, cur_b.finalize_scaled(1.0, decode_p, decode_o)?);
    }
    Ok(named)
}

pub(crate) fn collect_disk_raw_stats(
    snap: &Snapshot,
    nodes: &NodeStore,
) -> Result<RawPredicateStats, StorageError> {
    let decode_p = |p: u32| -> Result<Option<NamedNode>, StorageError> {
        match nodes.decode_slot_by_ordinal(p)? {
            Some(Term::NamedNode(nn)) => Ok(Some(nn)),
            Some(_) => Err(StorageError::Corruption(format!(
                "raw_stats 谓语槽位 {p} 非 NamedNode"
            ))),
            None => Err(StorageError::DictMiss(format!(
                "raw_stats 谓语槽位 {p} 缺失"
            ))),
        }
    };
    let decode_o = |o_id: u64| -> Result<Term, StorageError> {
        match nodes.decode_to_term(o_id)? {
            Some(t) => Ok(t),
            None => Err(StorageError::DictMiss(format!(
                "raw_stats 宾语 TermId {o_id:#018x} 缺失"
            ))),
        }
    };
    let mut active_budget = MAX_POS_EXACT_PREDS;
    let mut tomb_budget = MAX_POS_TOMBSTONE_STEPS;
    let default_graph = collect_default_stats(
        snap,
        &decode_p,
        &decode_o,
        &mut active_budget,
        &mut tomb_budget,
    )?;
    let named = collect_named_stats(
        snap,
        nodes,
        &decode_p,
        &decode_o,
        &mut active_budget,
        &mut tomb_budget,
    )?;
    Ok(RawPredicateStats {
        default_graph,
        named,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::{Dataset, Graph, WriteTx};
    use crate::{ColdReadMode, DiskDataset, DiskOptions, MemoryDataset, Quad};

    #[test]
    fn exact_parity_with_memory_graph_over_64_preds() {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemoryDataset::new(192);
        let disk = DiskDataset::open_with_options(
            dir.path(),
            192,
            DiskOptions {
                enable_ifa: false,
                ..DiskOptions::default()
            },
        )
        .unwrap();
        let preds: Vec<NamedNode> = (0..70)
            .map(|i| NamedNode::new(format!("https://ex.dev/p{i:02}")))
            .collect();
        let mut quads = Vec::new();
        for s in 0..150u64 {
            let subj = Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{s}")));
            for (k, p) in preds.iter().enumerate() {
                if (s as usize + k).is_multiple_of(11) {
                    quads.push(Quad::triple(
                        subj.clone(),
                        p.clone(),
                        Term::NamedNode(NamedNode::new(format!(
                            "https://ex.dev/o{}",
                            (s + k as u64) % 40
                        ))),
                    ));
                }
            }
        }
        {
            let mut m = mem.begin_write().unwrap();
            let mut d = disk.begin_write().unwrap();
            for q in &quads {
                m.insert(q).unwrap();
                d.insert(q).unwrap();
            }
            m.commit().unwrap();
            d.commit().unwrap();
        }
        let ms = mem.default_graph().unwrap().raw_stats().unwrap();
        let ds = disk.default_graph().unwrap().raw_stats().unwrap();
        assert_eq!(
            ds.default_graph.per_predicate,
            ms.default_graph.per_predicate
        );
        assert_eq!(ds.default_graph.pair_count, ms.default_graph.pair_count);
    }

    #[test]
    fn cold_block_stride_sampling_scales_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open_with_options(
            dir.path(),
            192,
            DiskOptions {
                enable_ifa: false,
                cold_tier_enabled: true,
                cold_read_mode: ColdReadMode::Paged,
                ..DiskOptions::default()
            },
        )
        .unwrap();
        let p = NamedNode::new("https://ex.dev/p".to_string());
        {
            let mut tx = ds.begin_write().unwrap();
            for i in 0..20_000u64 {
                tx.insert(&Quad::triple(
                    Term::NamedNode(NamedNode::new(format!("https://ex.dev/s{i:06}"))),
                    p.clone(),
                    Term::NamedNode(NamedNode::new(format!("https://ex.dev/o{}", i % 100))),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap();
        let snap = ds.debug_snapshot();
        let runs = snap.default_ix.core.cold_runs_slice();
        assert!(!runs.is_empty());
        let mut b = RawStatsBuilder::new();
        let mut scratch = Vec::new();
        let mut buf = [Rec24::default(); COLD_BLOCK_CAP];
        for blk in (0..runs[0].spo.desc.block_count).step_by(4) {
            b.flush_subject();
            let cnt = runs[0]
                .spo
                .decode_blk_into(blk, &mut scratch, &mut buf)
                .unwrap();
            for rec in &buf[..cnt] {
                b.ingest(rec.a, rec.b as u32, rec.c);
            }
        }
        let scale = 20_000.0 / (b.sampled_rows as f64);
        let st = b
            .finalize_scaled(
                scale,
                &|ord| {
                    ds.debug_nodes().decode_slot_by_ordinal(ord).map(|o| {
                        o.and_then(|t| match t {
                            Term::NamedNode(nn) => Some(nn),
                            _ => None,
                        })
                    })
                },
                &|oid| Ok(ds.debug_nodes().decode_to_term(oid)?.unwrap()),
            )
            .unwrap();
        let pstat = st.per_predicate.get(&p).unwrap();
        assert!(
            (18_500..=21_500).contains(&pstat.total),
            "total={}",
            pstat.total
        );
    }
}
