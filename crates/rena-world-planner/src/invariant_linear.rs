//! 线性守恒上界陷阱归纳不变式校验（精确 `i128` 有向舍入与 checked 算术，`0 HashMap/HashSet`）。

use crate::unsat_diagnosis::{InvariantCheckContext, InvariantVerificationReport};
use rena_lo_spi::explorer::WeightedStockTermDto;
use rena_world_spi::GraphEffect;
use std::collections::{BTreeMap, BTreeSet};

const MICROS_SCALE: f64 = 1_000_000.0;
const MICROS_DENOM: i128 = 1_000_000;

fn div_floor_i128(n: i128, d: i128) -> i128 {
    let q = n / d;
    let r = n % d;
    if r != 0 && ((r < 0) != (d < 0)) {
        q - 1
    } else {
        q
    }
}

fn div_ceil_i128(n: i128, d: i128) -> i128 {
    let q = n / d;
    let r = n % d;
    if r != 0 && ((r > 0) == (d > 0)) {
        q + 1
    } else {
        q
    }
}

pub(crate) fn verify_linear_conservation(
    cert_id: &str,
    weighted_terms: &[WeightedStockTermDto],
    upper_bound: i128,
    ctx: &InvariantCheckContext,
) -> InvariantVerificationReport {
    let mut counterexamples = Vec::new();
    let mut weights: BTreeMap<(String, String), i128> = BTreeMap::new();
    let mut i1_ok = !weighted_terms.is_empty();
    if weighted_terms.is_empty() {
        counterexamples.push("empty weighted_stocks".into());
    }
    for term in weighted_terms {
        let key = (term.entity_iri.clone(), term.property_iri.clone());
        let w = i128::from(term.weight_micros);
        if w < 0 {
            i1_ok = false;
            counterexamples.push(format!("negative weight for {}|{}", key.0, key.1));
            continue;
        }
        if weights.insert(key.clone(), w).is_some() {
            i1_ok = false;
            counterexamples.push(format!("duplicate weight entry for {}|{}", key.0, key.1));
        }
    }

    // (I1): 上界侧采用向上整除 div_ceil_i128 与 checked_mul/checked_add。
    let mut init_sum: i128 = 0;
    for (key, &w) in &weights {
        match ctx.initial_stocks_micros.get(key) {
            Some(&val) => match w
                .checked_mul(val)
                .map(|p| div_ceil_i128(p, MICROS_DENOM))
                .and_then(|term| init_sum.checked_add(term))
            {
                Some(s) => init_sum = s,
                None => {
                    i1_ok = false;
                    counterexamples.push(format!("overflow in init sum for {}|{}", key.0, key.1));
                }
            },
            None => {
                i1_ok = false;
                counterexamples.push(format!("missing initial stock {}|{}", key.0, key.1));
            }
        }
    }
    if i1_ok && init_sum > upper_bound {
        i1_ok = false;
        counterexamples.push(format!(
            "initial weighted sum {init_sum} exceeds upper_bound {upper_bound}"
        ));
    }

    // (I2): 动作、阈值规则、未取消外部定时流入、在途延迟流与连续流转移闭合性校验。
    let mut i2_ok = true;
    for schema in &ctx.action_schemas {
        let param_names: BTreeSet<&str> =
            schema.parameters.iter().map(|p| p.name.as_str()).collect();
        if !effects_preserve_upper(&schema.effects, &param_names, &weights, ctx) {
            i2_ok = false;
            counterexamples.push(format!("action:{}", schema.id));
        }
    }
    for rule in &ctx.threshold_rules {
        let empty_params = BTreeSet::new();
        if !effects_preserve_upper(&rule.graph_effects, &empty_params, &weights, ctx) {
            i2_ok = false;
            counterexamples.push(format!("threshold_rule:{}", rule.id));
        }
    }
    for evt in &ctx.scheduled_inflows {
        if evt.cancelled {
            continue;
        }
        let key = (evt.entity_iri.clone(), evt.predicate_iri.clone());
        if let Some(&w) = weights.get(&key) {
            if w > 0 && evt.delta_micros > 0 {
                i2_ok = false;
                counterexamples.push(format!("scheduled_inflow:{}", evt.event_id));
            }
        }
    }
    for flow in &ctx.flow_edges {
        if flow.max_rate_micros <= 0 {
            continue;
        }
        let w_src = flow
            .source
            .as_ref()
            .and_then(|k| weights.get(k))
            .copied()
            .unwrap_or(0);
        let dst_max_w = match &flow.target {
            Some((ent, prop)) if ent.starts_with('?') => weights
                .iter()
                .filter(|((_, p), _)| p == prop)
                .map(|(_, &w)| w)
                .max()
                .unwrap_or(0),
            Some(k) => weights.get(k).copied().unwrap_or(0),
            None => 0,
        };
        if dst_max_w > w_src {
            i2_ok = false;
            counterexamples.push(format!("flow_inflow:{}", flow.flow_id));
        }
    }

    // (I3): 下界侧扣容差并向下整除 div_floor_i128；非目标加权存量必须具备已证实硬下界。
    let mut i3_ok = !weights.is_empty();
    let mut goal_min_sum: i128 = 0;
    for (key, &w) in &weights {
        if w == 0 {
            continue;
        }
        let eff_lb = match (
            ctx.goal_lower_bounds_micros.get(key),
            ctx.hard_stock_lower_bounds_micros.get(key),
        ) {
            (Some(&g), Some(&h)) => Some(g.max(h)),
            (Some(&g), None) => Some(g),
            (None, Some(&h)) => Some(h),
            (None, None) => None,
        };
        let Some(lb) = eff_lb else {
            i3_ok = false;
            counterexamples.push(format!("unbounded_weighted_stock:{}|{}", key.0, key.1));
            continue;
        };
        match w
            .checked_mul(lb)
            .map(|p| div_floor_i128(p, MICROS_DENOM))
            .and_then(|term| goal_min_sum.checked_add(term))
        {
            Some(s) => goal_min_sum = s,
            None => {
                i3_ok = false;
                counterexamples.push(format!("overflow in goal sum for {}|{}", key.0, key.1));
            }
        }
    }
    if i3_ok && goal_min_sum <= upper_bound {
        i3_ok = false;
        counterexamples.push(format!(
            "goal lower bound sum {goal_min_sum} does not exceed upper_bound {upper_bound}"
        ));
    }

    InvariantVerificationReport {
        certificate_id: cert_id.to_string(),
        verified: i1_ok && i2_ok && i3_ok,
        init_non_empty_and_entailed: i1_ok,
        transition_inductively_closed: i2_ok,
        goal_mutually_exclusive: i3_ok,
        counterexamples,
    }
}

fn effects_preserve_upper(
    effects: &[GraphEffect],
    param_names: &BTreeSet<&str>,
    weights: &BTreeMap<(String, String), i128>,
    ctx: &InvariantCheckContext,
) -> bool {
    let mut delta_sum: i128 = 0;
    for eff in effects {
        match eff {
            GraphEffect::JumpStock {
                target,
                stock,
                delta,
                delta_param,
                delta_factor,
            } => {
                let is_param = target.starts_with('?') || param_names.contains(target.as_str());
                if delta_param.is_some() {
                    let touches = if is_param {
                        weights.iter().any(|((_, p), &w)| p == stock && w > 0)
                    } else {
                        weights
                            .get(&(target.clone(), stock.clone()))
                            .is_some_and(|&w| w > 0)
                    };
                    if touches {
                        return false;
                    }
                    continue;
                }
                let Some(d) = delta else { continue };
                let eff_d = d * delta_factor.unwrap_or(1.0);
                if !eff_d.is_finite() {
                    return false;
                }
                let d_micros = (eff_d * MICROS_SCALE).ceil() as i128;
                let term = if is_param {
                    if d_micros <= 0 {
                        0
                    } else {
                        let max_w = weights
                            .iter()
                            .filter(|((_, p), _)| p == stock)
                            .map(|(_, &w)| w)
                            .max()
                            .unwrap_or(0);
                        match max_w.checked_mul(d_micros) {
                            Some(prod) => div_ceil_i128(prod, MICROS_DENOM),
                            None => return false,
                        }
                    }
                } else if let Some(&w) = weights.get(&(target.clone(), stock.clone())) {
                    match w.checked_mul(d_micros) {
                        Some(prod) => div_ceil_i128(prod, MICROS_DENOM),
                        None => return false,
                    }
                } else {
                    0
                };
                match delta_sum.checked_add(term) {
                    Some(s) => delta_sum = s,
                    None => return false,
                }
            }
            GraphEffect::SetScalar {
                target,
                stock,
                value,
            } => {
                let is_param = target.starts_with('?') || param_names.contains(target.as_str());
                let matched_keys: Vec<(String, String)> = if is_param {
                    weights
                        .iter()
                        .filter(|((_, p), &w)| p == stock && w > 0)
                        .map(|(k, _)| k.clone())
                        .collect()
                } else {
                    let k = (target.clone(), stock.clone());
                    if weights.get(&k).is_some_and(|&w| w > 0) {
                        vec![k]
                    } else {
                        Vec::new()
                    }
                };
                for k in matched_keys {
                    if !value.is_finite() {
                        return false;
                    }
                    let Some(&hard_lb) = ctx.hard_stock_lower_bounds_micros.get(&k) else {
                        return false;
                    };
                    if (*value * MICROS_SCALE).ceil() as i128 > hard_lb {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    delta_sum <= 0
}
