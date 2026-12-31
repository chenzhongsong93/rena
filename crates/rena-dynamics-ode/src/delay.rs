use crate::aux_dag::AuxValues;
use crate::compiler::{local_name, lookup_entity_scalar};
pub use crate::delay_lower::{
    compile_explicit_delays, lower_inline_delays_in_expr, sanitize_delay_id_part, stage_stock_key,
};
use crate::expr::{eval_expr_with_context, parse_expr, EvalContext, Expr};
use rena_world_spi::{CompiledDelayChain, CompiledDynamics, SpiError, SpiResult, StockKey};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct DelayValues {
    pub by_chain_id: BTreeMap<String, f64>,
    pub global_aliases: BTreeMap<String, f64>,
    pub by_entity_alias: BTreeMap<String, BTreeMap<String, f64>>,
}

impl DelayValues {
    pub fn scoped_for(&self, entity: Option<&str>) -> BTreeMap<String, f64> {
        let mut out = self.by_chain_id.clone();
        for (k, v) in &self.global_aliases {
            out.insert(k.clone(), *v);
        }
        if let Some(ent) = entity {
            if let Some(specific) = self.by_entity_alias.get(ent) {
                for (k, v) in specific {
                    out.insert(k.clone(), *v);
                }
            }
        }
        out
    }
}

pub struct CompiledDelayPlan {
    pub chain: CompiledDelayChain,
    pub input_ast: Expr,
    pub tau_ast: Expr,
    pub init_ast: Option<Expr>,
}

pub fn parse_delay_plans(chains: &[CompiledDelayChain]) -> SpiResult<Vec<CompiledDelayPlan>> {
    chains
        .iter()
        .map(|ch| {
            Ok(CompiledDelayPlan {
                chain: ch.clone(),
                input_ast: parse_expr(&ch.input_expression)?,
                tau_ast: parse_expr(&ch.delay_time_expression)?,
                init_ast: ch
                    .initial_output_expression
                    .as_deref()
                    .map(parse_expr)
                    .transpose()?,
            })
        })
        .collect()
}

pub fn init_delay_stages(
    compiled: &CompiledDynamics,
    delays: &[CompiledDelayPlan],
    stocks: &mut BTreeMap<StockKey, f64>,
    pre_aux: &AuxValues,
) -> SpiResult<()> {
    let empty_delays = BTreeMap::new();
    for dp in delays {
        let present = dp
            .chain
            .stage_keys
            .iter()
            .filter(|k| stocks.contains_key(*k))
            .count();
        let total = dp.chain.stage_keys.len();
        if present == total {
            for sk in &dp.chain.stage_keys {
                if !stocks[sk].is_finite() {
                    return Err(SpiError::NonFiniteNumber(format!(
                        "delay stage {} is non-finite",
                        sk.entity
                    )));
                }
            }
            continue;
        }
        if present > 0 {
            return Err(SpiError::Storage(format!(
                "partial delay stage state for chain '{}' ({present}/{total} stages present)",
                dp.chain.chain_id
            )));
        }
        let aux_map = pre_aux.scoped_for(dp.chain.entity.as_deref());
        let tau0 = eval_delay_expr(
            compiled,
            &dp.chain,
            &dp.tau_ast,
            stocks,
            &aux_map,
            &empty_delays,
        )?;
        if !tau0.is_finite() || tau0 <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "delay '{}' delay_time must be finite > 0, got {tau0}",
                dp.chain.chain_id
            )));
        }
        let y0 = eval_delay_expr(
            compiled,
            &dp.chain,
            dp.init_ast.as_ref().unwrap_or(&dp.input_ast),
            stocks,
            &aux_map,
            &empty_delays,
        )?;
        let stage_level = y0 * tau0 / f64::from(dp.chain.order);
        if !stage_level.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "delay '{}' initial equilibrium level is non-finite",
                dp.chain.chain_id
            )));
        }
        for sk in &dp.chain.stage_keys {
            stocks.insert(sk.clone(), stage_level);
        }
    }
    Ok(())
}

pub fn eval_delay_outputs(
    compiled: &CompiledDynamics,
    delays: &[CompiledDelayPlan],
    stocks: &BTreeMap<StockKey, f64>,
) -> SpiResult<DelayValues> {
    let mut vals = DelayValues::default();
    let empty_f64 = BTreeMap::new();
    let mut alias_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut last_alias: BTreeMap<String, f64> = BTreeMap::new();

    for dp in delays {
        let tau = eval_delay_expr(
            compiled,
            &dp.chain,
            &dp.tau_ast,
            stocks,
            &empty_f64,
            &empty_f64,
        )?;
        if !tau.is_finite() || tau <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "delay '{}' delay_time must be finite > 0, got {tau}",
                dp.chain.chain_id
            )));
        }
        let last_key = dp.chain.stage_keys.last().ok_or_else(|| {
            SpiError::ParseError(format!("delay '{}' has 0 stages", dp.chain.chain_id))
        })?;
        let last_stock = stocks.get(last_key).copied().ok_or_else(|| {
            SpiError::Storage(format!("missing delay stage stock '{}'", last_key.entity))
        })?;
        let out = last_stock * f64::from(dp.chain.order) / tau;
        if !out.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "delay '{}' output overflowed to {out}",
                dp.chain.chain_id
            )));
        }
        vals.by_chain_id.insert(dp.chain.chain_id.clone(), out);
        if let Some(ent) = &dp.chain.entity {
            vals.by_entity_alias
                .entry(ent.clone())
                .or_default()
                .insert(dp.chain.alias_key.clone(), out);
        } else {
            vals.global_aliases.insert(dp.chain.alias_key.clone(), out);
        }
        *alias_counts.entry(dp.chain.alias_key.clone()).or_insert(0) += 1;
        last_alias.insert(dp.chain.alias_key.clone(), out);
    }

    for (alias, cnt) in alias_counts {
        if cnt == 1 && !vals.global_aliases.contains_key(&alias) {
            if let Some(&v) = last_alias.get(&alias) {
                vals.global_aliases.insert(alias, v);
            }
        }
    }
    Ok(vals)
}

pub fn eval_delay_derivatives(
    compiled: &CompiledDynamics,
    delays: &[CompiledDelayPlan],
    stocks: &BTreeMap<StockKey, f64>,
    scoped_aux_by_ent: &impl Fn(Option<&str>) -> BTreeMap<String, f64>,
    delay_vals: &DelayValues,
    derivs: &mut BTreeMap<StockKey, f64>,
) -> SpiResult<()> {
    for dp in delays {
        let aux_map = scoped_aux_by_ent(dp.chain.entity.as_deref());
        let delay_map = delay_vals.scoped_for(dp.chain.entity.as_deref());
        let input = eval_delay_expr(
            compiled,
            &dp.chain,
            &dp.input_ast,
            stocks,
            &aux_map,
            &delay_map,
        )?;
        let tau = eval_delay_expr(
            compiled,
            &dp.chain,
            &dp.tau_ast,
            stocks,
            &aux_map,
            &delay_map,
        )?;
        if !tau.is_finite() || tau <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "delay '{}' delay_time must be finite > 0, got {tau}",
                dp.chain.chain_id
            )));
        }
        let rate_factor = f64::from(dp.chain.order) / tau;
        let mut prev_rate = input;
        for sk in &dp.chain.stage_keys {
            let level = stocks.get(sk).copied().ok_or_else(|| {
                SpiError::Storage(format!("missing delay stage stock '{}'", sk.entity))
            })?;
            let out_rate = level * rate_factor;
            let dk = prev_rate - out_rate;
            if !dk.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "delay '{}' derivative is non-finite",
                    dp.chain.chain_id
                )));
            }
            *derivs.entry(sk.clone()).or_insert(0.0) += dk;
            prev_rate = out_rate;
        }
    }
    Ok(())
}

fn eval_delay_expr(
    compiled: &CompiledDynamics,
    chain: &CompiledDelayChain,
    ast: &Expr,
    stocks: &BTreeMap<StockKey, f64>,
    aux_values: &BTreeMap<String, f64>,
    delay_outputs: &BTreeMap<String, f64>,
) -> SpiResult<f64> {
    let single_keys: BTreeSet<String> = chain.env_entities.keys().cloned().collect();
    let lookup = |target: &str, prop: &str| {
        let ent = resolve_delay_target(compiled, chain, target)?;
        lookup_entity_scalar(compiled, stocks, ent, prop)
    };
    let ctx = EvalContext {
        lookup: &lookup,
        aux_values,
        delay_outputs,
        lookup_tables: &compiled.lookup_tables,
        single_entities: &single_keys,
        multi_entities: &chain.env_multi_entities,
    };
    eval_expr_with_context(ast, &ctx).map(|(v, _)| v)
}

fn resolve_delay_target<'a>(
    compiled: &CompiledDynamics,
    chain: &'a CompiledDelayChain,
    target: &'a str,
) -> SpiResult<&'a str> {
    if let Some(ent) = chain.env_entities.get(target) {
        return Ok(ent.as_str());
    }
    if target.starts_with("urn:") || target.starts_with("http://") || target.starts_with("https://")
    {
        return Ok(target);
    }
    if let Some(m_ent) = &chain.entity {
        if local_name(m_ent).eq_ignore_ascii_case(target) {
            return Ok(m_ent.as_str());
        }
    }
    if compiled.entity_scalars.contains_key(target) {
        return Ok(target);
    }
    Err(SpiError::UnknownEntity(format!(
        "delay '{}' has no binding for target '{}'",
        chain.chain_id, target
    )))
}
