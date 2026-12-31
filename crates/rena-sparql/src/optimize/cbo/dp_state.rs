//! Issue `#200`：CBO 零分配位图 DP 状态、预计算表与纯单中心星型剪枝。
//!
//! - `vars_mask: u128`（`vars > 128` 回退 `run_greedy_left_deep`）；
//! - `consumed_pairs: [u64; 3]`（192-bit `Copy`，完整覆盖 `12 * 12 = 144` 有序共现谓词对）；
//! - 单次预分配 `var_pred_pool`（左优先单值）与 `mult_pool`（自环保持首见 `dv_s`）；
//! - 按 `pred_id` 预计算的 `FilterPlan` 与 `DpChoice` 最优路径惰性 `TreeShape` 重建。

use crate::algebra::{GraphName, Variable};
use crate::optimize::cbo::cardinality::{
    estimate_filter_selectivity_fallback, match_filter_selectivity_for_pred, CboEstimate,
};
use crate::optimize::cbo::cost::{cost_hash_join, cost_inl_join};
use crate::optimize::cbo::dp::{apply_filters_compact, eval_single_leaf, leaf_is_range_candidate};
use crate::optimize::cbo::join_card::{
    combine_selectivities, key_selectivity, merge_domain, refine_with_pair_count, ROLE_UNKNOWN,
};
use crate::optimize::cbo::join_graph::{ClusterLeaf, JoinCluster};
use crate::optimize::cbo::{CboContext, NodeCost};
use crate::optimize::estimate::BindingContext;
use rena_rdf::term::NamedNode;
use std::collections::HashSet;

pub(super) const MAX_DP_VARS: usize = 128;
const MAX_PAIR_WORDS: usize = 3; // 192 bits >= 12 * 12 = 144 ordered predicate pairs
const MAX_PAIRS_BITS: usize = MAX_PAIR_WORDS * 64;

#[derive(Clone, Copy)]
pub(super) enum DpChoice {
    Leaf(u8),
    Join { left: u16, right: u16 },
}

#[derive(Clone, Copy)]
pub(super) struct CompactDpEntry {
    pub(super) cost: NodeCost,
    pub(super) cardinality: f64,
    pub(super) has_real_stats: bool,
    pub(super) vars_mask: u128,
    pub(super) consumed_pairs: [u64; MAX_PAIR_WORDS],
    pub(super) applied_filters: u64,
    pub(super) first_idx: usize,
    pub(super) has_filter_pushed: bool,
    pub(super) is_left_deep_pure: bool,
    pub(super) choice: DpChoice,
}

pub(super) struct FilterPlan {
    pub(super) f_idx: usize,
    pub(super) cover_mask: u16,
    pub(super) req_vars_mask: u128,
    pub(super) always_uncovered: bool,
    pub(super) from_outer_wrapper: bool,
    pub(super) fallback_sel: f64,
    pub(super) multi_var_candidates: bool,
    pub(super) sel_entries: Vec<(u8, u8, f64)>,
}

pub(super) struct DpSchema {
    pub(super) n: usize,
    pub(super) num_preds: usize,
    pub(super) leaf_vars_mask: [u128; 12],
    pub(super) pair_caps: [Option<f64>; MAX_PAIRS_BITS],
    pub(super) filters: Vec<FilterPlan>,
}

pub(super) struct DpBestMeta {
    vp: [u8; MAX_DP_VARS],
    roles: [u8; MAX_DP_VARS],
    mult: [f64; MAX_DP_VARS],
    dom: [f64; MAX_DP_VARS],
}

impl DpBestMeta {
    pub(super) fn new() -> Self {
        Self {
            vp: [u8::MAX; MAX_DP_VARS],
            roles: [ROLE_UNKNOWN; MAX_DP_VARS],
            mult: [-1.0f64; MAX_DP_VARS],
            dom: [-1.0f64; MAX_DP_VARS],
        }
    }
}

pub(super) struct DpArena {
    pub(super) entries: Vec<Option<CompactDpEntry>>,
    var_pred_pool: Vec<u8>,
    var_role_pool: Vec<u8>,
    mult_pool: Vec<f64>,
    dom_pool: Vec<f64>,
    stride: usize,
}

impl DpArena {
    fn new(n: usize, num_vars: usize) -> Self {
        let num_subsets = 1usize << n;
        let stride = num_vars.max(1);
        Self {
            entries: vec![None; num_subsets],
            var_pred_pool: vec![u8::MAX; num_subsets * stride],
            var_role_pool: vec![ROLE_UNKNOWN; num_subsets * stride],
            mult_pool: vec![-1.0f64; num_subsets * stride],
            dom_pool: vec![-1.0f64; num_subsets * stride],
            stride,
        }
    }

    #[inline]
    fn slices(&self, s: u16) -> (&[u8], &[u8], &[f64], &[f64]) {
        let off = (s as usize) * self.stride;
        let end = off + self.stride;
        (
            &self.var_pred_pool[off..end],
            &self.var_role_pool[off..end],
            &self.mult_pool[off..end],
            &self.dom_pool[off..end],
        )
    }

    #[inline]
    fn write_best(&mut self, s: u16, entry: CompactDpEntry, meta: &DpBestMeta) {
        let off = (s as usize) * self.stride;
        let len = self.stride;
        self.entries[s as usize] = Some(entry);
        self.var_pred_pool[off..off + len].copy_from_slice(&meta.vp[..len]);
        self.var_role_pool[off..off + len].copy_from_slice(&meta.roles[..len]);
        self.mult_pool[off..off + len].copy_from_slice(&meta.mult[..len]);
        self.dom_pool[off..off + len].copy_from_slice(&meta.dom[..len]);
    }
}

/// 纯单中心星型 4 重严格守卫：`9 <= n <= 12`、全 `Triple`、无强先序、且全体叶对 `(i, j)`
/// 共享变量交集恒等于唯一单比特 `hub_bit`（排除孤立笛卡尔叶、雪花、双中心与环）。
#[inline]
pub(super) fn is_pure_single_hub_star(
    n: usize,
    cluster: &JoinCluster,
    leaf_vars_mask: &[u128],
) -> bool {
    if !(9..=12).contains(&n) || !cluster.prereq_edges.is_empty() {
        return false;
    }
    if !cluster
        .leaves
        .iter()
        .all(|l| matches!(l, ClusterLeaf::Triple { .. }))
    {
        return false;
    }
    let hub_bit = leaf_vars_mask[0] & leaf_vars_mask[1];
    if hub_bit.count_ones() != 1 {
        return false;
    }
    for i in 0..n {
        for j in (i + 1)..n {
            if (leaf_vars_mask[i] & leaf_vars_mask[j]) != hub_bit {
                return false;
            }
        }
    }
    true
}

#[inline]
fn pair_consumed(words: &[u64; MAX_PAIR_WORDS], idx: usize) -> bool {
    (words[idx >> 6] & (1u64 << (idx & 63))) != 0
}

#[inline]
fn set_pair_consumed(words: &mut [u64; MAX_PAIR_WORDS], idx: usize) {
    words[idx >> 6] |= 1u64 << (idx & 63);
}

fn intern_var(vars: &mut Vec<String>, name: &str) -> Option<u8> {
    if let Some(pos) = vars.iter().position(|v| v == name) {
        return Some(pos as u8);
    }
    if vars.len() >= MAX_DP_VARS {
        return None;
    }
    let idx = vars.len() as u8;
    vars.push(name.to_string());
    Some(idx)
}

fn intern_pred(preds: &mut Vec<NamedNode>, pred: &NamedNode) -> Option<u8> {
    if let Some(pos) = preds.iter().position(|p| p == pred) {
        return Some(pos as u8);
    }
    if (preds.len() + 1) * (preds.len() + 1) > MAX_PAIRS_BITS || preds.len() >= (u8::MAX as usize) {
        return None;
    }
    let idx = preds.len() as u8;
    preds.push(pred.clone());
    Some(idx)
}

pub(super) fn build_dp_schema_and_leaves(
    cluster: &JoinCluster,
    leaf_v: &[HashSet<String>],
    empty_bound: &BindingContext,
    ctx: &CboContext<'_>,
) -> Option<(DpSchema, DpArena)> {
    let n = cluster.leaves.len();
    let mut vars: Vec<String> = Vec::new();
    let mut preds: Vec<NamedNode> = Vec::new();
    let mut leaf_vars_mask = [0u128; 12];
    let mut leaf_ests: Vec<(CboEstimate, NodeCost)> = Vec::with_capacity(n);

    for (i, (leaf, lv)) in cluster.leaves.iter().zip(leaf_v.iter()).enumerate() {
        let mut mask = 0u128;
        for name in lv {
            let vi = intern_var(&mut vars, name)?;
            mask |= 1u128 << vi;
        }
        leaf_vars_mask[i] = mask;
        let is_range = leaf_is_range_candidate(leaf, &cluster.filters, i);
        let (est, cost) = eval_single_leaf(leaf, empty_bound, is_range, ctx);
        for (v, _) in &est.multiplicities {
            intern_var(&mut vars, &v.0)?;
        }
        for (v, _) in &est.var_domains {
            intern_var(&mut vars, &v.0)?;
        }
        for (v, p) in &est.var_predicates {
            intern_var(&mut vars, &v.0)?;
            intern_pred(&mut preds, p)?;
        }
        leaf_ests.push((est, cost));
    }

    let num_vars = vars.len();
    let num_preds = preds.len();
    let mut pair_caps = [None; MAX_PAIRS_BITS];
    if let Some(stats) = ctx.stats {
        for (pi, pl) in preds.iter().enumerate() {
            for (pj, pr) in preds.iter().enumerate() {
                let pc = match ctx.graph {
                    GraphName::Named(g) | GraphName::DefaultSource(g) => stats
                        .predicate_pair_in(pl, pr, g)
                        .or_else(|| stats.pair_count(pl, pr)),
                    _ => stats.pair_count(pl, pr),
                };
                if let Some(v) = pc {
                    pair_caps[pi * num_preds + pj] = Some((v as f64).max(0.5));
                }
            }
        }
    }

    // 收集全集群出现过的 (var_idx, pred_id) 候选对用于预计算 FilterPlan
    let mut vp_candidates: Vec<(u8, u8)> = Vec::new();
    for (est, _) in &leaf_ests {
        for (v, p) in &est.var_predicates {
            let vi = vars.iter().position(|x| x == &v.0).unwrap() as u8;
            let pi = preds.iter().position(|x| x == p).unwrap() as u8;
            if !vp_candidates.contains(&(vi, pi)) {
                vp_candidates.push((vi, pi));
            }
        }
    }

    let mut filter_plans = Vec::with_capacity(cluster.filters.len().min(64));
    for (f_idx, f) in cluster.filters.iter().enumerate() {
        if f_idx >= 64 {
            break;
        }
        let mut cover_mask = 0u16;
        let mut valid_cover = !f.cover_mask_hint.is_empty();
        for &li in &f.cover_mask_hint {
            if li >= n {
                valid_cover = false;
                break;
            }
            cover_mask |= 1u16 << li;
        }
        if !valid_cover {
            cover_mask = 0;
        }
        let mut req_vars_mask = 0u128;
        let mut always_uncovered = false;
        for fv in &f.free_vars {
            if let Some(vi) = vars.iter().position(|x| x == fv) {
                req_vars_mask |= 1u128 << vi;
            } else {
                always_uncovered = true;
                break;
            }
        }
        let fallback_sel = estimate_filter_selectivity_fallback(&f.expr);
        let mut sel_entries = Vec::new();
        let mut matched_var_mask = 0u128;
        if cover_mask != 0 && !always_uncovered {
            for &(vi, pi) in &vp_candidates {
                let var = Variable(vars[vi as usize].clone());
                if let Some((sel, _)) =
                    match_filter_selectivity_for_pred(&f.expr, &var, &preds[pi as usize], ctx)
                {
                    matched_var_mask |= 1u128 << vi;
                    sel_entries.push((vi, pi, sel));
                }
            }
        }
        filter_plans.push(FilterPlan {
            f_idx,
            cover_mask,
            req_vars_mask,
            always_uncovered,
            from_outer_wrapper: f.from_outer_wrapper,
            fallback_sel,
            multi_var_candidates: matched_var_mask.count_ones() > 1,
            sel_entries,
        });
    }

    let schema = DpSchema {
        n,
        num_preds,
        leaf_vars_mask,
        pair_caps,
        filters: filter_plans,
    };
    let mut arena = DpArena::new(n, num_vars);
    let mut meta = DpBestMeta::new();

    for (i, (est, cost)) in leaf_ests.into_iter().enumerate() {
        let len = arena.stride;
        meta.vp[..len].fill(u8::MAX);
        meta.roles[..len].fill(ROLE_UNKNOWN);
        meta.mult[..len].fill(-1.0f64);
        meta.dom[..len].fill(-1.0f64);
        for (v, d) in &est.multiplicities {
            let vi = vars.iter().position(|x| x == &v.0).unwrap();
            if meta.mult[vi] < 0.0 {
                meta.mult[vi] = *d;
            }
        }
        for (v, d) in &est.var_domains {
            let vi = vars.iter().position(|x| x == &v.0).unwrap();
            meta.dom[vi] = merge_domain(meta.dom[vi], *d);
        }
        for (idx, (v, p)) in est.var_predicates.iter().enumerate() {
            let vi = vars.iter().position(|x| x == &v.0).unwrap();
            let pi = preds.iter().position(|x| x == p).unwrap() as u8;
            let role = est.var_pred_roles.get(idx).copied().unwrap_or(ROLE_UNKNOWN);
            if meta.vp[vi] == u8::MAX {
                meta.vp[vi] = pi;
                meta.roles[vi] = role;
            } else if meta.vp[vi] == pi {
                meta.roles[vi] |= role;
            }
        }
        let s = 1u16 << i;
        let vmask = schema.leaf_vars_mask[i];
        let (card, fin_cost, applied, pushed) = apply_filters_compact(
            s,
            vmask,
            vmask,
            0,
            &meta.vp,
            est.cardinality,
            cost,
            0,
            &schema,
            ctx,
        );
        arena.write_best(
            s,
            CompactDpEntry {
                cost: fin_cost,
                cardinality: card,
                has_real_stats: est.has_real_stats,
                vars_mask: vmask,
                consumed_pairs: [0u64; MAX_PAIR_WORDS],
                applied_filters: applied,
                first_idx: i,
                has_filter_pushed: pushed,
                is_left_deep_pure: true,
                choice: DpChoice::Leaf(i as u8),
            },
            &meta,
        );
    }
    Some((schema, arena))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_and_update_split(
    s: u16,
    sub: u16,
    right: u16,
    is_root_sz: bool,
    best: &mut Option<CompactDpEntry>,
    best_meta: &mut DpBestMeta,
    cluster: &JoinCluster,
    schema: &DpSchema,
    arena: &DpArena,
    ctx: &CboContext<'_>,
) {
    let le = arena.entries[sub as usize].unwrap();
    let re = arena.entries[right as usize].unwrap();
    let (l_vp, l_role, l_mult, l_dom) = arena.slices(sub);
    let (r_vp, r_role, r_mult, r_dom) = arena.slices(right);

    let common = le.vars_mask & re.vars_mask;
    let keys_count = common.count_ones() as usize;
    let (l, r) = (le.cardinality.max(0.0), re.cardinality.max(0.0));
    let stride = arena.stride;

    let mut consumed: [u64; MAX_PAIR_WORDS] =
        std::array::from_fn(|w| le.consumed_pairs[w] | re.consumed_pairs[w]);

    let mut sels = [0.0f64; MAX_DP_VARS];
    let joined_card = if l == 0.0 || r == 0.0 {
        0.0
    } else if keys_count == 0 {
        (l * r).max(0.5)
    } else {
        let (mut idx, mut cm) = (0usize, common);
        while cm != 0 {
            let k = cm.trailing_zeros() as usize;
            cm &= cm - 1;
            sels[idx] = key_selectivity(
                l_mult[k].max(0.0),
                r_mult[k].max(0.0),
                l_dom[k].max(0.0),
                r_dom[k].max(0.0),
                l,
                r,
            );
            idx += 1;
        }
        let mut card = combine_selectivities(&mut sels[..idx], l, r);
        if keys_count == 1 {
            let k = common.trailing_zeros() as usize;
            let (pl, pr) = (l_vp[k], r_vp[k]);
            if pl != u8::MAX && pr != u8::MAX {
                let bit_idx = (pl as usize) * schema.num_preds + (pr as usize);
                if bit_idx < MAX_PAIRS_BITS && !pair_consumed(&consumed, bit_idx) {
                    if let Some(cap) = schema.pair_caps[bit_idx] {
                        let (next, used) = refine_with_pair_count(
                            card,
                            l,
                            r,
                            l_mult[k].max(0.0),
                            r_mult[k].max(0.0),
                            l_dom[k].max(0.0),
                            r_dom[k].max(0.0),
                            l_role[k],
                            r_role[k],
                            cap,
                        );
                        if used {
                            set_pair_consumed(&mut consumed, bit_idx);
                            card = next;
                        }
                    }
                }
            }
        }
        card
    };

    let mut cand = DpBestMeta::new();
    cand.vp[..stride].copy_from_slice(l_vp);
    cand.roles[..stride].copy_from_slice(l_role);
    cand.mult[..stride].copy_from_slice(l_mult);
    cand.dom[..stride].copy_from_slice(l_dom);

    let mut rm = re.vars_mask;
    while rm != 0 {
        let v = rm.trailing_zeros() as usize;
        rm &= rm - 1;
        if cand.vp[v] == u8::MAX && r_vp[v] != u8::MAX {
            cand.vp[v] = r_vp[v];
            cand.roles[v] = r_role[v];
        }
        let rd = r_mult[v];
        if rd >= 0.0 {
            cand.mult[v] = if cand.mult[v] >= 0.0 {
                cand.mult[v].min(rd)
            } else {
                rd
            };
        }
        if r_dom[v] >= 0.0 {
            cand.dom[v] = merge_domain(cand.dom[v], r_dom[v]);
        }
    }
    let union_vars = le.vars_mask | re.vars_mask;
    if l > 0.0 && r > 0.0 {
        let mut um = union_vars;
        while um != 0 {
            let v = um.trailing_zeros() as usize;
            um &= um - 1;
            if cand.mult[v] >= 0.0 {
                cand.mult[v] = cand.mult[v].min(joined_card).max(1.0);
            }
        }
    }

    let r_single = right.count_ones() == 1;
    let r_probeable = r_single
        && (right.trailing_zeros() as usize) < schema.n
        && matches!(
            cluster.leaves[right.trailing_zeros() as usize],
            ClusterLeaf::Triple { .. }
        )
        && keys_count > 0;
    let lim = if is_root_sz { ctx.limit_hint } else { None };
    let inl_c = cost_inl_join(
        le.cost,
        re.cost,
        joined_card,
        r_probeable,
        keys_count == 0,
        lim,
        &ctx.weights,
    );
    let hash_c = cost_hash_join(
        le.cost,
        re.cost,
        joined_card,
        keys_count == 0,
        is_root_sz,
        lim,
        &ctx.weights,
    );
    let base_cost = if hash_c.total_cost + 1e-6 < inl_c.total_cost {
        hash_c
    } else {
        inl_c
    };

    let (fin_card, fin_cost, fin_app, pushed_sub) = apply_filters_compact(
        s,
        union_vars,
        le.vars_mask,
        re.vars_mask & !le.vars_mask,
        &cand.vp,
        joined_card,
        base_cost,
        le.applied_filters | re.applied_filters,
        schema,
        ctx,
    );

    let replace = match best {
        None => true,
        Some(cur) => {
            let diff = fin_cost.total_cost - cur.cost.total_cost;
            if diff.abs() > 1e-9 {
                diff < 0.0
            } else {
                le.first_idx < cur.first_idx
            }
        }
    };
    if replace {
        *best = Some(CompactDpEntry {
            cost: fin_cost,
            cardinality: fin_card,
            has_real_stats: le.has_real_stats || re.has_real_stats,
            vars_mask: union_vars,
            consumed_pairs: consumed,
            applied_filters: fin_app,
            first_idx: le.first_idx,
            has_filter_pushed: le.has_filter_pushed || re.has_filter_pushed || pushed_sub,
            is_left_deep_pure: r_single && le.is_left_deep_pure && !pushed_sub,
            choice: DpChoice::Join { left: sub, right },
        });
        best_meta.vp[..stride].copy_from_slice(&cand.vp[..stride]);
        best_meta.roles[..stride].copy_from_slice(&cand.roles[..stride]);
        best_meta.mult[..stride].copy_from_slice(&cand.mult[..stride]);
        best_meta.dom[..stride].copy_from_slice(&cand.dom[..stride]);
    }
}

pub(super) fn commit_best_subset(
    arena: &mut DpArena,
    s: u16,
    best: Option<CompactDpEntry>,
    best_meta: &DpBestMeta,
) {
    if let Some(entry) = best {
        arena.write_best(s, entry, best_meta);
    }
}
