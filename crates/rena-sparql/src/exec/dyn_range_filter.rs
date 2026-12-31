//! Issue `#212` (`RENA-QUERY-I212-02`): 运行期动态单值范围下推（`DynRangeScanStream`）。
//!
//! 拦截 `build_stream_inner_at` 中 `spine.into_iter().rev()` 循环前的 `[JoinRight, Filter*]` 切片，
//! 剥离右支包裹 `IndexScan` 的纯确定性 `Filter` 入残差，运行期经 `eval_slot_expr` +
//! `range_pushdown::parse_scalar_bound` 复用 `0xA..=0xE` 全族端点矩阵（静态错必上抛、值错作 false、
//! 非标量或 `OrderedRangeStream::open` 返 `None` 逐行安全回退）。

use crate::algebra::{Expr, GraphName, TriplePattern};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::physical::{
    expr_may_raise_static_error, ConcreteGraph, OrderedRangeStream, PhysicalOp,
    RENA_BEST_CANDIDATE, RENA_KNN, RENA_KNN_ANN, RENA_SCORE,
};
use crate::exec::ppr::RENA_PPR;
use crate::exec::range_pushdown::{
    compile_constraints, parse_scalar_bound, ActiveRangeSegments, RangeCmpOp, ScalarRangeConstraint,
};
use crate::exec::slot::{slot_val_needs_canon_lookup, SlotEvalEnv, SlotRow, SlotVal};
use crate::exec::slot_expr::{eval_slot_expr, eval_slot_filter};
use crate::exec::stream::{
    build_leaf_stream_at_pub, open_id_scan_stream_pub, pattern_is_simple_id_scan,
    term_pat_const_to_term, RowStream, SpineFrame,
};
use crate::optimize::rewrite::analysis::{expr_free_vars, expr_is_pure_deterministic};
use rena_rdf::dict::{is_dict_term_id, is_inline_term_id};
use rena_rdf::term::NamedNode;
use rena_storage::{Graph, PredObjectTagMask, ResolvedGraphPred, ResolvedTermId};
use std::collections::HashSet;

const MAX_CONST_OBJ_ANCHOR_ROWS: usize = 64;

#[inline]
fn is_prop_fn(iri: &str) -> bool {
    matches!(
        iri,
        RENA_KNN | RENA_KNN_ANN | RENA_SCORE | RENA_BEST_CANDIDATE | RENA_PPR
    )
}

#[derive(Clone)]
struct DynSpec {
    op: RangeCmpOp,
    side_expr: Expr,
    full_expr: Expr,
}

enum ActiveProbe<G: Graph> {
    Range {
        stream: OrderedRangeStream,
        segments: ActiveRangeSegments,
        active_constraints: Vec<ScalarRangeConstraint>,
    },
    Fallback {
        stream: RowStream<G>,
        dyn_exprs: Vec<Expr>,
    },
}

pub(crate) struct DynRangeScanStream<G: Graph> {
    left: RowStream<G>,
    left_buf: SlotRow,
    has_left: bool,
    g_id: u64,
    p_ord: u32,
    tags: PredObjectTagMask,
    r_pattern: TriplePattern,
    r_graph: GraphName,
    filter_graph: GraphName,
    s_const: Option<u64>,
    left_s_slot: Option<usize>,
    s_slot: Option<usize>,
    o_slot: Option<usize>,
    dyn_specs: Vec<DynSpec>,
    static_constraints: Vec<ScalarRangeConstraint>,
    residual: Option<Expr>,
    active: Option<ActiveProbe<G>>,
    depth: usize,
    exhausted: bool,
}

impl<G: Graph> DynRangeScanStream<G> {
    pub(crate) fn take_child_streams(&mut self, out: &mut Vec<RowStream<G>>) {
        out.push(std::mem::replace(&mut self.left, RowStream::Exhausted));
        if let Some(ActiveProbe::Fallback { stream, .. }) = self.active.as_mut() {
            out.push(std::mem::replace(stream, RowStream::Exhausted));
        }
    }

    fn open_for_current_left(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<Option<ActiveProbe<G>>, ExprError> {
        let mut all = Vec::with_capacity(self.static_constraints.len() + self.dyn_specs.len());
        all.extend(self.static_constraints.iter().cloned());
        let mut need_fb = false;
        for dc in &self.dyn_specs {
            let val = match eval_slot_expr(&dc.side_expr, &self.left_buf, &self.filter_graph, env) {
                Ok(v) => v,
                Err(e) if e.is_static() => return Err(e),
                Err(_) => return Ok(None),
            };
            if val.is_unbound() {
                return Ok(None);
            }
            let term = env.decode_slot(val)?;
            let Some(bound) = parse_scalar_bound(&Expr::Term(term)) else {
                need_fb = true;
                break;
            };
            all.push(ScalarRangeConstraint {
                op: dc.op,
                bound,
                expr: dc.full_expr.clone(),
            });
        }
        if !need_fb {
            let segments = compile_constraints(&all, self.tags);
            if segments.outer.is_empty() {
                env.check_graph_error()?;
                return Ok(None);
            }
            match OrderedRangeStream::open(
                env.graph,
                self.g_id,
                self.p_ord,
                &segments.outer,
                self.tags,
                false,
                false,
            )? {
                Some(stream) => {
                    return Ok(Some(ActiveProbe::Range {
                        stream,
                        segments,
                        active_constraints: all,
                    }));
                }
                None => env.check_graph_error()?,
            }
        }
        let stream = open_id_scan_stream_pub(&self.r_pattern, &self.r_graph, env, self.depth + 1)?;
        let dyn_exprs = self.dyn_specs.iter().map(|d| d.full_expr.clone()).collect();
        Ok(Some(ActiveProbe::Fallback { stream, dyn_exprs }))
    }

    pub(crate) fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.exhausted {
            return Ok(false);
        }
        loop {
            if !self.has_left {
                self.left_buf.clear();
                if !self.left.next_row(env, &mut self.left_buf)? {
                    self.exhausted = true;
                    self.active = None;
                    return Ok(false);
                }
                env.tick_checkpoint()?;
                self.has_left = true;
                self.active = self.open_for_current_left(env)?;
                if self.active.is_none() {
                    self.has_left = false;
                    continue;
                }
            }
            let (mut row_done, mut matched) = (false, false);
            match self.active.as_mut().expect("active checked") {
                ActiveProbe::Range {
                    stream,
                    segments,
                    active_constraints,
                } => match stream.next_pair()? {
                    Some((s_id, o_id)) => {
                        if let Some(sc) = self.s_const {
                            if !slot_eq(SlotVal(s_id), SlotVal(sc), env)? {
                                env.tick_checkpoint()?;
                                continue;
                            }
                        } else if let Some(ls) = self.left_s_slot {
                            let exp = self.left_buf.get(ls);
                            if !exp.is_unbound() && !slot_eq(SlotVal(s_id), exp, env)? {
                                env.tick_checkpoint()?;
                                continue;
                            }
                        }
                        out.copy_from_row(&self.left_buf);
                        if let Some(ss) = self.s_slot {
                            if out.get(ss).is_unbound() {
                                out.set(ss, SlotVal(s_id));
                            }
                        }
                        if let Some(os) = self.o_slot {
                            out.set(os, SlotVal(o_id));
                        }
                        let mut ok = segments.is_in_inner(o_id)
                            || eval_all_exprs(
                                active_constraints.iter().map(|c| &c.expr),
                                out,
                                &self.filter_graph,
                                env,
                            )?;
                        if ok {
                            if let Some(res) = self.residual.as_ref() {
                                ok = eval_bool(res, out, &self.filter_graph, env)?;
                            }
                        }
                        matched = ok;
                    }
                    None => {
                        env.check_graph_error()?;
                        row_done = true;
                    }
                },
                ActiveProbe::Fallback { stream, dyn_exprs } => {
                    let mut rbuf = SlotRow::new(env.state.var_layout.total_len());
                    if stream.next_row(env, &mut rbuf)? {
                        out.copy_from_row(&self.left_buf);
                        if let Some(ls) = self.left_s_slot {
                            let (lv, rv) = (self.left_buf.get(ls), rbuf.get(ls));
                            if !lv.is_unbound() && !rv.is_unbound() && !slot_eq(lv, rv, env)? {
                                continue;
                            }
                        }
                        for i in 0..env.state.var_layout.total_len() {
                            let rv = rbuf.get(i);
                            if !rv.is_unbound() && out.get(i).is_unbound() {
                                out.set(i, rv);
                            }
                        }
                        matched = eval_all_exprs(dyn_exprs.iter(), out, &self.filter_graph, env)?
                            && eval_all_exprs(
                                self.static_constraints.iter().map(|c| &c.expr),
                                out,
                                &self.filter_graph,
                                env,
                            )?
                            && self
                                .residual
                                .as_ref()
                                .map_or(Ok(true), |r| eval_bool(r, out, &self.filter_graph, env))?;
                    } else {
                        row_done = true;
                    }
                }
            }
            if row_done {
                self.active = None;
                self.has_left = false;
                continue;
            }
            if matched {
                env.row_checkpoint()?;
                return Ok(true);
            }
        }
    }
}

#[inline]
fn eval_bool<G: Graph>(
    e: &Expr,
    row: &SlotRow,
    g: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    match eval_slot_filter(e, row, g, env) {
        Ok(b) => Ok(b),
        Err(err) if err.is_static() => Err(err),
        Err(_) => Ok(false),
    }
}

fn eval_all_exprs<'a, G: Graph>(
    es: impl IntoIterator<Item = &'a Expr>,
    row: &SlotRow,
    g: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    for e in es {
        if !eval_bool(e, row, g, env)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[inline]
fn slot_eq<G: Graph>(
    a: SlotVal,
    b: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    if a.0 == b.0 {
        return Ok(true);
    }
    if !slot_val_needs_canon_lookup(a) && !slot_val_needs_canon_lookup(b) {
        return Ok(false);
    }
    Ok(env.canon_key(a)? == env.canon_key(b)?)
}

fn flatten_and(expr: &Expr, out: &mut Vec<Expr>) {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        if let Expr::And(l, r) = cur {
            stack.push(r);
            stack.push(l);
        } else {
            out.push(cur.clone());
        }
    }
}

fn strip_right_filters<'a>(
    mut op: &'a PhysicalOp,
    collected: &mut Vec<(&'a Expr, &'a GraphName)>,
) -> Option<(&'a TriplePattern, &'a GraphName)> {
    while let PhysicalOp::Filter { input, expr, graph } = op {
        if expr_may_raise_static_error(expr) || !expr_is_pure_deterministic(expr) {
            return None;
        }
        collected.push((expr, graph));
        op = input;
    }
    match op {
        PhysicalOp::IndexScan { pattern, graph } => Some((pattern, graph)),
        _ => None,
    }
}

fn left_anchor_vars<G: Graph>(
    tail: &PhysicalOp,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<HashSet<String>>, ExprError> {
    let PhysicalOp::IndexScan { pattern, graph } = tail else {
        return Ok(None);
    };
    if !pattern_is_simple_id_scan(pattern) {
        return Ok(None);
    }
    if matches!(&pattern.s, TermPat::Literal(..)) {
        return Ok(None);
    }
    let ConcreteGraph::Single(g_opt) = env.state.effective_default(graph) else {
        return Ok(None);
    };
    let const_s = matches!(&pattern.s, TermPat::Iri(_) | TermPat::BlankNode(_));
    let const_o = matches!(
        &pattern.o,
        TermPat::Iri(_) | TermPat::BlankNode(_) | TermPat::Literal(..)
    );
    if !const_s && !const_o {
        return Ok(None);
    }
    if !const_s {
        let (PredicatePat::Iri(p_iri), Some(handle)) =
            (&pattern.p, env.graph.parallel_read_handle())
        else {
            return Ok(None);
        };
        let ResolvedGraphPred::Found(g_id, p_ord) = env
            .graph
            .resolve_graph_pred_ids(g_opt, &NamedNode::new(p_iri.as_str()))
        else {
            env.check_graph_error()?;
            return Ok(None);
        };
        let Some(o_term) = term_pat_const_to_term(&pattern.o) else {
            return Ok(None);
        };
        let ResolvedTermId::Found(o_id) = env.graph.resolve_term_id(&o_term) else {
            env.check_graph_error()?;
            return Ok(None);
        };
        let est = handle
            .estimate_id_scan_count(g_id, None, Some(p_ord), Some(o_id))
            .map_err(ExprError::from_storage)?;
        if est > MAX_CONST_OBJ_ANCHOR_ROWS {
            return Ok(None);
        }
    }
    let mut vars = HashSet::new();
    if let TermPat::Var(sv) = &pattern.s {
        vars.insert(sv.clone());
    }
    if let TermPat::Var(ov) = &pattern.o {
        vars.insert(ov.clone());
    }
    if let PredicatePat::Path(PathExpr::Iri(pv)) = &pattern.p {
        if let Some(name) = pv.strip_prefix('?') {
            vars.insert(name.to_string());
        }
    }
    Ok(Some(vars))
}

/// 在 `build_stream_inner_at` 循环前尝试消费 `[JoinRight, Filter*]` 切片。
pub(crate) fn try_consume_dyn_range_spine<G: Graph>(
    tail: &PhysicalOp,
    spine: &[(usize, SpineFrame<'_>)],
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    tail_id: usize,
) -> Result<Option<(RowStream<G>, usize)>, ExprError> {
    if env.state.analyze.is_some() || !env.graph.supports_inline_ordered_scalars() {
        return Ok(None);
    }
    let mut rev = spine.iter().rev();
    let Some((_, SpineFrame::JoinRight { right, .. })) = rev.next() else {
        return Ok(None);
    };
    let mut r_filters = Vec::new();
    let Some((r_pat, r_graph)) = strip_right_filters(right, &mut r_filters) else {
        return Ok(None);
    };
    let r_g_opt = match env.state.effective_default(r_graph) {
        ConcreteGraph::Single(g) => g.cloned(),
        _ => return Ok(None),
    };
    if r_filters.iter().any(|(_, g)| *g != r_graph) {
        return Ok(None);
    }
    let (PredicatePat::Iri(r_pred), TermPat::Var(o_var)) = (&r_pat.p, &r_pat.o) else {
        return Ok(None);
    };
    if is_prop_fn(r_pred)
        || matches!(&r_pat.s, TermPat::Literal(..))
        || matches!(&r_pat.s, TermPat::Var(sv) if sv == o_var)
    {
        return Ok(None);
    }
    let Some(left_vars) = left_anchor_vars(tail, env)? else {
        return Ok(None);
    };
    if left_vars.contains(o_var) {
        return Ok(None);
    }

    let (mut consumed, mut all_exprs) = (1usize, Vec::new());
    for (re, _) in r_filters {
        flatten_and(re, &mut all_exprs);
    }
    for (_, frame) in rev {
        match frame {
            SpineFrame::Filter { expr, graph }
                if *graph == r_graph && !expr_may_raise_static_error(expr) =>
            {
                flatten_and(expr, &mut all_exprs);
                consumed += 1;
            }
            _ => break,
        }
    }
    if consumed < 2 || all_exprs.is_empty() {
        return Ok(None);
    }

    let (mut dyn_specs, mut static_cs, mut residuals) = (Vec::new(), Vec::new(), Vec::new());
    for item in all_exprs {
        if let Some((op, side)) = extract_bound_side(&item, o_var) {
            if let Some(bound) = parse_scalar_bound(side) {
                static_cs.push(ScalarRangeConstraint {
                    op,
                    bound,
                    expr: item,
                });
                continue;
            }
            let fv = expr_free_vars(side);
            if !fv.is_empty()
                && !fv.contains(o_var)
                && fv.is_subset(&left_vars)
                && !expr_may_raise_static_error(side)
                && expr_is_pure_deterministic(side)
            {
                dyn_specs.push(DynSpec {
                    op,
                    side_expr: side.clone(),
                    full_expr: item,
                });
                continue;
            }
        }
        residuals.push(item);
    }
    if dyn_specs.is_empty() {
        return Ok(None);
    }
    let residual = residuals
        .into_iter()
        .reduce(|a, b| Expr::And(Box::new(a), Box::new(b)));
    if residual.as_ref().is_some_and(expr_may_raise_static_error) {
        return Ok(None);
    }

    let (g_id, p_ord) = match env
        .graph
        .resolve_graph_pred_ids(r_g_opt.as_ref(), &NamedNode::new(r_pred.as_str()))
    {
        ResolvedGraphPred::Found(g, p) => {
            env.check_graph_error()?;
            (g, p)
        }
        ResolvedGraphPred::NotFound => {
            env.check_graph_error()?;
            return Ok(Some((RowStream::Exhausted, consumed)));
        }
        ResolvedGraphPred::Unsupported => return Ok(None),
    };
    let Some(tags) = env.graph.inspect_pred_object_tags(g_id, p_ord) else {
        env.check_graph_error()?;
        return Ok(None);
    };
    if tags.is_empty() {
        env.check_graph_error()?;
        return Ok(Some((RowStream::Exhausted, consumed)));
    }
    let s_const = match &r_pat.s {
        TermPat::Var(_) => None,
        other => {
            let Some(t) = term_pat_const_to_term(other) else {
                return Ok(None);
            };
            match env.graph.resolve_term_id(&t) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    Some(id)
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(Some((RowStream::Exhausted, consumed)));
                }
                _ => {
                    env.check_graph_error()?;
                    return Ok(None);
                }
            }
        }
    };
    let (left_s_slot, s_slot) = match &r_pat.s {
        TermPat::Var(sv) => {
            let s = env.state.var_layout.slot_of(sv);
            (left_vars.contains(sv).then_some(s).flatten(), s)
        }
        _ => (None, None),
    };
    let o_slot = env.state.var_layout.slot_of(o_var);
    let left = build_leaf_stream_at_pub(tail, env, depth + 1, tail_id)?;
    let row_len = env.state.var_layout.total_len();
    Ok(Some((
        RowStream::DynRangeScan(Box::new(DynRangeScanStream {
            left,
            left_buf: SlotRow::new(row_len),
            has_left: false,
            g_id,
            p_ord,
            tags,
            r_pattern: r_pat.clone(),
            r_graph: r_graph.clone(),
            filter_graph: r_graph.clone(),
            s_const,
            left_s_slot,
            s_slot,
            o_slot,
            dyn_specs,
            static_constraints: static_cs,
            residual,
            active: None,
            depth,
            exhausted: false,
        })),
        consumed,
    )))
}

fn extract_bound_side<'a>(expr: &'a Expr, target_var: &str) -> Option<(RangeCmpOp, &'a Expr)> {
    let (op, lhs, rhs) = match expr {
        Expr::Lt(l, r) => (RangeCmpOp::Lt, l.as_ref(), r.as_ref()),
        Expr::Le(l, r) => (RangeCmpOp::Le, l.as_ref(), r.as_ref()),
        Expr::Gt(l, r) => (RangeCmpOp::Gt, l.as_ref(), r.as_ref()),
        Expr::Ge(l, r) => (RangeCmpOp::Ge, l.as_ref(), r.as_ref()),
        Expr::Eq(l, r) => (RangeCmpOp::Eq, l.as_ref(), r.as_ref()),
        _ => return None,
    };
    if matches!(lhs, Expr::Variable(v) if v.0 == target_var) {
        Some((op, rhs))
    } else if matches!(rhs, Expr::Variable(v) if v.0 == target_var) {
        Some((op.flip(), lhs))
    } else {
        None
    }
}
