//! Issue `#146`：CBO 连接树搜索（`n <= 12` 连通子图 DPccp + `<= 512` 左深贪心 + `> 512` 短路）。

use crate::algebra::{Expr, GraphPattern};
use crate::optimize::cbo::cardinality::{
    estimate_filter_selectivity, estimate_opaque_pattern, estimate_triple_pattern, CboEstimate,
};
use crate::optimize::cbo::cost::{cost_index_scan, should_route_wcoj_ring};
use crate::optimize::cbo::dp_greedy::{
    emit_short_circuit, materialize_tree, run_greedy_left_deep, wrap_outer_filters,
};
use crate::optimize::cbo::dp_state::{
    build_dp_schema_and_leaves, commit_best_subset, eval_and_update_split, is_pure_single_hub_star,
    CompactDpEntry, DpArena, DpBestMeta, DpChoice, DpSchema, FilterPlan,
};
use crate::optimize::cbo::join_graph::{leaf_vars, ClusterLeaf, FilterConstraint, JoinCluster};
use crate::optimize::cbo::{CboContext, NodeCost};
use crate::optimize::estimate::BindingContext;
use crate::optimize::ring;
use std::collections::HashSet;

pub const CBO_DP_MAX_LEAVES: usize = 12;
pub const CBO_GREEDY_SHORT_CIRCUIT: usize = 512;

#[derive(Clone)]
pub(super) enum TreeShape {
    Leaf(usize),
    Filter {
        expr: Expr,
        child: Box<TreeShape>,
    },
    Join {
        left: Box<TreeShape>,
        right: Box<TreeShape>,
    },
}

pub(super) fn leaf_is_range_candidate(
    leaf: &ClusterLeaf,
    filters: &[FilterConstraint],
    leaf_idx: usize,
) -> bool {
    let ClusterLeaf::Triple { pat, .. } = leaf else {
        return false;
    };
    let crate::ast::TermPat::Var(ov) = &pat.o else {
        return false;
    };
    matches!(pat.p, crate::ast::PredicatePat::Iri(_))
        && filters.iter().any(|f| {
            f.cover_mask_hint == [leaf_idx]
                && !crate::exec::range_pushdown::extract_conjunctive_constraints(&f.expr, ov)
                    .0
                    .is_empty()
        })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_covering_filters(
    mask_covers: &[usize],
    shape: TreeShape,
    mut est: CboEstimate,
    mut cost: NodeCost,
    vars: &HashSet<String>,
    already_applied: u64,
    filters: &[FilterConstraint],
    _is_root: bool,
    ctx: &CboContext<'_>,
) -> (TreeShape, CboEstimate, NodeCost, u64, bool) {
    let mut new_applied = already_applied;
    let mut cur_shape = shape;
    let mut pushed_any = false;

    for (f_idx, f) in filters.iter().enumerate() {
        if f_idx >= 64 || (new_applied & (1u64 << f_idx)) != 0 {
            continue;
        }
        let covers_all = !f.cover_mask_hint.is_empty()
            && f.cover_mask_hint.iter().all(|li| mask_covers.contains(li));
        if !covers_all || !f.free_vars.is_subset(vars) {
            continue;
        }
        let (sel, used_var) = estimate_filter_selectivity(&f.expr, &est, ctx);
        est.cardinality = (est.cardinality * sel).max(0.5);
        if let Some(uv) = used_var {
            est.range_vars_used.insert(uv);
        }
        cost = NodeCost::new(
            est.cardinality,
            cost.startup_cost,
            cost.io_cost,
            cost.cpu_cost + cost.est_rows * ctx.weights.cpu_tuple * 0.25,
            cost.mem_cost,
        );
        new_applied |= 1u64 << f_idx;
        if !f.from_outer_wrapper {
            cur_shape = TreeShape::Filter {
                expr: f.expr.clone(),
                child: Box::new(cur_shape),
            };
            pushed_any = true;
        }
    }
    (cur_shape, est, cost, new_applied, pushed_any)
}

fn compute_prereq_masks(n: usize, edges: &[(usize, usize)]) -> Vec<u16> {
    let mut pre = vec![0u16; n];
    for &(before, after) in edges {
        if before < n && after < n && before != after {
            pre[after] |= 1u16 << before;
        }
    }
    pre
}

pub(super) fn eval_single_leaf(
    leaf: &ClusterLeaf,
    bound: &BindingContext,
    is_range: bool,
    ctx: &CboContext<'_>,
) -> (CboEstimate, NodeCost) {
    match leaf {
        ClusterLeaf::Triple { pat, .. } => {
            let est = estimate_triple_pattern(pat, bound, ctx);
            let cost = cost_index_scan(est.cardinality, is_range, None, &ctx.weights);
            (est, cost)
        }
        ClusterLeaf::Opaque(gp) => {
            let est = estimate_opaque_pattern(gp, ctx);
            let cost = cost_index_scan(est.cardinality, false, None, &ctx.weights);
            (est, cost)
        }
    }
}

/// CBO 聚类优化主函数：`n <= 12` 跑 DPccp，`<= 512` 跑左深贪心，`> 512` 保序短路。
pub fn optimize_cluster(cluster: JoinCluster, ctx: &CboContext<'_>) -> GraphPattern {
    let n = cluster.leaves.len();
    if n == 0 {
        return wrap_outer_filters(GraphPattern::Empty, &cluster.outer_filters);
    }

    let triple_only = cluster
        .leaves
        .iter()
        .all(|l| matches!(l, ClusterLeaf::Triple { .. }));
    let triples: Vec<crate::algebra::TriplePattern> = cluster
        .leaves
        .iter()
        .filter_map(|l| match l {
            ClusterLeaf::Triple { pat, .. } => Some(pat.clone()),
            _ => None,
        })
        .collect();

    // 环形 WCOJ 单源裁决（当全部为 Triple 且无跨作用域 bnode 冲突时触发）
    let mut ring_decision: Option<ring::Ring> = None;
    let mut wcoj_explicitly_rejected = false;
    if triple_only && !cluster.has_bnode_scope_conflict && triples.len() >= 3 {
        if let Some(detected) = ring::detect_ring(&triples) {
            if let Some(est) = ctx.est {
                if should_route_wcoj_ring(
                    &detected,
                    est,
                    ctx.stats,
                    ctx.graph,
                    ctx.allow_wcoj,
                    &ctx.weights,
                ) {
                    ring_decision = Some(detected);
                } else {
                    wcoj_explicitly_rejected = true;
                }
            }
        }
    }

    if let Some(_ring) = ring_decision {
        // WCOJ 胜出：保持 Bgp 交由 plan_bgp 转换为 Leapfrog + 其余连接
        let mut out = GraphPattern::Bgp(triples);
        let top_fs: Vec<Expr> = cluster.filters.iter().map(|f| f.expr.clone()).collect();
        out = wrap_outer_filters(out, &top_fs);
        return wrap_outer_filters(out, &cluster.outer_filters);
    }

    // 超阈值短路保护
    if n > CBO_GREEDY_SHORT_CIRCUIT {
        let mut out = emit_short_circuit(&cluster);
        let top_fs: Vec<Expr> = cluster.filters.iter().map(|f| f.expr.clone()).collect();
        out = wrap_outer_filters(out, &top_fs);
        return wrap_outer_filters(out, &cluster.outer_filters);
    }

    let (shape, outer_unpushed) = if n <= CBO_DP_MAX_LEAVES {
        run_subset_dp(&cluster, ctx)
    } else {
        run_greedy_left_deep(&cluster, ctx)
    };

    let mut gp = materialize_tree(&shape, &cluster, wcoj_explicitly_rejected);
    gp = wrap_outer_filters(gp, &outer_unpushed);
    wrap_outer_filters(gp, &cluster.outer_filters)
}

#[inline]
fn split_order_ok(n: usize, pre: &[u16], s: u16, sub: u16, right: u16) -> bool {
    (0..n).all(|i| {
        let bit = 1u16 << i;
        if (sub & bit) != 0 {
            (pre[i] & sub) == pre[i] && (pre[i] & right) == 0
        } else if (right & bit) != 0 {
            let need = pre[i];
            (need & s) == need && (right.count_ones() == 1 || (need & right) == need)
        } else {
            true
        }
    })
}

fn subset_has_connected_split_compact(arena: &DpArena, n: usize, pre: &[u16], s: u16) -> bool {
    let mut sub = (s - 1) & s;
    while sub > 0 {
        let right = s ^ sub;
        if let (Some(le), Some(re)) = (arena.entries[sub as usize], arena.entries[right as usize]) {
            if split_order_ok(n, pre, s, sub, right) && (le.vars_mask & re.vars_mask) != 0 {
                return true;
            }
        }
        sub = (sub - 1) & s;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn solve_dp_subset_compact(
    cluster: &JoinCluster,
    schema: &DpSchema,
    arena: &DpArena,
    pre: &[u16],
    s: u16,
    is_root_sz: bool,
    pure_star: bool,
    ctx: &CboContext<'_>,
) -> (Option<CompactDpEntry>, DpBestMeta) {
    let n = cluster.leaves.len();
    let has_connected = subset_has_connected_split_compact(arena, n, pre, s);
    let mut best: Option<CompactDpEntry> = None;
    let mut best_meta = DpBestMeta::new();

    let mut sub = (s - 1) & s;
    while sub > 0 {
        let right = s ^ sub;
        let (Some(le), Some(re)) = (arena.entries[sub as usize], arena.entries[right as usize])
        else {
            sub = (sub - 1) & s;
            continue;
        };
        if !split_order_ok(n, pre, s, sub, right) {
            sub = (sub - 1) & s;
            continue;
        }
        if has_connected && (le.vars_mask & re.vars_mask) == 0 {
            sub = (sub - 1) & s;
            continue;
        }
        let r_single = right.count_ones() == 1;
        let allow_bushy = if pure_star {
            r_single || re.has_filter_pushed
        } else {
            r_single || re.has_filter_pushed || (le.has_real_stats && re.has_real_stats)
        };
        if !allow_bushy {
            sub = (sub - 1) & s;
            continue;
        }
        eval_and_update_split(
            s,
            sub,
            right,
            is_root_sz,
            &mut best,
            &mut best_meta,
            cluster,
            schema,
            arena,
            ctx,
        );
        sub = (sub - 1) & s;
    }
    (best, best_meta)
}

fn collect_unpushed_filters(filters: &[FilterConstraint], applied: u64) -> Vec<Expr> {
    filters
        .iter()
        .enumerate()
        .filter(|(i, f)| *i >= 64 || (applied & (1u64 << *i)) == 0 || f.from_outer_wrapper)
        .map(|(_, f)| f.expr.clone())
        .collect()
}

#[inline]
fn filter_selectivity(
    fp: &FilterPlan,
    vp: &[u8],
    left_vars_mask: u128,
    right_only_mask: u128,
) -> f64 {
    if fp.sel_entries.is_empty() {
        return fp.fallback_sel;
    }
    if !fp.multi_var_candidates {
        for &(v, p, sel) in &fp.sel_entries {
            if vp[v as usize] == p {
                return sel;
            }
        }
        return fp.fallback_sel;
    }
    for &(v, p, sel) in &fp.sel_entries {
        if ((left_vars_mask >> v) & 1) != 0 && vp[v as usize] == p {
            return sel;
        }
    }
    for &(v, p, sel) in &fp.sel_entries {
        if ((right_only_mask >> v) & 1) != 0 && vp[v as usize] == p {
            return sel;
        }
    }
    fp.fallback_sel
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_filters_compact(
    s: u16,
    union_vars: u128,
    left_vars: u128,
    right_only_vars: u128,
    vp: &[u8],
    mut card: f64,
    mut cost: NodeCost,
    already_applied: u64,
    schema: &DpSchema,
    ctx: &CboContext<'_>,
) -> (f64, NodeCost, u64, bool) {
    let mut new_applied = already_applied;
    let mut pushed_any = false;
    for fp in &schema.filters {
        let bit = 1u64 << fp.f_idx;
        if fp.always_uncovered || fp.cover_mask == 0 || (new_applied & bit) != 0 {
            continue;
        }
        if (s & fp.cover_mask) != fp.cover_mask
            || (union_vars & fp.req_vars_mask) != fp.req_vars_mask
        {
            continue;
        }
        let sel = filter_selectivity(fp, vp, left_vars, right_only_vars);
        card = (card * sel).max(0.5);
        cost = NodeCost::new(
            card,
            cost.startup_cost,
            cost.io_cost,
            cost.cpu_cost + cost.est_rows * ctx.weights.cpu_tuple * 0.25,
            cost.mem_cost,
        );
        new_applied |= bit;
        if !fp.from_outer_wrapper {
            pushed_any = true;
        }
    }
    (card, cost, new_applied, pushed_any)
}

fn reconstruct_tree_shape(arena: &DpArena, cluster: &JoinCluster, s: u16) -> (TreeShape, u64) {
    let entry = arena.entries[s as usize].expect("DP entry present");
    let (mut shape, prev_applied) = match entry.choice {
        DpChoice::Leaf(i) => (TreeShape::Leaf(i as usize), 0u64),
        DpChoice::Join { left, right } => {
            let (ls, _) = reconstruct_tree_shape(arena, cluster, left);
            let (rs, _) = reconstruct_tree_shape(arena, cluster, right);
            let la = arena.entries[left as usize].unwrap().applied_filters;
            let ra = arena.entries[right as usize].unwrap().applied_filters;
            (
                TreeShape::Join {
                    left: Box::new(ls),
                    right: Box::new(rs),
                },
                la | ra,
            )
        }
    };
    let newly_applied = entry.applied_filters & !prev_applied;
    for (f_idx, f) in cluster.filters.iter().enumerate() {
        if f_idx >= 64 {
            break;
        }
        if (newly_applied & (1u64 << f_idx)) != 0 && !f.from_outer_wrapper {
            shape = TreeShape::Filter {
                expr: f.expr.clone(),
                child: Box::new(shape),
            };
        }
    }
    (shape, entry.applied_filters)
}

fn run_subset_dp(cluster: &JoinCluster, ctx: &CboContext<'_>) -> (TreeShape, Vec<Expr>) {
    let n = cluster.leaves.len();
    let full: u16 = (1u16 << n) - 1;
    let pre = compute_prereq_masks(n, &cluster.prereq_edges);
    let leaf_v: Vec<HashSet<String>> = cluster.leaves.iter().map(leaf_vars).collect();
    let empty_bound = BindingContext {
        bound_vars: cluster.initial_bound.clone(),
    };
    let Some((schema, mut arena)) = build_dp_schema_and_leaves(cluster, &leaf_v, &empty_bound, ctx)
    else {
        return run_greedy_left_deep(cluster, ctx);
    };
    let pure_star = is_pure_single_hub_star(n, cluster, &schema.leaf_vars_mask[..n]);

    let mut by_pop: Vec<Vec<u16>> = vec![Vec::new(); n + 1];
    for s in 1u16..=full {
        by_pop[s.count_ones() as usize].push(s);
    }

    for (sz, pop_group) in by_pop.iter().enumerate().skip(2) {
        let is_root_sz = sz == n;
        for &s in pop_group {
            if is_root_sz && !(0..n).all(|i| (s & (1u16 << i)) == 0 || (pre[i] & s) == pre[i]) {
                continue;
            }
            let (best, best_meta) = solve_dp_subset_compact(
                cluster, &schema, &arena, &pre, s, is_root_sz, pure_star, ctx,
            );
            commit_best_subset(&mut arena, s, best, &best_meta);
        }
    }

    if arena.entries[full as usize].is_some() {
        let (shape, applied) = reconstruct_tree_shape(&arena, cluster, full);
        let unpushed = collect_unpushed_filters(&cluster.filters, applied);
        (shape, unpushed)
    } else {
        run_greedy_left_deep(cluster, ctx)
    }
}
