//! Issue `#213` (`RENA-QUERY-I213-01`)：CBO 连接基数单一真相源
//! （域感知多键基数 + `S-S` 角色安全的 `pair_count` 共现校正）。

use crate::algebra::{GraphName, Variable};
use crate::optimize::cbo::cardinality::CboEstimate;
use crate::optimize::cbo::CboContext;
use rena_rdf::term::NamedNode;
use std::collections::HashSet;

/// 变量在三元组中的角色掩码（与 `var_predicates` 并行下标）。
pub const ROLE_UNKNOWN: u8 = 0;
pub const ROLE_SUBJ: u8 = 1;
pub const ROLE_OBJ: u8 = 2;
pub const ROLE_BOTH: u8 = ROLE_SUBJ | ROLE_OBJ;

pub const POINT_DOMAIN_THRESHOLD: f64 = 1.5;

pub(crate) type JoinMetaTuple = (
    Vec<(Variable, f64)>,
    Vec<(Variable, f64)>,
    Vec<(Variable, NamedNode)>,
    Vec<u8>,
    Vec<(NamedNode, NamedNode)>,
    HashSet<Variable>,
);

#[inline]
pub fn effective_domain(mult: f64, dom: f64) -> f64 {
    if dom > 0.0 {
        dom.max(mult)
    } else {
        mult.max(0.0)
    }
}

#[inline]
pub fn merge_domain(prev: f64, next: f64) -> f64 {
    if prev <= 0.0 {
        next
    } else if next <= 0.0 {
        prev
    } else {
        prev.min(next)
    }
}

#[inline]
pub fn key_selectivity(dvl: f64, dvr: f64, dom_l: f64, dom_r: f64, l: f64, r: f64) -> f64 {
    let eff_l = effective_domain(dvl, dom_l);
    let eff_r = effective_domain(dvr, dom_r);
    let dv = eff_l.max(eff_r);
    if dv > 1.0 {
        (1.0 / dv).clamp(1e-9, 1.0)
    } else if eff_l > 0.0 || eff_r > 0.0 {
        1.0
    } else {
        (1.0 / l.max(r).max(2.0)).clamp(1e-6, 0.5)
    }
}

#[inline]
pub fn combine_selectivities(sels: &mut [f64], l: f64, r: f64) -> f64 {
    if sels.is_empty() {
        return (l * r).max(0.5);
    }
    sels.sort_unstable_by(f64::total_cmp);
    let mut prod = 1.0f64;
    for (i, &sel) in sels.iter().enumerate() {
        prod *= sel.powf(0.5f64.powi(i as i32));
    }
    let upper = (l * r).max(0.5);
    (l * r * prod).clamp(0.5, upper)
}

/// 单键 `pair_count` 角色安全共现校正：返回 `(new_card, consumed)`。
/// `stats_builder.rs` 的 `obj_masks`/`obj_extra` 为全图共享 65,536 上限且易被无关高基数谓语饱和截断，
/// 故仅在确认 `S-S`（随主语流式统计无全局截断）或双侧 `ROLE_UNKNOWN` 退化路径消费 `pair_count`。
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn refine_with_pair_count(
    card: f64,
    l: f64,
    r: f64,
    dvl: f64,
    dvr: f64,
    dom_l: f64,
    dom_r: f64,
    role_l: u8,
    role_r: u8,
    pc: f64,
) -> (f64, bool) {
    if pc <= 0.0 {
        return (card, false);
    }
    let ss_ok = (role_l & ROLE_SUBJ) != 0 && (role_r & ROLE_SUBJ) != 0;
    if !ss_ok && (role_l != ROLE_UNKNOWN || role_r != ROLE_UNKNOWN) {
        return (card, false);
    }
    if dom_l > POINT_DOMAIN_THRESHOLD && dom_r > POINT_DOMAIN_THRESHOLD && ss_ok {
        let eff_pc = pc.min(dom_l).min(dom_r);
        let co_card = (l * r * eff_pc) / (dom_l * dom_r);
        return (card.min(co_card.max(0.5)), true);
    }
    let fan_l = if dvl > 0.0 { (l / dvl).max(1.0) } else { 1.0 };
    let fan_r = if dvr > 0.0 { (r / dvr).max(1.0) } else { 1.0 };
    let row_cap = pc * fan_l * fan_r;
    (card.min(row_cap.max(0.5)), true)
}

#[inline]
fn find_val(list: &[(Variable, f64)], k: &Variable) -> f64 {
    list.iter()
        .find(|(v, _)| v == k)
        .map(|(_, d)| *d)
        .unwrap_or(0.0)
}

#[inline]
fn find_pred_and_role(est: &CboEstimate, k: &Variable) -> Option<(NamedNode, u8)> {
    let idx = est.var_predicates.iter().position(|(v, _)| v == k)?;
    let role = est.var_pred_roles.get(idx).copied().unwrap_or(ROLE_UNKNOWN);
    Some((est.var_predicates[idx].1.clone(), role))
}

pub(crate) fn merge_join_metadata(left: &CboEstimate, right: &CboEstimate) -> JoinMetaTuple {
    let mut consumed = left.consumed_pairs.clone();
    for cp in &right.consumed_pairs {
        if !consumed.contains(cp) {
            consumed.push(cp.clone());
        }
    }
    let mut mult = left.multiplicities.clone();
    for (v, d) in &right.multiplicities {
        if let Some(ex) = mult.iter_mut().find(|(ev, _)| ev == v) {
            ex.1 = ex.1.min(*d);
        } else {
            mult.push((v.clone(), *d));
        }
    }
    let mut doms = left.var_domains.clone();
    for (v, d) in &right.var_domains {
        if let Some(ex) = doms.iter_mut().find(|(ev, _)| ev == v) {
            ex.1 = merge_domain(ex.1, *d);
        } else {
            doms.push((v.clone(), *d));
        }
    }
    let mut vps = left.var_predicates.clone();
    let mut roles = left.var_pred_roles.clone();
    roles.resize(vps.len(), ROLE_UNKNOWN);
    for (idx, (v, p)) in right.var_predicates.iter().enumerate() {
        if !vps.iter().any(|(ev, _)| ev == v) {
            let role = right
                .var_pred_roles
                .get(idx)
                .copied()
                .unwrap_or(ROLE_UNKNOWN);
            vps.push((v.clone(), p.clone()));
            roles.push(role);
        }
    }
    let mut range_vars_used = left.range_vars_used.clone();
    range_vars_used.extend(right.range_vars_used.iter().cloned());
    (mult, doms, vps, roles, consumed, range_vars_used)
}

pub(crate) fn compute_multi_key_join_card(
    left: &CboEstimate,
    right: &CboEstimate,
    keys: &[Variable],
    l: f64,
    r: f64,
) -> f64 {
    if keys.is_empty() {
        return (l * r).max(0.5);
    }
    let mut sels: Vec<f64> = Vec::with_capacity(keys.len());
    for k in keys {
        let dvl = find_val(&left.multiplicities, k);
        let dvr = find_val(&right.multiplicities, k);
        let dom_l = find_val(&left.var_domains, k);
        let dom_r = find_val(&right.var_domains, k);
        sels.push(key_selectivity(dvl, dvr, dom_l, dom_r, l, r));
    }
    combine_selectivities(&mut sels, l, r)
}

pub(crate) fn apply_pair_count_cap(
    card: f64,
    left: &CboEstimate,
    right: &CboEstimate,
    keys: &[Variable],
    consumed: &mut Vec<(NamedNode, NamedNode)>,
    ctx: &CboContext<'_>,
) -> f64 {
    if keys.len() != 1 {
        return card;
    }
    let k = &keys[0];
    let (Some((pl, role_l)), Some((pr, role_r))) =
        (find_pred_and_role(left, k), find_pred_and_role(right, k))
    else {
        return card;
    };
    if consumed.contains(&(pl.clone(), pr.clone())) {
        return card;
    }
    let pc = ctx.stats.and_then(|s| match ctx.graph {
        GraphName::Named(g) | GraphName::DefaultSource(g) => s
            .predicate_pair_in(&pl, &pr, g)
            .or_else(|| s.pair_count(&pl, &pr)),
        _ => s.pair_count(&pl, &pr),
    });
    let Some(pc) = pc else {
        return card;
    };
    let dvl = find_val(&left.multiplicities, k);
    let dvr = find_val(&right.multiplicities, k);
    let dom_l = find_val(&left.var_domains, k);
    let dom_r = find_val(&right.var_domains, k);
    let (next, used) = refine_with_pair_count(
        card,
        left.cardinality.max(0.0),
        right.cardinality.max(0.0),
        dvl,
        dvr,
        dom_l,
        dom_r,
        role_l,
        role_r,
        (pc as f64).max(0.5),
    );
    if used {
        consumed.push((pl, pr));
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_card_fanout_role_guard_and_point_lookup_invariants() {
        // 1. 1:N S-S 扇出（119 ⋈ 92,902, ds_offers=950, pair_count=119）保留 ~11,637
        let base_fn =
            119.0 * 92_902.0 * key_selectivity(119.0, 950.0, 119.0, 950.0, 119.0, 92_902.0);
        let (refined, used) = refine_with_pair_count(
            base_fn, 119.0, 92_902.0, 119.0, 950.0, 119.0, 950.0, ROLE_SUBJ, ROLE_SUBJ, 119.0,
        );
        assert!(used);
        assert!((refined - 11_637.2).abs() < 1.0, "refined={refined}");

        // 2. 纯 S-O 反例：pair_count=1 不得将 10,000 压成 1.0，且不置 consumed
        let (so_card, so_used) = refine_with_pair_count(
            10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, 10_000.0, ROLE_SUBJ,
            ROLE_OBJ, 1.0,
        );
        assert!(!so_used);
        assert_eq!(so_card, 10_000.0);

        // 3. O-O（含低域、高域与单点）均跳过 pair_count（避免共享 obj_masks 截断失真）且不置 consumed
        let (oo_low, oo_low_used) = refine_with_pair_count(
            5_000.0, 10_000.0, 10_000.0, 100.0, 100.0, 100.0, 100.0, ROLE_OBJ, ROLE_OBJ, 1.0,
        );
        assert!(!oo_low_used);
        assert_eq!(oo_low, 5_000.0);

        let (oo_big, oo_big_used) = refine_with_pair_count(
            50_000.0, 80_000.0, 80_000.0, 80_000.0, 80_000.0, 80_000.0, 80_000.0, ROLE_OBJ,
            ROLE_OBJ, 10.0,
        );
        assert!(!oo_big_used);
        assert_eq!(oo_big, 50_000.0);

        // 3b. 单点查询 O-O（dom_l = 1.0）：跳过 pair_count，保持无偏 base_card ~821.12
        let pt_base = 1.0 * 20_528.0 * key_selectivity(1.0, 25.0, 1.0, 25.0, 1.0, 20_528.0);
        let (pt_oo, pt_oo_used) = refine_with_pair_count(
            pt_base, 1.0, 20_528.0, 1.0, 25.0, 1.0, 25.0, ROLE_OBJ, ROLE_OBJ, 25.0,
        );
        assert!(!pt_oo_used);
        assert!((pt_oo - 821.12).abs() < 0.5, "pt_oo={pt_oo}");

        // 3c. 半未知角色（一侧 ROLE_OBJ、一侧 ROLE_UNKNOWN）：跳过 pair_count，不跌落 row_cap
        let (half_u, half_used) = refine_with_pair_count(
            10_000.0,
            10_000.0,
            10_000.0,
            10_000.0,
            10_000.0,
            10_000.0,
            10_000.0,
            ROLE_OBJ,
            ROLE_UNKNOWN,
            1.0,
        );
        assert!(!half_used);
        assert_eq!(half_u, 10_000.0);

        // 4. eff_pc 钳位：即使 pair_count > min(dom_l, dom_r) 也永不上拉
        let indep = 500.0 * 600.0 / 2_000.0;
        let (capped, c_used) = refine_with_pair_count(
            indep, 500.0, 600.0, 500.0, 600.0, 1_000.0, 2_000.0, ROLE_SUBJ, ROLE_SUBJ, 9_999.0,
        );
        assert!(c_used);
        assert!(capped <= indep + 1e-9, "capped={capped} indep={indep}");

        // 5. 单点查询 S-S（dom_l = 1.0）：走 row_cap 且置 consumed
        let pt_ss_base = 1.0 * 20_528.0 * key_selectivity(1.0, 25.0, 1.0, 25.0, 1.0, 20_528.0);
        let (pt_ss, pt_ss_used) = refine_with_pair_count(
            pt_ss_base, 1.0, 20_528.0, 1.0, 25.0, 1.0, 25.0, ROLE_SUBJ, ROLE_SUBJ, 25.0,
        );
        assert!(pt_ss_used);
        assert!((pt_ss - 821.12).abs() < 0.5, "pt_ss={pt_ss}");

        // 6. 双侧 ROLE_UNKNOWN 退化路径仍走 row_cap
        let (unk_card, unk_used) = refine_with_pair_count(
            5_000.0,
            5_000.0,
            100.0,
            5_000.0,
            100.0,
            5_000.0,
            100.0,
            ROLE_UNKNOWN,
            ROLE_UNKNOWN,
            10.0,
        );
        assert!(unk_used);
        assert_eq!(unk_card, 10.0);

        // 7. 多态大域合并保留窄域
        assert_eq!(merge_domain(100_000.0, 20_000.0), 20_000.0);
        assert_eq!(merge_domain(0.0, 500.0), 500.0);
    }
}
