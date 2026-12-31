//! Issue `#146`：物理算子基数估算、I/O·CPU·内存节点代价评估与子节点槽位拆装辅助。

use crate::algebra::{GraphName, TriplePattern};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::exec::physical::{
    agg_may_raise_static_error, expr_may_raise_static_error, graph_binding_var, PhysicalOp,
    RENA_KNN_SCORE_VAR,
};
use crate::optimize::cbo::cardinality::{
    estimate_compiled_range_selectivity, estimate_filter_selectivity,
    estimate_filter_selectivity_fallback, estimate_triple_pattern, resolve_pred_counts,
    CboEstimate,
};
use crate::optimize::cbo::cost::{cost_index_scan, cost_leapfrog};
use crate::optimize::cbo::{CboContext, CostWeights, NodeCost};
use crate::optimize::estimate::{BindingContext, CardinalityEstimator, StatisticsProvider};
use rena_rdf::term::NamedNode;
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub(super) struct CostEntry {
    pub(super) cost: NodeCost,
    pub(super) left: usize,
    pub(super) right: usize,
    pub(super) arity: u8,
}

pub(super) struct BuildNode {
    pub(super) op: PhysicalOp,
    pub(super) est: CboEstimate,
    pub(super) cost: NodeCost,
    pub(super) cost_idx: usize,
    pub(super) vars: HashSet<String>,
    pub(super) height: usize,
    pub(super) unsafe_side: bool,
    pub(super) may_error: bool,
}

pub(super) fn triple_vars(p: &TriplePattern) -> HashSet<String> {
    let mut vars = HashSet::new();
    if let TermPat::Var(v) = &p.s {
        vars.insert(v.clone());
    }
    if let TermPat::Var(v) = &p.o {
        vars.insert(v.clone());
    }
    if let PredicatePat::Path(PathExpr::Iri(v)) = &p.p {
        if let Some(pv) = v.strip_prefix('?') {
            vars.insert(pv.to_string());
        }
    }
    vars
}

pub(super) fn triple_vars_with_graph(p: &TriplePattern, graph: &GraphName) -> HashSet<String> {
    let mut vars = triple_vars(p);
    if let Some(gv) = graph_binding_var(graph) {
        vars.insert(gv.0.clone());
    }
    vars
}

#[inline]
pub(super) fn resolve_graph<'a>(g: &'a GraphName, default_opt: &'a GraphName) -> &'a GraphName {
    if matches!(g, GraphName::Default) {
        default_opt
    } else {
        g
    }
}

pub(super) fn empty_cbo_est(card: f64) -> CboEstimate {
    CboEstimate {
        cardinality: card.max(0.0),
        multiplicities: Vec::new(),
        var_domains: Vec::new(),
        var_predicates: Vec::new(),
        var_pred_roles: Vec::new(),
        consumed_pairs: Vec::new(),
        has_real_stats: false,
        range_vars_used: HashSet::new(),
    }
}

pub(super) fn unary_child_slot(op: &mut PhysicalOp) -> Option<&mut Box<PhysicalOp>> {
    Some(match op {
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::Extend { input, .. }
        | PhysicalOp::PprPipe { input, .. }
        | PhysicalOp::ScorePipe { input, .. }
        | PhysicalOp::Group { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::Distinct(input)
        | PhysicalOp::Reduced(input)
        | PhysicalOp::OrderBy { input, .. }
        | PhysicalOp::Slice { input, .. }
        | PhysicalOp::Service { inner: input, .. }
        | PhysicalOp::BackfillGraphVar { input, .. }
        | PhysicalOp::ForEachGraph { inner: input, .. } => input,
        _ => return None,
    })
}

#[inline]
fn make_cbo_ctx<'a>(
    stats: Option<&'a dyn StatisticsProvider>,
    est: Option<&'a dyn CardinalityEstimator>,
    g: &'a GraphName,
    default_opt: &'a GraphName,
    w: &CostWeights,
) -> CboContext<'a> {
    CboContext {
        stats,
        est,
        graph: resolve_graph(g, default_opt),
        weights: *w,
        allow_wcoj: true,
        limit_hint: None,
    }
}

pub(super) fn finish_leaf(
    op: PhysicalOp,
    est_ref: Option<&dyn CardinalityEstimator>,
    default_opt_graph: &GraphName,
    w: &CostWeights,
    arena: &mut Vec<CostEntry>,
) -> BuildNode {
    let stats = est_ref.and_then(|e| e.stats_provider());
    let (est, cost, vars, unsafe_side, may_error) = match &op {
        PhysicalOp::IndexScan { pattern, graph } => {
            let ctx = make_cbo_ctx(stats, est_ref, graph, default_opt_graph, w);
            let e = estimate_triple_pattern(pattern, &BindingContext::default(), &ctx);
            let c = cost_index_scan(e.cardinality, false, None, w);
            (e, c, triple_vars_with_graph(pattern, graph), false, false)
        }
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            constraints,
            residual,
            ..
        } => {
            let ctx = make_cbo_ctx(stats, est_ref, graph, default_opt_graph, w);
            let mut e = estimate_triple_pattern(pattern, &BindingContext::default(), &ctx);
            let mut sel_applied = false;
            if let (Some(st), PredicatePat::Iri(iri)) = (stats, &pattern.p) {
                let pred = NamedNode::new(iri.clone());
                if let Some((total, _ds, _do, bg)) = resolve_pred_counts(st, &pred, ctx.graph) {
                    if let Some(hists) = st.predicate_inline_histograms_in(&pred, bg.as_ref()) {
                        if let Some(sel) =
                            estimate_compiled_range_selectivity(constraints, hists, total)
                        {
                            e.cardinality = (e.cardinality * sel).max(0.5);
                            sel_applied = true;
                        }
                    }
                }
            }
            if !sel_applied && !constraints.is_empty() {
                e.cardinality =
                    (e.cardinality * 0.25f64.powi(constraints.len().min(3) as i32)).max(0.5);
            }
            if let Some(res) = residual {
                e.cardinality =
                    (e.cardinality * estimate_filter_selectivity_fallback(res)).max(0.5);
            }
            let c = cost_index_scan(e.cardinality, true, None, w);
            let err = residual.as_ref().is_some_and(expr_may_raise_static_error);
            (e, c, triple_vars_with_graph(pattern, graph), false, err)
        }
        PhysicalOp::KnnScan { node_var, k, .. } | PhysicalOp::KnnAnnScan { node_var, k, .. } => {
            let vars = HashSet::from([node_var.clone(), RENA_KNN_SCORE_VAR.to_string()]);
            let card = (*k as f64).max(1.0);
            let c = NodeCost::new(
                card,
                w.rand_probe_io,
                w.rand_probe_io,
                card * w.cpu_tuple,
                0.0,
            );
            (empty_cbo_est(card), c, vars, true, false)
        }
        PhysicalOp::PprScan {
            node_var,
            seed_var,
            seeds,
            ..
        } => {
            let mut vars = HashSet::from([RENA_KNN_SCORE_VAR.to_string()]);
            if seed_var.is_none() {
                vars.insert(node_var.clone());
            }
            let card = (seeds.len().max(1) as f64) * 32.0;
            let c = NodeCost::new(
                card,
                w.rand_probe_io,
                w.rand_probe_io,
                card * w.cpu_tuple,
                0.0,
            );
            (empty_cbo_est(card), c, vars, true, false)
        }
        PhysicalOp::ScoreScan { node_var, .. } | PhysicalOp::BestCandidateScan { node_var, .. } => {
            let vars = HashSet::from([node_var.clone(), RENA_KNN_SCORE_VAR.to_string()]);
            let c = NodeCost::new(
                128.0,
                w.rand_probe_io,
                w.rand_probe_io,
                128.0 * w.cpu_tuple,
                0.0,
            );
            (empty_cbo_est(128.0), c, vars, true, false)
        }
        PhysicalOp::Values { vars, rows } => {
            let vset: HashSet<String> = vars.iter().map(|v| v.0.clone()).collect();
            let card = rows.len() as f64;
            let est = CboEstimate {
                cardinality: card,
                multiplicities: vars.iter().map(|v| (v.clone(), card.max(1.0))).collect(),
                var_domains: Vec::new(),
                var_predicates: Vec::new(),
                var_pred_roles: Vec::new(),
                consumed_pairs: Vec::new(),
                has_real_stats: true,
                range_vars_used: HashSet::new(),
            };
            let c = NodeCost::new(card, 0.0, 0.0, card * w.cpu_tuple, card * w.mem_row_penalty);
            (est, c, vset, false, false)
        }
        PhysicalOp::PathScan {
            subject, object, ..
        } => {
            let mut vars = HashSet::new();
            if let TermPat::Var(v) = subject {
                vars.insert(v.clone());
            }
            if let TermPat::Var(v) = object {
                vars.insert(v.clone());
            }
            let c = NodeCost::new(64.0, w.rand_probe_io, 8.0, 64.0 * w.cpu_tuple, 4.0);
            (empty_cbo_est(64.0), c, vars, false, false)
        }
        PhysicalOp::Leapfrog {
            atoms,
            var_order,
            graph,
        } => {
            let ctx = make_cbo_ctx(stats, est_ref, graph, default_opt_graph, w);
            let mut prod = 1.0f64;
            let mut has_real = false;
            for a in atoms {
                let e = estimate_triple_pattern(a, &BindingContext::default(), &ctx);
                prod *= e.cardinality.max(1.0);
                has_real |= e.has_real_stats;
            }
            let agm = prod.sqrt().max(1.0);
            let vset: HashSet<String> = var_order.iter().map(|v| v.0.clone()).collect();
            let est = CboEstimate {
                cardinality: agm,
                multiplicities: var_order
                    .iter()
                    .map(|v| (v.clone(), agm.max(1.0)))
                    .collect(),
                var_domains: Vec::new(),
                var_predicates: Vec::new(),
                var_pred_roles: Vec::new(),
                consumed_pairs: Vec::new(),
                has_real_stats: has_real,
                range_vars_used: HashSet::new(),
            };
            (
                est,
                cost_leapfrog(atoms.len(), agm, agm, w),
                vset,
                false,
                false,
            )
        }
        PhysicalOp::GraphNames { graph } => {
            let vars = graph_binding_var(graph)
                .into_iter()
                .map(|v| v.0.clone())
                .collect();
            (
                empty_cbo_est(8.0),
                NodeCost::new(8.0, 0.1, 0.2, 0.4, 0.0),
                vars,
                false,
                false,
            )
        }
        PhysicalOp::Empty => (
            empty_cbo_est(1.0),
            NodeCost::new(1.0, 0.0, 0.0, 0.05, 0.0),
            HashSet::new(),
            false,
            false,
        ),
        _ => unreachable!("non-leaf in finish_leaf"),
    };
    let cost_idx = arena.len();
    arena.push(CostEntry {
        cost,
        left: usize::MAX,
        right: usize::MAX,
        arity: 0,
    });
    BuildNode {
        op,
        est,
        cost,
        cost_idx,
        vars,
        height: 0,
        unsafe_side,
        may_error,
    }
}

pub(super) fn finish_unary(
    mut shell: PhysicalOp,
    child: BuildNode,
    est_ref: Option<&dyn CardinalityEstimator>,
    default_opt_graph: &GraphName,
    w: &CostWeights,
    arena: &mut Vec<CostEntry>,
) -> BuildNode {
    let mut vars = child.vars;
    let mut est = child.est;
    let mut unsafe_side = child.unsafe_side;
    let mut may_error = child.may_error;
    let ccost = child.cost;
    let stats = est_ref.and_then(|e| e.stats_provider());

    let cost = match &shell {
        PhysicalOp::Filter { expr, graph, .. } => {
            let ctx = CboContext {
                stats,
                est: est_ref,
                graph: resolve_graph(graph, default_opt_graph),
                weights: *w,
                allow_wcoj: true,
                limit_hint: None,
            };
            let (sel, _) = estimate_filter_selectivity(expr, &est, &ctx);
            est.cardinality = (est.cardinality * sel).max(0.5);
            for (_, d) in &mut est.multiplicities {
                *d = d.min(est.cardinality).max(1.0);
            }
            may_error |= expr_may_raise_static_error(expr);
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost + ccost.est_rows * w.cpu_tuple,
                ccost.mem_cost,
            )
        }
        PhysicalOp::Extend { var, expr, .. } => {
            vars.insert(var.0.clone());
            may_error |= expr_may_raise_static_error(expr);
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost + est.cardinality * w.cpu_tuple,
                ccost.mem_cost,
            )
        }
        PhysicalOp::PprPipe { node_var, .. } => {
            vars.insert(node_var.clone());
            vars.insert(RENA_KNN_SCORE_VAR.to_string());
            unsafe_side = true;
            let rows = (est.cardinality * 8.0).max(1.0);
            est.cardinality = rows;
            NodeCost::new(
                rows,
                ccost.total_cost,
                ccost.io_cost,
                ccost.cpu_cost + rows * w.cpu_tuple,
                ccost.mem_cost + rows * w.mem_row_penalty,
            )
        }
        PhysicalOp::ScorePipe { node_var, .. } => {
            vars.insert(node_var.clone());
            vars.insert(RENA_KNN_SCORE_VAR.to_string());
            unsafe_side = true;
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost + est.cardinality * 2.0 * w.cpu_tuple,
                ccost.mem_cost,
            )
        }
        PhysicalOp::Group {
            group_vars,
            aggregations,
            ..
        } => {
            vars.clear();
            for v in group_vars {
                vars.insert(v.0.clone());
            }
            for (v, agg) in aggregations {
                vars.insert(v.0.clone());
                may_error |= agg_may_raise_static_error(agg);
            }
            let out = if group_vars.is_empty() {
                1.0
            } else {
                (est.cardinality * 0.5).max(1.0)
            };
            est.cardinality = out;
            NodeCost::new(
                out,
                ccost.total_cost,
                ccost.io_cost,
                ccost.cpu_cost + ccost.est_rows * w.cpu_hash_build,
                ccost.mem_cost + out * w.mem_row_penalty,
            )
        }
        PhysicalOp::Project { projection, .. } => {
            if !projection.iter().any(|v| v.0 == "*") {
                vars = projection.iter().map(|v| v.0.clone()).collect();
            }
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost + est.cardinality * 0.01,
                ccost.mem_cost,
            )
        }
        PhysicalOp::Distinct(_) => {
            let out = (est.cardinality * 0.7).max(if est.cardinality == 0.0 { 0.0 } else { 1.0 });
            est.cardinality = out;
            NodeCost::new(
                out,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost + ccost.est_rows * w.cpu_hash_probe,
                ccost.mem_cost + out * w.mem_row_penalty,
            )
        }
        PhysicalOp::Reduced(_) => NodeCost::new(
            est.cardinality,
            ccost.startup_cost,
            ccost.io_cost,
            ccost.cpu_cost + est.cardinality * 0.02,
            ccost.mem_cost,
        ),
        PhysicalOp::OrderBy { conditions, .. } => {
            may_error |= conditions
                .iter()
                .any(|(e, _)| expr_may_raise_static_error(e));
            let n = est.cardinality.max(1.0);
            NodeCost::new(
                est.cardinality,
                ccost.total_cost,
                ccost.io_cost,
                ccost.cpu_cost + n * n.ln().max(1.0) * w.cpu_tuple,
                ccost.mem_cost + n * w.mem_row_penalty,
            )
        }
        PhysicalOp::Slice { start, length, .. } => {
            let rem = (est.cardinality - *start as f64).max(0.0);
            est.cardinality = length.map_or(rem, |l| rem.min(l as f64));
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost,
                ccost.mem_cost,
            )
        }
        PhysicalOp::Service { silent, .. } => {
            unsafe_side = true;
            may_error |= !silent;
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost + 50.0,
                ccost.io_cost + 50.0,
                ccost.cpu_cost + est.cardinality * w.cpu_tuple,
                ccost.mem_cost,
            )
        }
        PhysicalOp::BackfillGraphVar { var, hidden, .. } => {
            vars.remove(&hidden.0);
            vars.insert(var.0.clone());
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost,
                ccost.cpu_cost,
                ccost.mem_cost,
            )
        }
        PhysicalOp::ForEachGraph { graph, .. } => {
            if let GraphName::Variable(v) = graph {
                vars.insert(v.0.clone());
            }
            NodeCost::new(
                est.cardinality,
                ccost.startup_cost,
                ccost.io_cost * 2.0,
                ccost.cpu_cost * 2.0,
                ccost.mem_cost,
            )
        }
        _ => unreachable!("non-unary in finish_unary"),
    };

    *unary_child_slot(&mut shell).expect("unary slot").as_mut() = child.op;
    let cost_idx = arena.len();
    arena.push(CostEntry {
        cost,
        left: child.cost_idx,
        right: usize::MAX,
        arity: 1,
    });
    BuildNode {
        op: shell,
        est,
        cost,
        cost_idx,
        vars,
        height: child.height.saturating_add(1),
        unsafe_side,
        may_error,
    }
}
