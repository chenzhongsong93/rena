//! Issue `#146`：CBO 贪心左深搜索（`12 < n <= 512`）、超阈值短路（`> 512`）与计划树物化。

use crate::algebra::{Expr, GraphPattern, Variable};
use crate::optimize::cbo::cardinality::{
    estimate_filter_selectivity, estimate_join_cbo, CboEstimate,
};
use crate::optimize::cbo::cost::cost_inl_join;
use crate::optimize::cbo::dp::{apply_covering_filters, eval_single_leaf, TreeShape};
use crate::optimize::cbo::join_graph::{
    join_keys_between_varsets, leaf_vars, ClusterLeaf, JoinCluster,
};
use crate::optimize::cbo::{CboContext, NodeCost};
use crate::optimize::estimate::BindingContext;
use std::collections::HashSet;

pub(super) fn run_greedy_left_deep(
    cluster: &JoinCluster,
    ctx: &CboContext<'_>,
) -> (TreeShape, Vec<Expr>) {
    let n = cluster.leaves.len();
    let leaf_v: Vec<HashSet<String>> = cluster.leaves.iter().map(leaf_vars).collect();
    let mut used = vec![false; n];
    let mut bound = cluster.initial_bound.clone();
    let mut cur_vars = HashSet::new();
    let mut cur_est: Option<CboEstimate> = None;
    let mut cur_cost: Option<NodeCost> = None;
    let mut cur_shape: Option<TreeShape> = None;
    let mut applied_filters = 0u64;
    let mut covered_indices: Vec<usize> = Vec::with_capacity(n);

    let mut prereqs_for = vec![Vec::<usize>::new(); n];
    for &(before, after) in &cluster.prereq_edges {
        if before < n && after < n && before != after && !prereqs_for[after].contains(&before) {
            prereqs_for[after].push(before);
        }
    }

    while covered_indices.len() < n {
        let bctx = BindingContext {
            bound_vars: bound.clone(),
        };
        let mut best_choice: Option<(usize, bool, f64)> = None;
        for i in 0..n {
            if used[i] || prereqs_for[i].iter().any(|&p| !used[p]) {
                continue;
            }
            let (mut est, mut cost) = eval_single_leaf(&cluster.leaves[i], &bctx, false, ctx);
            let keys = if covered_indices.is_empty() {
                Vec::new()
            } else {
                join_keys_between_varsets(&cur_vars, &leaf_v[i])
            };
            let connected = covered_indices.is_empty() || !keys.is_empty();

            if let (Some(acc_e), Some(acc_c)) = (&cur_est, cur_cost) {
                let je = estimate_join_cbo(acc_e, &est, &keys, ctx);
                let inl_c = cost_inl_join(
                    acc_c,
                    cost,
                    je.cardinality,
                    true,
                    keys.is_empty(),
                    None,
                    &ctx.weights,
                );
                est = je;
                cost = inl_c;
            }
            for (fi, f) in cluster.filters.iter().enumerate() {
                if fi < 64 && (applied_filters & (1u64 << fi)) != 0 {
                    continue;
                }
                let mut cand_cover = covered_indices.clone();
                cand_cover.push(i);
                if f.cover_mask_hint.iter().all(|li| cand_cover.contains(li)) {
                    let (sel, _) = estimate_filter_selectivity(&f.expr, &est, ctx);
                    est.cardinality = (est.cardinality * sel).max(0.5);
                }
            }
            let score = cost.total_cost + est.cardinality;
            let better = match best_choice {
                None => true,
                Some((bi, bconn, bscore)) => {
                    if connected != bconn {
                        connected
                    } else if (score - bscore).abs() > 1e-9 {
                        score < bscore
                    } else {
                        i < bi
                    }
                }
            };
            if better {
                best_choice = Some((i, connected, score));
            }
        }
        let chosen = best_choice
            .map(|(i, _, _)| i)
            .unwrap_or_else(|| (0..n).find(|&i| !used[i]).unwrap());
        used[chosen] = true;
        covered_indices.push(chosen);
        let (leaf_e, leaf_c) = eval_single_leaf(&cluster.leaves[chosen], &bctx, false, ctx);
        let keys = join_keys_between_varsets(&cur_vars, &leaf_v[chosen]);
        let (next_e, next_c, next_s) = match (cur_est, cur_cost, cur_shape) {
            (Some(ae), Some(ac), Some(ashape)) => {
                let je = estimate_join_cbo(&ae, &leaf_e, &keys, ctx);
                let jc = cost_inl_join(
                    ac,
                    leaf_c,
                    je.cardinality,
                    true,
                    keys.is_empty(),
                    None,
                    &ctx.weights,
                );
                let js = TreeShape::Join {
                    left: Box::new(ashape),
                    right: Box::new(TreeShape::Leaf(chosen)),
                };
                (je, jc, js)
            }
            _ => (leaf_e, leaf_c, TreeShape::Leaf(chosen)),
        };
        cur_vars.extend(leaf_v[chosen].iter().cloned());
        for v in &leaf_v[chosen] {
            bound.insert(Variable(v.clone()));
        }
        let is_root = covered_indices.len() == n;
        let (s2, e2, c2, app2, _) = apply_covering_filters(
            &covered_indices,
            next_s,
            next_e,
            next_c,
            &cur_vars,
            applied_filters,
            &cluster.filters,
            is_root,
            ctx,
        );
        cur_shape = Some(s2);
        cur_est = Some(e2);
        cur_cost = Some(c2);
        applied_filters = app2;
    }

    let mut unpushed = Vec::new();
    for (i, f) in cluster.filters.iter().enumerate() {
        if f.from_outer_wrapper || i >= 64 || (applied_filters & (1u64 << i)) == 0 {
            unpushed.push(f.expr.clone());
        }
    }
    (cur_shape.expect("greedy non-empty"), unpushed)
}

pub(super) fn materialize_tree(
    shape: &TreeShape,
    cluster: &JoinCluster,
    force_join_no_ring_bgp: bool,
) -> GraphPattern {
    enum MStep<'a> {
        Visit(&'a TreeShape),
        WrapFilter(Expr),
        BuildJoin,
    }
    let mut stack = vec![MStep::Visit(shape)];
    let mut vals: Vec<GraphPattern> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            MStep::Visit(TreeShape::Leaf(idx)) => match &cluster.leaves[*idx] {
                ClusterLeaf::Triple { pat, .. } => vals.push(GraphPattern::Bgp(vec![pat.clone()])),
                ClusterLeaf::Opaque(gp) => vals.push(gp.clone()),
            },
            MStep::Visit(TreeShape::Filter { expr, child }) => {
                stack.push(MStep::WrapFilter(expr.clone()));
                stack.push(MStep::Visit(child));
            }
            MStep::Visit(TreeShape::Join { left, right }) => {
                stack.push(MStep::BuildJoin);
                stack.push(MStep::Visit(right));
                stack.push(MStep::Visit(left));
            }
            MStep::WrapFilter(expr) => {
                let inner = vals.pop().expect("materialize filter inner");
                vals.push(GraphPattern::Filter {
                    expr,
                    inner: Box::new(inner),
                });
            }
            MStep::BuildJoin => {
                let right = vals.pop().expect("materialize join right");
                let mut left = vals.pop().expect("materialize join left");
                if !cluster.has_bnode_scope_conflict && !force_join_no_ring_bgp {
                    if let (GraphPattern::Bgp(lp), GraphPattern::Bgp(rp)) = (&mut left, &right) {
                        if rp.len() == 1 {
                            lp.push(rp[0].clone());
                            vals.push(left);
                            continue;
                        }
                    }
                }
                vals.push(GraphPattern::Join(Box::new(left), Box::new(right)));
            }
        }
    }
    vals.pop().expect("materialize root")
}

pub(super) fn emit_short_circuit(cluster: &JoinCluster) -> GraphPattern {
    let mut out: Option<GraphPattern> = None;
    for leaf in &cluster.leaves {
        let gp = match leaf {
            ClusterLeaf::Triple { pat, .. } => GraphPattern::Bgp(vec![pat.clone()]),
            ClusterLeaf::Opaque(g) => g.clone(),
        };
        out = Some(match out {
            None => gp,
            Some(GraphPattern::Bgp(mut lp)) if !cluster.has_bnode_scope_conflict => {
                if let GraphPattern::Bgp(rp) = gp {
                    lp.extend(rp);
                    GraphPattern::Bgp(lp)
                } else {
                    GraphPattern::Join(Box::new(GraphPattern::Bgp(lp)), Box::new(gp))
                }
            }
            Some(prev) => GraphPattern::Join(Box::new(prev), Box::new(gp)),
        });
    }
    out.unwrap_or(GraphPattern::Empty)
}

pub(super) fn wrap_outer_filters(mut inner: GraphPattern, filters: &[Expr]) -> GraphPattern {
    for expr in filters.iter().rev() {
        inner = GraphPattern::Filter {
            expr: expr.clone(),
            inner: Box::new(inner),
        };
    }
    inner
}
