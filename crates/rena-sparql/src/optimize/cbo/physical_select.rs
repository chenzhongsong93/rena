//! Issue `#146`：物理算子后序选择与代价标注（单遍全迭代 post-order + 前序 `PlanCostTable`）。

use crate::algebra::{GraphName, Variable};
use crate::exec::join::JoinAlgorithm;
use crate::exec::physical::{expr_may_raise_static_error, op_may_raise_query_error, PhysicalOp};
use crate::optimize::cbo::cardinality::{estimate_join_cbo, triple_key_vars};
use crate::optimize::cbo::cost::{cost_hash_join, cost_inl_join};
use crate::optimize::cbo::physical_cost::{
    empty_cbo_est, finish_leaf, finish_unary, unary_child_slot, BuildNode, CostEntry,
};
use crate::optimize::cbo::{CboContext, CostWeights, NodeCost, PlanCostTable};
use crate::optimize::estimate::CardinalityEstimator;
use std::collections::HashSet;

pub const MAX_SAFE_RIGHT_DEPTH: usize = 32;

fn is_probeable_right(op: &PhysicalOp, keys: &[Variable]) -> bool {
    if keys.is_empty() {
        return false;
    }
    let key_set: HashSet<&str> = keys.iter().map(|v| v.0.as_str()).collect();
    let mut stack = vec![op];
    let mut any_scan = false;
    while let Some(cur) = stack.pop() {
        match cur {
            PhysicalOp::IndexScan { pattern, .. } => {
                any_scan = true;
                if !triple_key_vars(pattern)
                    .iter()
                    .any(|v| key_set.contains(v.0.as_str()))
                {
                    return false;
                }
            }
            PhysicalOp::Union(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            _ => return false,
        }
    }
    any_scan
}

fn sorted_shared_keys(a: &HashSet<String>, b: &HashSet<String>) -> Vec<Variable> {
    let mut keys: Vec<String> = a.intersection(b).cloned().collect();
    keys.sort();
    keys.into_iter().map(Variable).collect()
}

fn binary_child_slots(op: &mut PhysicalOp) -> Option<(&mut Box<PhysicalOp>, &mut Box<PhysicalOp>)> {
    Some(match op {
        PhysicalOp::Join { left, right, .. }
        | PhysicalOp::LeftJoin { left, right, .. }
        | PhysicalOp::Union(left, right)
        | PhysicalOp::Minus { left, right, .. }
        | PhysicalOp::SemiJoin { left, right, .. }
        | PhysicalOp::AntiJoin { left, right, .. } => (left, right),
        _ => return None,
    })
}

fn finish_non_join_binary(
    mut shell: PhysicalOp,
    l: BuildNode,
    r: BuildNode,
    ctx: &CboContext<'_>,
    w: &CostWeights,
    arena: &mut Vec<CostEntry>,
) -> BuildNode {
    let (est, cost, vars, extra_err) = match &shell {
        PhysicalOp::LeftJoin { expr, .. } => {
            let mut vars = l.vars.clone();
            vars.extend(r.vars.iter().cloned());
            let keys = sorted_shared_keys(&l.vars, &r.vars);
            let mut je = estimate_join_cbo(&l.est, &r.est, &keys, ctx);
            je.cardinality = je.cardinality.max(l.est.cardinality);
            let cost = cost_hash_join(
                l.cost,
                r.cost,
                je.cardinality,
                keys.is_empty(),
                true,
                None,
                w,
            );
            (
                je,
                cost,
                vars,
                expr.as_ref().is_some_and(expr_may_raise_static_error),
            )
        }
        PhysicalOp::Union(..) => {
            let mut vars = l.vars.clone();
            vars.extend(r.vars.iter().cloned());
            let mut est = empty_cbo_est(l.est.cardinality + r.est.cardinality);
            est.has_real_stats = l.est.has_real_stats && r.est.has_real_stats;
            let cost = NodeCost::new(
                est.cardinality,
                l.cost.startup_cost,
                l.cost.io_cost + r.cost.io_cost,
                l.cost.cpu_cost + r.cost.cpu_cost,
                l.cost.mem_cost.max(r.cost.mem_cost),
            );
            (est, cost, vars, false)
        }
        PhysicalOp::Minus { .. } => {
            let est = l.est.clone();
            let cost = cost_hash_join(l.cost, r.cost, est.cardinality, false, true, None, w);
            (est, cost, l.vars.clone(), false)
        }
        PhysicalOp::SemiJoin { keys, .. } | PhysicalOp::AntiJoin { keys, .. } => {
            let mut est = l.est.clone();
            est.cardinality = if est.cardinality == 0.0 {
                0.0
            } else {
                (est.cardinality * 0.5).max(0.5)
            };
            let cost = cost_inl_join(
                l.cost,
                r.cost,
                est.cardinality,
                is_probeable_right(&r.op, keys),
                keys.is_empty(),
                None,
                w,
            );
            (est, cost, l.vars.clone(), false)
        }
        _ => unreachable!("non-binary in finish_non_join_binary"),
    };

    let cost_idx = arena.len();
    arena.push(CostEntry {
        cost,
        left: l.cost_idx,
        right: r.cost_idx,
        arity: 2,
    });
    let (ls, rs) = binary_child_slots(&mut shell).expect("binary slots");
    *ls.as_mut() = l.op;
    *rs.as_mut() = r.op;
    BuildNode {
        op: shell,
        est,
        cost,
        cost_idx,
        vars,
        height: l.height.max(r.height).saturating_add(1),
        unsafe_side: l.unsafe_side || r.unsafe_side,
        may_error: l.may_error || r.may_error || extra_err,
    }
}

fn unary_child_limit(op: &PhysicalOp, cur_lim: Option<usize>) -> Option<usize> {
    match op {
        PhysicalOp::Slice {
            start,
            length: Some(len),
            ..
        } => {
            let b = start.saturating_add(*len);
            Some(cur_lim.map_or(b, |c| c.min(b)))
        }
        PhysicalOp::Slice {
            start,
            length: None,
            ..
        } => cur_lim.map(|c| c.saturating_add(*start)),
        PhysicalOp::Project { .. }
        | PhysicalOp::Reduced(_)
        | PhysicalOp::Extend { .. }
        | PhysicalOp::BackfillGraphVar { .. }
        | PhysicalOp::ForEachGraph { .. } => cur_lim,
        _ => None,
    }
}

fn binary_child_limits(
    op: &PhysicalOp,
    cur_lim: Option<usize>,
) -> ((Option<usize>, bool), (Option<usize>, bool)) {
    match op {
        PhysicalOp::Union(..) => ((cur_lim, true), (cur_lim, true)),
        PhysicalOp::Join { .. } => ((cur_lim, false), (None, false)),
        PhysicalOp::LeftJoin { .. }
        | PhysicalOp::SemiJoin { .. }
        | PhysicalOp::AntiJoin { .. }
        | PhysicalOp::Minus { .. } => ((cur_lim, true), (None, false)),
        _ => ((None, false), (None, false)),
    }
}

#[allow(clippy::large_enum_variant)]
enum PostFrame {
    Down {
        op: PhysicalOp,
        limit_hint: Option<usize>,
        is_last_hash_stage: bool,
    },
    FinishUnary(PhysicalOp),
    FinishBinary {
        shell: PhysicalOp,
        is_last_hash_stage: bool,
        limit_hint: Option<usize>,
    },
}

#[allow(clippy::too_many_arguments)]
fn pick_join_strategy_and_side(
    l: BuildNode,
    r: BuildNode,
    keys: Vec<Variable>,
    out_rows: f64,
    is_outermost_join: bool,
    eff_limit: Option<usize>,
    w: &CostWeights,
) -> (JoinAlgorithm, BuildNode, BuildNode, NodeCost) {
    let r_probe = is_probeable_right(&r.op, &keys);
    let inl_u = cost_inl_join(
        l.cost,
        r.cost,
        out_rows,
        r_probe,
        keys.is_empty(),
        eff_limit,
        w,
    );
    let hash_u = cost_hash_join(
        l.cost,
        r.cost,
        out_rows,
        keys.is_empty(),
        is_outermost_join,
        eff_limit,
        w,
    );
    let (best_alg, best_cost) = if hash_u.total_cost + 1e-6 < inl_u.total_cost {
        (
            JoinAlgorithm::HashBuildLeftProbeRight { keys: keys.clone() },
            hash_u,
        )
    } else {
        (JoinAlgorithm::IndexNestedLoop { keys: keys.clone() }, inl_u)
    };

    let can_flip = !l.may_error
        && !r.may_error
        && l.height < MAX_SAFE_RIGHT_DEPTH
        && r.height < MAX_SAFE_RIGHT_DEPTH
        && l.est.has_real_stats
        && r.est.has_real_stats
        && !op_may_raise_query_error(&l.op)
        && !op_may_raise_query_error(&r.op)
        && l.cost.est_rows > r.cost.est_rows * 2.0;

    if can_flip {
        let l_probe = is_probeable_right(&l.op, &keys);
        let inl_f = cost_inl_join(
            r.cost,
            l.cost,
            out_rows,
            l_probe,
            keys.is_empty(),
            eff_limit,
            w,
        );
        let hash_f = cost_hash_join(
            r.cost,
            l.cost,
            out_rows,
            keys.is_empty(),
            is_outermost_join,
            eff_limit,
            w,
        );
        let (flip_alg, flip_cost) = if hash_f.total_cost + 1e-6 < inl_f.total_cost {
            (JoinAlgorithm::HashBuildLeftProbeRight { keys }, hash_f)
        } else {
            (JoinAlgorithm::IndexNestedLoop { keys }, inl_f)
        };
        if flip_cost.total_cost < best_cost.total_cost * 0.85 {
            return (flip_alg, r, l, flip_cost);
        }
    }
    (best_alg, l, r, best_cost)
}

#[allow(clippy::too_many_arguments)]
fn finish_binary(
    mut shell: PhysicalOp,
    is_last_hash_stage: bool,
    limit_hint: Option<usize>,
    l: BuildNode,
    r: BuildNode,
    est_ref: Option<&dyn CardinalityEstimator>,
    default_opt_graph: &GraphName,
    w: &CostWeights,
    arena: &mut Vec<CostEntry>,
) -> BuildNode {
    let ctx = CboContext {
        stats: est_ref.and_then(|e| e.stats_provider()),
        est: est_ref,
        graph: default_opt_graph,
        weights: *w,
        allow_wcoj: true,
        limit_hint,
    };

    let PhysicalOp::Join { algorithm, .. } = &mut shell else {
        return finish_non_join_binary(shell, l, r, &ctx, w, arena);
    };

    let mut vars = l.vars.clone();
    vars.extend(r.vars.iter().cloned());
    let keys = sorted_shared_keys(&l.vars, &r.vars);
    let joined_est = estimate_join_cbo(&l.est, &r.est, &keys, &ctx);
    let out_rows = joined_est.cardinality;
    let eff_limit = limit_hint;

    let (final_l, final_r, final_cost) =
        if matches!(algorithm, JoinAlgorithm::LeapfrogTriejoin { .. }) {
            let c = cost_inl_join(
                l.cost,
                r.cost,
                out_rows,
                false,
                keys.is_empty(),
                eff_limit,
                w,
            );
            (l, r, c)
        } else if l.unsafe_side || r.unsafe_side {
            let r_probe = is_probeable_right(&r.op, &keys);
            *algorithm = JoinAlgorithm::IndexNestedLoop { keys: keys.clone() };
            let c = cost_inl_join(
                l.cost,
                r.cost,
                out_rows,
                r_probe,
                keys.is_empty(),
                eff_limit,
                w,
            );
            (l, r, c)
        } else {
            let (best_alg, fl, fr, fc) =
                pick_join_strategy_and_side(l, r, keys, out_rows, is_last_hash_stage, eff_limit, w);
            *algorithm = best_alg;
            (fl, fr, fc)
        };

    let height = final_l.height.max(final_r.height).saturating_add(1);
    let unsafe_side = final_l.unsafe_side || final_r.unsafe_side;
    let may_error = final_l.may_error || final_r.may_error;
    let cost_idx = arena.len();
    arena.push(CostEntry {
        cost: final_cost,
        left: final_l.cost_idx,
        right: final_r.cost_idx,
        arity: 2,
    });
    let (ls, rs) = binary_child_slots(&mut shell).expect("join slots");
    *ls.as_mut() = final_l.op;
    *rs.as_mut() = final_r.op;
    BuildNode {
        op: shell,
        est: joined_est,
        cost: final_cost,
        cost_idx,
        vars,
        height,
        unsafe_side,
        may_error,
    }
}

pub fn finalize_physical_plan(
    op: PhysicalOp,
    est_ref: Option<&dyn CardinalityEstimator>,
    default_opt_graph: &GraphName,
    _allow_wcoj: bool,
) -> (PhysicalOp, PlanCostTable) {
    let weights = CostWeights::default();
    let mut work = vec![PostFrame::Down {
        op,
        limit_hint: None,
        is_last_hash_stage: true,
    }];
    let mut results: Vec<BuildNode> = Vec::new();
    let mut arena: Vec<CostEntry> = Vec::new();

    while let Some(frame) = work.pop() {
        match frame {
            PostFrame::Down {
                mut op,
                limit_hint,
                is_last_hash_stage,
            } => {
                let ((l_lim, l_last), (r_lim, r_last)) = binary_child_limits(&op, limit_hint);
                if let Some((ls, rs)) = binary_child_slots(&mut op) {
                    let left = std::mem::replace(ls.as_mut(), PhysicalOp::Empty);
                    let right = std::mem::replace(rs.as_mut(), PhysicalOp::Empty);
                    work.push(PostFrame::FinishBinary {
                        shell: op,
                        is_last_hash_stage,
                        limit_hint,
                    });
                    work.push(PostFrame::Down {
                        op: right,
                        limit_hint: r_lim,
                        is_last_hash_stage: r_last,
                    });
                    work.push(PostFrame::Down {
                        op: left,
                        limit_hint: l_lim,
                        is_last_hash_stage: l_last,
                    });
                } else {
                    let c_lim = unary_child_limit(&op, limit_hint);
                    if let Some(cs) = unary_child_slot(&mut op) {
                        let child = std::mem::replace(cs.as_mut(), PhysicalOp::Empty);
                        work.push(PostFrame::FinishUnary(op));
                        work.push(PostFrame::Down {
                            op: child,
                            limit_hint: c_lim,
                            is_last_hash_stage: true,
                        });
                    } else {
                        results.push(finish_leaf(
                            op,
                            est_ref,
                            default_opt_graph,
                            &weights,
                            &mut arena,
                        ));
                    }
                }
            }
            PostFrame::FinishUnary(shell) => {
                let child = results.pop().expect("unary child");
                results.push(finish_unary(
                    shell,
                    child,
                    est_ref,
                    default_opt_graph,
                    &weights,
                    &mut arena,
                ));
            }
            PostFrame::FinishBinary {
                shell,
                is_last_hash_stage,
                limit_hint,
            } => {
                let right = results.pop().expect("binary right");
                let left = results.pop().expect("binary left");
                results.push(finish_binary(
                    shell,
                    is_last_hash_stage,
                    limit_hint,
                    left,
                    right,
                    est_ref,
                    default_opt_graph,
                    &weights,
                    &mut arena,
                ));
            }
        }
    }

    let root = results.pop().expect("root build node");
    let mut costs = Vec::with_capacity(arena.len());
    let mut cstack = vec![root.cost_idx];
    while let Some(idx) = cstack.pop() {
        let e = arena[idx];
        costs.push(e.cost);
        match e.arity {
            1 => cstack.push(e.left),
            2 => {
                cstack.push(e.right);
                cstack.push(e.left);
            }
            _ => {}
        }
    }
    (root.op, PlanCostTable { costs })
}
