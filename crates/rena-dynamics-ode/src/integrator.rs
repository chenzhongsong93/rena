use crate::integrator_plan::{compile_plan, init_stocks, CompiledPlan};
use crate::rk45::integrate_rk45_segment;
use crate::slot_compile::compile_slot_program;
use crate::slot_eval::{eval_all_margins_slots, rk4_step_slots, slots_to_map, SlotWorkspace};
use crate::slot_ir::SlotProgram;
use crate::threshold::{advance_threshold_state, check_crossing, safe_margin};
use rena_world_spi::{
    CompiledDynamics, ContinuousSnapshot, IntegrationBudget, IntegrationSegment, IntegratorKind,
    SpiError, SpiResult, StockKey, TriggeredThreshold,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Hybrid RK4 / deterministic RK45 integrator over flat slot buffers with right-limit mode gating,
/// Aux DAG, Erlang Delays, Boundaries & zero-crossing root finder.
pub fn integrate_segment(
    dynamics: &CompiledDynamics,
    state: &ContinuousSnapshot,
    horizon: f64,
    budget: &IntegrationBudget,
) -> SpiResult<IntegrationSegment> {
    integrate_segment_with_cancel(dynamics, state, horizon, budget, None)
}

/// Same as [`integrate_segment`] with periodic cooperative cancellation checks across substeps.
pub fn integrate_segment_with_cancel(
    dynamics: &CompiledDynamics,
    state: &ContinuousSnapshot,
    horizon: f64,
    budget: &IntegrationBudget,
    cancel: Option<&AtomicBool>,
) -> SpiResult<IntegrationSegment> {
    if !horizon.is_finite() || horizon < 0.0 {
        return Err(SpiError::NonFiniteNumber(format!(
            "integration horizon must be finite non-negative, got {horizon}"
        )));
    }
    if !budget.dt.is_finite() || budget.dt <= 0.0 {
        return Err(SpiError::InvalidDimension(format!(
            "integration dt must be finite positive, got {}",
            budget.dt
        )));
    }
    let plan = compile_plan(dynamics)?;
    let stocks = init_stocks(&plan, state)?;
    let mut threshold_states = state.threshold_states.clone();
    for (th, _) in &plan.thresholds {
        threshold_states.entry(th.threshold_id.clone()).or_default();
    }

    let prog = compile_slot_program(&plan, &stocks);
    let mut ws = SlotWorkspace::new(&prog);
    let start_time = state.time;

    if budget.integrator == IntegratorKind::Rk45 {
        return integrate_rk45_segment(
            &plan,
            &prog,
            &mut ws,
            threshold_states,
            start_time,
            horizon,
            budget,
            cancel,
        );
    }

    integrate_rk4_segment(
        &plan,
        &prog,
        &mut ws,
        threshold_states,
        start_time,
        horizon,
        budget,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn integrate_rk4_segment(
    plan: &CompiledPlan<'_>,
    prog: &SlotProgram,
    ws: &mut SlotWorkspace,
    mut threshold_states: BTreeMap<String, rena_world_spi::ThresholdState>,
    start_time: f64,
    horizon: f64,
    budget: &IntegrationBudget,
    cancel: Option<&AtomicBool>,
) -> SpiResult<IntegrationSegment> {
    let end_target = start_time + horizon;
    let (mut cur_t, mut substeps_taken) = (start_time, 0usize);
    let mut stocks = prog.init_stocks.clone();
    let mut next_stocks = vec![0.0; stocks.len()];

    while cur_t < end_target - 1e-12 {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(SpiError::BudgetExhausted(
                "ODE integration cancelled".into(),
            ));
        }
        if substeps_taken >= budget.max_substeps {
            return Err(SpiError::BudgetExhausted(format!(
                "ODE integrator exceeded max_substeps {}",
                budget.max_substeps
            )));
        }
        let h = budget.dt.min(end_target - cur_t);
        eval_all_margins_slots(
            prog,
            &stocks,
            &mut ws.delays,
            &mut ws.aux,
            &mut ws.prev_margins,
        )?;
        rk4_step_slots(prog, &stocks, h, &mut next_stocks, ws)?;
        eval_all_margins_slots(
            prog,
            &next_stocks,
            &mut ws.delays,
            &mut ws.aux,
            &mut ws.margins,
        )?;
        substeps_taken += 1;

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
            let (t_cross, cross_stocks, cross_margins) = bisect_earliest_crossing(
                prog,
                &stocks,
                ws,
                cur_t,
                h,
                &crossing_indices,
                budget.root_tol.max(1e-11),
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
        cur_t += h;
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

fn bisect_earliest_crossing(
    prog: &SlotProgram,
    base: &[f64],
    ws: &mut SlotWorkspace,
    t_start: f64,
    h: f64,
    crossed_indices: &[usize],
    tol: f64,
) -> SpiResult<(f64, BTreeMap<StockKey, f64>, Vec<f64>)> {
    let mut hi_stocks = vec![0.0; base.len()];
    let mut hi_margins = vec![0.0; prog.thresholds.len()];
    let mut mid_stocks = vec![0.0; base.len()];
    let mut mid_margins = vec![0.0; prog.thresholds.len()];
    rk4_step_slots(prog, base, h, &mut hi_stocks, ws)?;
    eval_all_margins_slots(
        prog,
        &hi_stocks,
        &mut ws.delays,
        &mut ws.aux,
        &mut hi_margins,
    )?;

    let (mut lo, mut hi) = (0.0_f64, h);
    for _ in 0..56 {
        if (hi - lo) <= tol {
            break;
        }
        let mid = 0.5 * (lo + hi);
        rk4_step_slots(prog, base, mid, &mut mid_stocks, ws)?;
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
