use crate::det_math::det_pow;
use crate::expr_eval::safe_clamp;
use crate::integrator_plan::CompiledPlan;
use crate::slot_eval::{
    clamp_and_check_slots, clamp_depletion_slots, determine_right_limit_modes_slots,
    eval_all_margins_slots, eval_derivatives_slots, slots_to_map, SlotWorkspace,
};
use crate::slot_ir::SlotProgram;
use crate::threshold::{advance_threshold_state, check_crossing, safe_margin};
use rena_world_spi::{
    IntegrationBudget, IntegrationSegment, SpiError, SpiResult, ThresholdState, TriggeredThreshold,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

// Dormand-Prince 5(4) tableau coefficients
const A21: f64 = 1.0 / 5.0;
const A31: f64 = 3.0 / 40.0;
const A32: f64 = 9.0 / 40.0;
const A41: f64 = 44.0 / 45.0;
const A42: f64 = -56.0 / 15.0;
const A43: f64 = 32.0 / 9.0;
const A51: f64 = 19372.0 / 6561.0;
const A52: f64 = -25360.0 / 2187.0;
const A53: f64 = 64448.0 / 6561.0;
const A54: f64 = -212.0 / 729.0;
const A61: f64 = 9017.0 / 3168.0;
const A62: f64 = -355.0 / 33.0;
const A63: f64 = 46732.0 / 5247.0;
const A64: f64 = 49.0 / 176.0;
const A65: f64 = -5103.0 / 18656.0;

// 5th-order weights (also FSAL a71..a76)
const B1: f64 = 35.0 / 384.0;
const B3: f64 = 500.0 / 1113.0;
const B4: f64 = 125.0 / 192.0;
const B5: f64 = -2187.0 / 6784.0;
const B6: f64 = 11.0 / 84.0;

// Error weights b5 - b4
const E1: f64 = 71.0 / 57600.0;
const E3: f64 = -71.0 / 16695.0;
const E4: f64 = 71.0 / 1920.0;
const E5: f64 = -17253.0 / 339200.0;
const E6: f64 = 22.0 / 525.0;
const E7: f64 = -1.0 / 40.0;

struct Rk45Params {
    rtol: f64,
    atol: f64,
    min_dt: f64,
    max_dt: f64,
}

fn validate_rk45_params(budget: &IntegrationBudget, horizon: f64) -> SpiResult<Rk45Params> {
    let rtol = budget.rtol.unwrap_or(1e-6);
    let atol = budget.atol.unwrap_or(1e-8);
    let min_dt = budget.min_dt.unwrap_or((budget.dt * 1e-6).max(1e-12));
    let max_dt = budget.max_dt.unwrap_or(horizon.max(budget.dt));
    for (name, val) in [
        ("rtol", rtol),
        ("atol", atol),
        ("min_dt", min_dt),
        ("max_dt", max_dt),
    ] {
        if !val.is_finite() || val <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "RK45 {name} must be finite positive, got {val}"
            )));
        }
    }
    if min_dt > max_dt {
        return Err(SpiError::InvalidDimension(format!(
            "RK45 min_dt ({min_dt}) exceeds max_dt ({max_dt})"
        )));
    }
    Ok(Rk45Params {
        rtol,
        atol,
        min_dt,
        max_dt,
    })
}

fn dp54_trial(
    prog: &SlotProgram,
    y0: &[f64],
    h: f64,
    have_k1: bool,
    out: &mut [f64],
    ws: &mut SlotWorkspace,
) -> SpiResult<f64> {
    let n = y0.len();
    let eval_k = |state: &[f64], m: &[bool], d: &mut [f64], a: &mut [f64], k: &mut [f64]| {
        eval_derivatives_slots(prog, state, m, d, a, k)
    };
    if !have_k1 {
        determine_right_limit_modes_slots(prog, y0, h, ws)?;
        eval_k(y0, &ws.modes, &mut ws.delays, &mut ws.aux, &mut ws.k1)?;
    }

    let SlotWorkspace {
        tmp,
        modes,
        delays,
        aux,
        k1,
        k2,
        k3,
        k4,
        k5,
        k6,
        k7,
        ..
    } = ws;

    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * A21 * k1[i];
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_k(tmp, modes, delays, aux, k2)?;

    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * (A31 * k1[i] + A32 * k2[i]);
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_k(tmp, modes, delays, aux, k3)?;

    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * (A41 * k1[i] + A42 * k2[i] + A43 * k3[i]);
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_k(tmp, modes, delays, aux, k4)?;

    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * (A51 * k1[i] + A52 * k2[i] + A53 * k3[i] + A54 * k4[i]);
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_k(tmp, modes, delays, aux, k5)?;

    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * (A61 * k1[i] + A62 * k2[i] + A63 * k3[i] + A64 * k4[i] + A65 * k5[i]);
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_k(tmp, modes, delays, aux, k6)?;

    for (i, &y) in y0.iter().enumerate() {
        let next_val = y + h * (B1 * k1[i] + B3 * k3[i] + B4 * k4[i] + B5 * k5[i] + B6 * k6[i]);
        if !next_val.is_finite() {
            let key = &prog.stock_keys[i];
            return Err(SpiError::NonFiniteNumber(format!(
                "non-finite stock value after RK45 trial step on {}.{}",
                key.entity, key.property
            )));
        }
        out[i] = next_val;
    }

    eval_k(out, modes, delays, aux, k7)?;

    if n == 0 {
        return Ok(0.0);
    }
    Ok(h)
}

fn compute_scaled_error(y0: &[f64], y5: &[f64], h: f64, ws: &SlotWorkspace, p: &Rk45Params) -> f64 {
    let n = y0.len();
    if n == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0;
    for i in 0..n {
        let err_i = h
            * (E1 * ws.k1[i]
                + E3 * ws.k3[i]
                + E4 * ws.k4[i]
                + E5 * ws.k5[i]
                + E6 * ws.k6[i]
                + E7 * ws.k7[i]);
        let sc = p.atol + p.rtol * y0[i].abs().max(y5[i].abs());
        let ratio = err_i / sc;
        sum_sq += ratio * ratio;
    }
    (sum_sq / (n as f64)).sqrt()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn integrate_rk45_segment(
    plan: &CompiledPlan<'_>,
    prog: &SlotProgram,
    ws: &mut SlotWorkspace,
    mut threshold_states: BTreeMap<String, ThresholdState>,
    start_time: f64,
    horizon: f64,
    budget: &IntegrationBudget,
    cancel: Option<&AtomicBool>,
) -> SpiResult<IntegrationSegment> {
    let params = validate_rk45_params(budget, horizon)?;
    let end_target = start_time + horizon;
    let mut cur_t = start_time;
    let mut h = safe_clamp(budget.dt, params.min_dt, params.max_dt, "rk45_init_dt")?;
    let mut substeps_taken = 0usize;
    let mut have_fsal = false;
    let can_reuse_fsal = !prog.has_active_when && !prog.has_depletion_boundary;
    let mut stocks = prog.init_stocks.clone();
    let mut next_stocks = vec![0.0; stocks.len()];

    while cur_t < end_target - 1e-12 {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(SpiError::BudgetExhausted(
                "ODE RK45 integration cancelled".into(),
            ));
        }
        let remaining = end_target - cur_t;
        if h > remaining {
            h = remaining;
        }
        eval_all_margins_slots(
            prog,
            &stocks,
            &mut ws.delays,
            &mut ws.aux,
            &mut ws.prev_margins,
        )?;

        let accepted_h = loop {
            if substeps_taken >= budget.max_substeps {
                return Err(SpiError::BudgetExhausted(format!(
                    "ODE RK45 integrator exceeded max_substeps {}",
                    budget.max_substeps
                )));
            }
            substeps_taken += 1;
            let trial_res = dp54_trial(
                prog,
                &stocks,
                h,
                can_reuse_fsal && have_fsal,
                &mut next_stocks,
                ws,
            );

            match trial_res {
                Err(err)
                    if h > params.min_dt * 1.001 && matches!(err, SpiError::NonFiniteNumber(_)) =>
                {
                    h = (0.5 * h).max(params.min_dt);
                    have_fsal = false;
                    continue;
                }
                Err(err) => return Err(err),
                Ok(_) => {}
            }

            let err = compute_scaled_error(&stocks, &next_stocks, h, ws, &params);
            if err <= 1.0 || h <= params.min_dt * (1.0 + 1e-12) {
                let clamped = clamp_and_check_slots(prog, &mut next_stocks)?;
                let h_done = h;
                let factor = if err <= 1e-16 {
                    5.0
                } else {
                    safe_clamp(0.9 * det_pow(err, -0.2), 0.2, 5.0, "rk45_scale")?
                };
                h = safe_clamp(h * factor, params.min_dt, params.max_dt, "rk45_next_dt")?;
                have_fsal = can_reuse_fsal && !clamped;
                break h_done;
            }
            let factor = safe_clamp(0.9 * det_pow(err, -0.2), 0.2, 0.9, "rk45_shrink")?;
            h = (h * factor).max(params.min_dt);
        };

        eval_all_margins_slots(
            prog,
            &next_stocks,
            &mut ws.delays,
            &mut ws.aux,
            &mut ws.margins,
        )?;

        let crossing_indices: Vec<usize> = plan
            .thresholds
            .iter()
            .enumerate()
            .filter_map(|(idx, (th, _))| {
                let st = threshold_states
                    .get(&th.threshold_id)
                    .cloned()
                    .unwrap_or_default();
                check_crossing(&st, ws.prev_margins[idx], ws.margins[idx]).then_some(idx)
            })
            .collect();

        if !crossing_indices.is_empty() {
            let (t_cross, cross_stocks, cross_margins) = bisect_rk45_crossing(
                prog,
                &stocks,
                &next_stocks,
                ws,
                (cur_t, accepted_h, budget.root_tol.max(1e-11)),
                &crossing_indices,
            )?;
            let mut triggered = Vec::new();
            for (idx, (th, _)) in plan.thresholds.iter().enumerate() {
                let entry = threshold_states.entry(th.threshold_id.clone()).or_default();
                if let Some(key) = advance_threshold_state(
                    &budget.boundary_id,
                    &th.threshold_id,
                    entry,
                    ws.prev_margins[idx],
                    cross_margins[idx],
                )? {
                    triggered.push(TriggeredThreshold {
                        key,
                        rule_id: th.rule_id.clone(),
                        target_entity: th.matched_entity.clone(),
                        emit_event: th.rule.emit_event.clone(),
                        crossing_time: t_cross,
                        margin_before: ws.prev_margins[idx],
                        margin_after: cross_margins[idx],
                        effects: th.rule.graph_effects.clone(),
                    });
                }
            }
            return Ok(IntegrationSegment {
                start_time,
                end_time: t_cross,
                stopped_at_event: !triggered.is_empty(),
                stocks: cross_stocks,
                threshold_states,
                triggered,
                substeps_taken,
            });
        }

        for (idx, (th, _)) in plan.thresholds.iter().enumerate() {
            if let Some(entry) = threshold_states.get_mut(&th.threshold_id) {
                entry.last_value = ws.margins[idx];
                entry.armed = safe_margin(ws.margins[idx]);
            }
        }
        std::mem::swap(&mut stocks, &mut next_stocks);
        if have_fsal {
            std::mem::swap(&mut ws.k1, &mut ws.k7);
        }
        cur_t += accepted_h;
    }

    Ok(IntegrationSegment {
        start_time,
        end_time: end_target,
        stopped_at_event: false,
        stocks: slots_to_map(&prog.stock_keys, &stocks),
        threshold_states,
        triggered: Vec::new(),
        substeps_taken,
    })
}

fn bisect_rk45_crossing(
    prog: &SlotProgram,
    base: &[f64],
    initial_hi: &[f64],
    ws: &mut SlotWorkspace,
    window: (f64, f64, f64),
    crossed_indices: &[usize],
) -> SpiResult<(f64, BTreeMap<rena_world_spi::StockKey, f64>, Vec<f64>)> {
    let (t_start, h, tol) = window;
    let mut hi_stocks = initial_hi.to_vec();
    let mut hi_margins = ws.margins.clone();
    let mut mid_stocks = vec![0.0; base.len()];
    let mut mid_margins = vec![0.0; prog.thresholds.len()];
    let (mut lo, mut hi) = (0.0_f64, h);
    for _ in 0..56 {
        if (hi - lo) <= tol {
            break;
        }
        let mid = 0.5 * (lo + hi);
        dp54_trial(prog, base, mid, false, &mut mid_stocks, ws)?;
        clamp_and_check_slots(prog, &mut mid_stocks)?;
        eval_all_margins_slots(
            prog,
            &mid_stocks,
            &mut ws.delays,
            &mut ws.aux,
            &mut mid_margins,
        )?;
        if crossed_indices
            .iter()
            .any(|&idx| !safe_margin(mid_margins[idx]))
        {
            hi = mid;
            hi_stocks.copy_from_slice(&mid_stocks);
            hi_margins.copy_from_slice(&mid_margins);
        } else {
            lo = mid;
        }
    }
    Ok((
        t_start + hi,
        slots_to_map(&prog.stock_keys, &hi_stocks),
        hi_margins,
    ))
}
