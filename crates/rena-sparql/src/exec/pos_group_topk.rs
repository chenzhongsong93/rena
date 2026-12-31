//! Issue `#212` (`RENA-QUERY-I212-01`): `POS`/`GPOS` 块级跳跃聚合与零 `o_id` 序假设桶化 Top-K。
//!
//! - 严格拦截 `Slice(start, Some(limit)) -> [Reduced]* -> [Project] -> [Reduced]* -> OrderBy -> Group -> IndexScan`
//!   及无 `OrderBy` 的单变量 `Group([?o], [(?cnt, COUNT)]) -> IndexScan`（`env.state.analyze.is_none()` 时）；
//! - 严禁假定 `o_id` 顺序等价于 RDF 词项序；平局桶按固定批宽 `512` 调用 `decode_term_ids_batch` 并使用
//!   权威 `sparql_term_cmp`（`BlankNode < NamedNode < Literal < Triple`）裁决。

use crate::algebra::{AggExpr, Expr, GraphName, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::guard::{current_memory_headroom, estimate_term_bytes, MemoryScopeGuard};
use crate::exec::physical::{
    int_literal, sparql_term_cmp, ConcreteGraph, PhysicalOp, RENA_BEST_CANDIDATE, RENA_KNN,
    RENA_KNN_ANN, RENA_SCORE,
};
use crate::exec::ppr::RENA_PPR;
use crate::exec::slot::{slot_val_needs_canon_lookup, SlotEvalEnv, SlotRow, SlotVal};
use crate::exec::stream::{MaterializedStream, RowStream};
use rena_rdf::inline_term::encode_inline_i64;
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Graph, ResolvedGraphPred};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

const MAX_POS_GROUPS: usize = 100_000;
const TIE_DECODE_BATCH: usize = 512;

#[inline]
fn is_prop_fn(iri: &str) -> bool {
    matches!(
        iri,
        RENA_KNN | RENA_KNN_ANN | RENA_SCORE | RENA_BEST_CANDIDATE | RENA_PPR
    )
}

struct GroupPattern<'a> {
    pred_iri: &'a str,
    graph: &'a GraphName,
    o_var: &'a str,
    cnt_var: &'a str,
}

fn match_single_pred_group<'a>(
    op: &'a PhysicalOp,
    group_vars: &'a [Variable],
    aggregations: &'a [(Variable, AggExpr)],
) -> Option<GroupPattern<'a>> {
    if group_vars.len() != 1 || aggregations.len() != 1 {
        return None;
    }
    let PhysicalOp::IndexScan { pattern, graph } = op else {
        return None;
    };
    let TermPat::Var(s_var) = &pattern.s else {
        return None;
    };
    let PredicatePat::Iri(pred_iri) = &pattern.p else {
        return None;
    };
    let TermPat::Var(o_var) = &pattern.o else {
        return None;
    };
    if s_var == o_var || is_prop_fn(pred_iri) {
        return None;
    }
    if group_vars[0].0 != *o_var {
        return None;
    }
    let (cnt_var, agg) = &aggregations[0];
    let ok_agg = match agg {
        AggExpr::Count {
            distinct: false,
            expr: None,
        } => true,
        AggExpr::Count {
            distinct: false,
            expr: Some(e),
        } => matches!(e.as_ref(), Expr::Variable(cv) if cv.0 == *s_var),
        _ => false,
    };
    if !ok_agg {
        return None;
    }
    Some(GroupPattern {
        pred_iri: pred_iri.as_str(),
        graph,
        o_var: o_var.as_str(),
        cnt_var: cnt_var.0.as_str(),
    })
}

struct TieItem {
    term: Term,
    o_id: u64,
    cnt: u64,
    o_asc: bool,
}

impl PartialEq for TieItem {
    fn eq(&self, other: &Self) -> bool {
        self.o_id == other.o_id && self.cnt == other.cnt
    }
}

impl Eq for TieItem {}

impl PartialOrd for TieItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TieItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap 弹出最大值：将排序更靠后者视作 Greater 以便淘汰
        let ord = sparql_term_cmp(&self.term, &other.term);
        let dir_ord = if self.o_asc { ord } else { ord.reverse() };
        dir_ord.then_with(|| self.o_id.cmp(&other.o_id))
    }
}

/// 在 `Slice(start, Some(limit))` 入口尝试拦截 `BSBM_BI1` 形态并输出物化 `SlotRow` 流。
pub(crate) fn try_open_slice_pos_group_topk<G: Graph>(
    input: &PhysicalOp,
    start: usize,
    limit: usize,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<RowStream<G>>, ExprError> {
    if env.state.analyze.is_some() {
        return Ok(None);
    }
    let mut cursor = input;
    while let PhysicalOp::Reduced(inner) = cursor {
        cursor = inner;
    }
    let mut proj_keep: Option<HashSet<&str>> = None;
    if let PhysicalOp::Project {
        input: p_in,
        projection,
    } = cursor
    {
        if !projection.iter().any(|v| v.0 == "*") {
            proj_keep = Some(projection.iter().map(|v| v.0.as_str()).collect());
        }
        cursor = p_in;
        while let PhysicalOp::Reduced(inner) = cursor {
            cursor = inner;
        }
    }
    let PhysicalOp::OrderBy {
        input: ob_in,
        conditions,
    } = cursor
    else {
        return Ok(None);
    };
    let PhysicalOp::Group {
        input: g_in,
        group_vars,
        aggregations,
    } = ob_in.as_ref()
    else {
        return Ok(None);
    };
    let Some(gp) = match_single_pred_group(g_in, group_vars, aggregations) else {
        return Ok(None);
    };
    if conditions.is_empty() || conditions.len() > 2 {
        return Ok(None);
    }
    let (Expr::Variable(c_ord_var), cnt_asc) = &conditions[0] else {
        return Ok(None);
    };
    if c_ord_var.0 != gp.cnt_var {
        return Ok(None);
    }
    let o_asc = if conditions.len() == 2 {
        let (Expr::Variable(o_ord_var), asc) = &conditions[1] else {
            return Ok(None);
        };
        if o_ord_var.0 != gp.o_var {
            return Ok(None);
        }
        Some(*asc)
    } else {
        None
    };

    let Some(mut groups) = fetch_checked_groups(gp.graph, gp.pred_iri, env)? else {
        return Ok(None);
    };
    if groups.is_empty() || start >= groups.len() {
        return Ok(Some(RowStream::Exhausted));
    }

    let mut mem = MemoryScopeGuard::new();
    let track = mem.has_lease();
    let mut mem_bytes = 0u64;
    if track {
        let bytes = (groups.len() as u64).saturating_mul(16).saturating_add(64);
        mem.charge(bytes)?;
        mem_bytes = bytes;
    }

    groups.sort_unstable_by(|a, b| {
        let c = if *cnt_asc {
            a.1.cmp(&b.1)
        } else {
            b.1.cmp(&a.1)
        };
        c.then_with(|| a.0.cmp(&b.0))
    });

    let need = start.saturating_add(limit);
    let mut selected: Vec<(u64, u64)> = Vec::with_capacity(limit.min(groups.len() - start));
    let mut b_start = 0usize;
    while b_start < groups.len() && b_start < need {
        let cnt = groups[b_start].1;
        let mut b_end = b_start + 1;
        while b_end < groups.len() && groups[b_end].1 == cnt {
            b_end += 1;
        }
        if b_end <= start {
            b_start = b_end;
            continue;
        }
        let bucket = &groups[b_start..b_end];
        let keep_end = need.min(b_end) - b_start;
        let skip_in_bucket = start.saturating_sub(b_start);
        match o_asc {
            Some(asc) if bucket.len() > 1 => {
                select_bucket_ties(
                    bucket,
                    keep_end,
                    skip_in_bucket,
                    asc,
                    env,
                    &mut mem,
                    track,
                    &mut mem_bytes,
                    &mut selected,
                )?;
            }
            _ => {
                for &pair in &bucket[skip_in_bucket..keep_end] {
                    selected.push(pair);
                }
            }
        }
        b_start = b_end;
    }

    drop(groups);
    let o_slot = keep_slot(gp.o_var, proj_keep.as_ref(), env);
    let cnt_slot = keep_slot(gp.cnt_var, proj_keep.as_ref(), env);
    let rows = materialize_group_rows(&selected, o_slot, cnt_slot, env)?;
    if track {
        let row_len = env.state.var_layout.total_len() as u64;
        mem.adjust_to((rows.len() as u64).saturating_mul(row_len.saturating_mul(8) + 16))?;
    }
    Ok(Some(RowStream::Materialized(Box::new(
        MaterializedStream::from_rows(rows, mem),
    ))))
}

/// 在无 `OrderBy` 的 `open_group_stream` 入口拦截单变量 `Group([?o], [(?cnt, COUNT)]) -> IndexScan`。
pub(crate) fn try_open_group_pos_group_count<G: Graph>(
    input: &PhysicalOp,
    group_vars: &[Variable],
    aggregations: &[(Variable, AggExpr)],
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<RowStream<G>>, ExprError> {
    if env.state.analyze.is_some() {
        return Ok(None);
    }
    let Some(gp) = match_single_pred_group(input, group_vars, aggregations) else {
        return Ok(None);
    };
    let Some(groups) = fetch_checked_groups(gp.graph, gp.pred_iri, env)? else {
        return Ok(None);
    };
    if groups.is_empty() {
        return Ok(Some(RowStream::Exhausted));
    }
    let mut mem = MemoryScopeGuard::new();
    let track = mem.has_lease();
    if track {
        mem.charge((groups.len() as u64).saturating_mul(16).saturating_add(64))?;
    }
    let o_slot = env.state.var_layout.slot_of(gp.o_var);
    let cnt_slot = env.state.var_layout.slot_of(gp.cnt_var);
    let rows = materialize_group_rows(&groups, o_slot, cnt_slot, env)?;
    drop(groups);
    if track {
        let row_len = env.state.var_layout.total_len() as u64;
        mem.adjust_to((rows.len() as u64).saturating_mul(row_len.saturating_mul(8) + 16))?;
    }
    Ok(Some(RowStream::Materialized(Box::new(
        MaterializedStream::from_rows(rows, mem),
    ))))
}

#[inline]
fn keep_slot<G: Graph>(
    var: &str,
    proj_keep: Option<&HashSet<&str>>,
    env: &SlotEvalEnv<'_, G>,
) -> Option<usize> {
    if let Some(keep) = proj_keep {
        if !keep.contains(var) {
            return None;
        }
    }
    env.state.var_layout.slot_of(var)
}

fn fetch_checked_groups<G: Graph>(
    graph: &GraphName,
    pred_iri: &str,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<Vec<(u64, u64)>>, ExprError> {
    let g_opt = match env.state.effective_default(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            env.check_graph_error()?;
            return Ok(Some(Vec::new()));
        }
        ConcreteGraph::Complex => return Ok(None),
    };
    let (g_id, p_ord) = match env
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri))
    {
        ResolvedGraphPred::Found(g_id, p_ord) => {
            env.check_graph_error()?;
            (g_id, p_ord)
        }
        ResolvedGraphPred::NotFound => {
            env.check_graph_error()?;
            return Ok(Some(Vec::new()));
        }
        ResolvedGraphPred::Unsupported => {
            env.check_graph_error()?;
            return Ok(None);
        }
    };
    let max_groups = match current_memory_headroom() {
        Some(h) => ((h / 32) as usize).min(MAX_POS_GROUPS),
        None => MAX_POS_GROUPS,
    };
    if max_groups == 0 {
        return Ok(None);
    }
    let groups = match env
        .graph
        .group_count_by_pred_object(g_id, p_ord, max_groups)
        .map_err(ExprError::from_storage)?
    {
        Some(g) => {
            env.check_graph_error()?;
            g
        }
        None => {
            env.check_graph_error()?;
            return Ok(None);
        }
    };
    if groups.iter().any(|&(o_id, _)| {
        slot_val_needs_canon_lookup(SlotVal(o_id)) || SlotVal(o_id).top_nibble() == 0xF
    }) {
        return Ok(None);
    }
    Ok(Some(groups))
}

#[allow(clippy::too_many_arguments)]
fn select_bucket_ties<G: Graph>(
    bucket: &[(u64, u64)],
    keep_end: usize,
    skip_in_bucket: usize,
    o_asc: bool,
    env: &mut SlotEvalEnv<'_, G>,
    mem: &mut MemoryScopeGuard,
    track: bool,
    mem_bytes: &mut u64,
    out: &mut Vec<(u64, u64)>,
) -> Result<(), ExprError> {
    if keep_end == 0 {
        return Ok(());
    }
    let mut heap: BinaryHeap<TieItem> = BinaryHeap::with_capacity(keep_end.min(1024));
    let mut id_buf: Vec<u64> = Vec::with_capacity(TIE_DECODE_BATCH);
    let mut term_buf: Vec<Option<Term>> = Vec::with_capacity(TIE_DECODE_BATCH);
    for chunk in bucket.chunks(TIE_DECODE_BATCH) {
        env.tick_checkpoint()?;
        id_buf.clear();
        term_buf.clear();
        for &(o_id, _) in chunk {
            id_buf.push(o_id);
        }
        term_buf.resize(chunk.len(), None);
        env.graph
            .decode_term_ids_batch(&id_buf, &mut term_buf)
            .map_err(ExprError::from_storage)?;
        for (&(o_id, cnt), decoded) in chunk.iter().zip(term_buf.drain(..)) {
            let term = decoded.ok_or_else(|| {
                ExprError::Storage(format!("missing dictionary term for o_id {o_id:#x}"))
            })?;
            let item_bytes = if track {
                estimate_term_bytes(&term).saturating_add(32)
            } else {
                0
            };
            let item = TieItem {
                term,
                o_id,
                cnt,
                o_asc,
            };
            if heap.len() < keep_end {
                if track {
                    mem.charge(item_bytes)?;
                }
                heap.push(item);
            } else if let Some(worst) = heap.peek() {
                if item < *worst {
                    if track {
                        let old_bytes = estimate_term_bytes(&worst.term).saturating_add(32);
                        if item_bytes > old_bytes {
                            mem.charge(item_bytes - old_bytes)?;
                        }
                    }
                    heap.pop();
                    heap.push(item);
                }
            }
        }
    }
    let sorted = heap.into_sorted_vec();
    for item in sorted
        .into_iter()
        .skip(skip_in_bucket)
        .take(keep_end - skip_in_bucket)
    {
        out.push((item.o_id, item.cnt));
    }
    if track {
        mem.adjust_to(*mem_bytes)?;
    }
    Ok(())
}

fn materialize_group_rows<G: Graph>(
    groups: &[(u64, u64)],
    o_slot: Option<usize>,
    cnt_slot: Option<usize>,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Vec<SlotRow>, ExprError> {
    let row_len = env.state.var_layout.total_len();
    let inline_ok = env.graph.supports_inline_ordered_scalars();
    let mut rows = Vec::with_capacity(groups.len());
    for &(o_id, cnt) in groups {
        let mut row = SlotRow::new(row_len);
        if let Some(os) = o_slot {
            row.set(os, SlotVal(o_id));
        }
        if let Some(cs) = cnt_slot {
            let val = if inline_ok {
                if let Ok(ic) = i64::try_from(cnt) {
                    if let Some(enc) = encode_inline_i64(ic) {
                        SlotVal(enc)
                    } else {
                        env.resolve_or_intern(&int_literal(ic))?
                    }
                } else {
                    env.resolve_or_intern(&big_int_literal(cnt))?
                }
            } else if let Ok(ic) = i64::try_from(cnt) {
                env.resolve_or_intern(&int_literal(ic))?
            } else {
                env.resolve_or_intern(&big_int_literal(cnt))?
            };
            row.set(cs, val);
        }
        rows.push(row);
    }
    Ok(rows)
}

#[inline]
fn big_int_literal(v: u64) -> Term {
    Term::Literal(rena_rdf::term::Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(crate::exec::physical::XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}
