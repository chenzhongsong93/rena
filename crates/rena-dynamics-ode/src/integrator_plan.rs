use crate::aux_dag::eval_aux_dag;
use crate::boundary::check_strict_invariants;
use crate::compiler::lookup_entity_scalar;
use crate::delay::{init_delay_stages, parse_delay_plans, CompiledDelayPlan, DelayValues};
use crate::expr::{parse_expr, Expr};
use rena_world_spi::{
    is_sys_delay_entity, ActiveFlowInstance, ActiveThresholdInstance, CompiledAuxInstance,
    CompiledDynamics, ContinuousSnapshot, SpiResult, StockKey,
};
use std::collections::BTreeMap;

pub(crate) struct CompiledPlan<'a> {
    pub dynamics: &'a CompiledDynamics,
    pub expr_pool: Vec<Expr>,
    pub flows: Vec<(&'a ActiveFlowInstance, usize, Option<usize>)>,
    pub thresholds: Vec<(&'a ActiveThresholdInstance, usize)>,
    pub aux_plans: Vec<(&'a CompiledAuxInstance, usize)>,
    pub delay_plans: Vec<CompiledDelayPlan>,
}

fn intern_expr<'a>(
    src: &'a str,
    memo: &mut BTreeMap<&'a str, usize>,
    pool: &mut Vec<Expr>,
) -> SpiResult<usize> {
    if let Some(&idx) = memo.get(src) {
        return Ok(idx);
    }
    let idx = pool.len();
    pool.push(parse_expr(src)?);
    memo.insert(src, idx);
    Ok(idx)
}

pub(crate) fn compile_plan(dynamics: &CompiledDynamics) -> SpiResult<CompiledPlan<'_>> {
    let mut expr_memo = BTreeMap::new();
    let mut expr_pool = Vec::new();
    let template_active: BTreeMap<&str, &str> = dynamics
        .templates
        .iter()
        .filter_map(|t| t.active_when.as_deref().map(|aw| (t.id.as_str(), aw)))
        .collect();

    let mut flows = Vec::with_capacity(dynamics.flows.len());
    for f in &dynamics.flows {
        let rate_idx = intern_expr(&f.rate_expression, &mut expr_memo, &mut expr_pool)?;
        let active_idx = template_active
            .get(f.template_id.as_str())
            .map(|aw| intern_expr(aw, &mut expr_memo, &mut expr_pool))
            .transpose()?;
        flows.push((f, rate_idx, active_idx));
    }
    let mut thresholds = Vec::with_capacity(dynamics.thresholds.len());
    for th in &dynamics.thresholds {
        let cond_idx = intern_expr(&th.rule.condition, &mut expr_memo, &mut expr_pool)?;
        thresholds.push((th, cond_idx));
    }
    let mut aux_plans = Vec::with_capacity(dynamics.aux_instances.len());
    for a in &dynamics.aux_instances {
        let expr_idx = intern_expr(&a.expression, &mut expr_memo, &mut expr_pool)?;
        aux_plans.push((a, expr_idx));
    }
    let delay_plans = parse_delay_plans(&dynamics.delay_chains)?;
    Ok(CompiledPlan {
        dynamics,
        expr_pool,
        flows,
        thresholds,
        aux_plans,
        delay_plans,
    })
}

pub(crate) fn init_stocks(
    plan: &CompiledPlan<'_>,
    state: &ContinuousSnapshot,
) -> SpiResult<BTreeMap<StockKey, f64>> {
    let mut stocks = state.stocks.clone();
    for key in &plan.dynamics.stock_keys {
        if !stocks.contains_key(key) && !is_sys_delay_entity(&key.entity) {
            stocks.insert(
                key.clone(),
                lookup_entity_scalar(plan.dynamics, &stocks, &key.entity, &key.property)?,
            );
        }
    }
    if !plan.delay_plans.is_empty() {
        let aux_owned: Vec<(CompiledAuxInstance, Expr)> = plan
            .aux_plans
            .iter()
            .map(|(inst, idx)| ((*inst).clone(), plan.expr_pool[*idx].clone()))
            .collect();
        let pre_aux = eval_aux_dag(plan.dynamics, &aux_owned, &stocks, &DelayValues::default())
            .unwrap_or_default();
        init_delay_stages(plan.dynamics, &plan.delay_plans, &mut stocks, &pre_aux)?;
    }
    check_strict_invariants(&plan.dynamics.stock_boundaries, &stocks)?;
    Ok(stocks)
}
