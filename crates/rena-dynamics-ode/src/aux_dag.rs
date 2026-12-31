use crate::compiler::{local_name, lookup_entity_scalar};
use crate::delay::DelayValues;
use crate::expr::{
    collect_aux_deps, collect_lookup_tables, eval_expr_with_context, parse_expr, EvalContext, Expr,
};
use rena_world_spi::{
    AuxFormula, CalibrationSource, CompiledAuxInstance, CompiledDynamics, EquationSpec,
    LookupTable, SpiError, SpiResult, StockKey,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct AuxValues {
    pub global: BTreeMap<String, f64>,
    pub by_entity: BTreeMap<String, BTreeMap<String, f64>>,
}

impl AuxValues {
    pub fn scoped_for(&self, entity: Option<&str>) -> BTreeMap<String, f64> {
        let mut out = self.global.clone();
        if let Some(ent) = entity {
            if let Some(specific) = self.by_entity.get(ent) {
                for (k, v) in specific {
                    out.insert(k.clone(), *v);
                }
            }
        }
        out
    }

    pub fn lookup_entity_aux(&self, entity: &str, prop: &str) -> Option<f64> {
        self.by_entity
            .get(entity)
            .and_then(|m| m.get(local_name(prop)).copied())
    }
}

pub fn eval_lookup_table(table: &LookupTable, x: f64) -> SpiResult<f64> {
    if !x.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "lookup('{}') input must be finite, got {x}",
            table.id
        )));
    }
    let pts = &table.points;
    if pts.len() < 2 {
        return Err(SpiError::ParseError(format!(
            "lookup table '{}' requires at least 2 points",
            table.id
        )));
    }
    if x <= pts[0].0 {
        return Ok(pts[0].1);
    }
    let last = pts[pts.len() - 1];
    if x >= last.0 {
        return Ok(last.1);
    }
    let idx = pts.partition_point(|&(px, _)| px <= x);
    let (x0, y0) = pts[idx - 1];
    let (x1, y1) = pts[idx];
    let denom = x1 - x0;
    if denom <= 0.0 || !denom.is_finite() {
        return Err(SpiError::ParseError(format!(
            "lookup table '{}' x coordinates must strictly increase",
            table.id
        )));
    }
    let y = y0 + (x - x0) / denom * (y1 - y0);
    if !y.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "lookup('{}') interpolation overflowed",
            table.id
        )));
    }
    Ok(y)
}

pub fn validate_and_order_aux_formulas(
    bundle_aux: &[AuxFormula],
    lookup_tables: &BTreeMap<String, LookupTable>,
    calibration_sources: &mut BTreeMap<String, CalibrationSource>,
) -> SpiResult<Vec<(AuxFormula, Expr)>> {
    let mut normalized = Vec::with_capacity(bundle_aux.len());
    let mut by_id = BTreeMap::new();

    for aux in bundle_aux {
        let mut effective_expr = aux.expression.clone();
        if let Some(spec) = &aux.equation_spec {
            match spec {
                EquationSpec::Qualitative { drivers, .. } => {
                    return Err(SpiError::InvalidDimension(format!(
                        "aux '{}' has Qualitative EquationSpec ({} drivers) and cannot run under RK4",
                        aux.id,
                        drivers.len()
                    )));
                }
                EquationSpec::Calibrated {
                    expr, calibration, ..
                } => {
                    if effective_expr.trim().is_empty() {
                        effective_expr = expr.clone();
                    } else if parse_expr(&effective_expr)? != parse_expr(expr)? {
                        return Err(SpiError::ParseError(format!(
                            "aux '{}' expression conflicts with EquationSpec::Calibrated expr",
                            aux.id
                        )));
                    }
                    calibration_sources.insert(aux.id.clone(), *calibration);
                }
            }
        }
        let ast = parse_expr(&effective_expr)?;
        let mut tables_used = BTreeSet::new();
        collect_lookup_tables(&ast, &mut tables_used);
        for tbl in tables_used {
            if !lookup_tables.contains_key(&tbl) {
                return Err(SpiError::UnknownEntity(format!(
                    "aux '{}' references unknown lookup table '{tbl}'",
                    aux.id
                )));
            }
        }
        let mut cloned = aux.clone();
        cloned.expression = effective_expr;
        by_id.insert(cloned.id.clone(), (cloned, ast));
    }

    let mut in_degree: BTreeMap<String, usize> = by_id.keys().map(|id| (id.clone(), 0)).collect();
    let mut dependents: BTreeMap<String, BTreeSet<String>> = by_id
        .keys()
        .map(|id| (id.clone(), BTreeSet::new()))
        .collect();

    for (id, (_aux, ast)) in &by_id {
        let mut deps = BTreeSet::new();
        collect_aux_deps(ast, &mut deps);
        for dep in deps {
            if !by_id.contains_key(&dep) {
                return Err(SpiError::UnknownEntity(format!(
                    "aux '{id}' references undeclared aux.{dep}"
                )));
            }
            if dependents
                .get_mut(&dep)
                .expect("checked in by_id")
                .insert(id.clone())
            {
                *in_degree.get_mut(id).expect("checked in by_id") += 1;
            }
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter_map(|(id, &deg)| if deg == 0 { Some(id.clone()) } else { None })
        .collect();

    while let Some(id) = ready.pop_first() {
        let item = by_id.get(&id).expect("id exists").clone();
        normalized.push(item);
        if let Some(children) = dependents.get(&id) {
            for child in children {
                let deg = in_degree.get_mut(child).expect("child exists");
                *deg -= 1;
                if *deg == 0 {
                    ready.insert(child.clone());
                }
            }
        }
    }

    if normalized.len() != in_degree.len() {
        let cycle_nodes: Vec<&str> = in_degree
            .iter()
            .filter_map(|(k, &d)| if d > 0 { Some(k.as_str()) } else { None })
            .collect();
        return Err(SpiError::ParseError(format!(
            "algebraic cycle detected among AuxFormulas: {cycle_nodes:?}"
        )));
    }
    Ok(normalized)
}

pub fn eval_aux_dag(
    compiled: &CompiledDynamics,
    parsed_aux: &[(CompiledAuxInstance, Expr)],
    stocks: &BTreeMap<StockKey, f64>,
    delay_values: &DelayValues,
) -> SpiResult<AuxValues> {
    let mut out = AuxValues::default();
    let mut total_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (inst, _) in parsed_aux {
        *total_counts.entry(inst.aux_id.as_str()).or_insert(0) += 1;
    }

    for (inst, expr) in parsed_aux {
        let scoped_aux = out.scoped_for(inst.entity.as_deref());
        let scoped_delays = delay_values.scoped_for(inst.entity.as_deref());
        let single_keys: BTreeSet<String> = inst.env_entities.keys().cloned().collect();
        let lookup = |target: &str, prop: &str| -> SpiResult<f64> {
            let ent = resolve_aux_target(compiled, inst, target)?;
            match lookup_entity_scalar(compiled, stocks, ent, prop) {
                Ok(v) => Ok(v),
                Err(_) => out.lookup_entity_aux(ent, prop).ok_or_else(|| {
                    SpiError::UnknownProperty(format!(
                        "scalar property '{prop}' not found on '{ent}'"
                    ))
                }),
            }
        };
        let ctx = EvalContext {
            lookup: &lookup,
            aux_values: &scoped_aux,
            delay_outputs: &scoped_delays,
            lookup_tables: &compiled.lookup_tables,
            single_entities: &single_keys,
            multi_entities: &inst.env_multi_entities,
        };
        let (val, _) = eval_expr_with_context(expr, &ctx)?;
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "aux '{}' evaluated to non-finite value {val}",
                inst.aux_id
            )));
        }
        if let Some(ent) = &inst.entity {
            out.by_entity
                .entry(ent.clone())
                .or_default()
                .insert(inst.aux_id.clone(), val);
            if total_counts.get(inst.aux_id.as_str()).copied() == Some(1) {
                out.global.entry(inst.aux_id.clone()).or_insert(val);
            }
        } else {
            out.global.insert(inst.aux_id.clone(), val);
        }
    }
    Ok(out)
}

fn resolve_aux_target<'a>(
    compiled: &CompiledDynamics,
    inst: &'a CompiledAuxInstance,
    target: &'a str,
) -> SpiResult<&'a str> {
    if let Some(ent) = inst.env_entities.get(target) {
        return Ok(ent.as_str());
    }
    if target.starts_with("urn:") || target.starts_with("http://") || target.starts_with("https://")
    {
        return Ok(target);
    }
    if let Some(m_ent) = &inst.entity {
        if local_name(m_ent).eq_ignore_ascii_case(target) {
            return Ok(m_ent.as_str());
        }
    }
    if compiled.entity_scalars.contains_key(target) {
        return Ok(target);
    }
    Err(SpiError::UnknownEntity(format!(
        "aux '{}' has no binding for target '{}'",
        inst.aux_id, target
    )))
}

pub fn compile_aux_instances(
    view: &dyn rena_world_spi::WorldView,
    quads: &[rena_rdf::term::Quad],
    prefixes: &rena_world_spi::PrefixMap,
    ordered_aux: &[(AuxFormula, Expr)],
    delay_chains: &mut Vec<rena_world_spi::CompiledDelayChain>,
    stock_keys_set: &mut BTreeSet<StockKey>,
) -> SpiResult<Vec<CompiledAuxInstance>> {
    use crate::compile_match::resolve_bindings;
    use crate::delay::{lower_inline_delays_in_expr, sanitize_delay_id_part};
    use crate::expr::{collect_target_usage, format_expr};

    let mut instances = Vec::new();
    for (aux, ast) in ordered_aux {
        let (bare, agg) = collect_target_usage(ast);
        match &aux.match_type {
            None => {
                if !aux.bindings.is_empty() {
                    return Err(SpiError::ParseError(format!(
                        "aux '{}' declares bindings without match_type",
                        aux.id
                    )));
                }
                let lowered = lower_inline_delays_in_expr(
                    &format!("aux_{}", sanitize_delay_id_part(&aux.id)),
                    None,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    ast,
                    delay_chains,
                    stock_keys_set,
                )?;
                instances.push(CompiledAuxInstance {
                    aux_id: aux.id.clone(),
                    entity: None,
                    env_entities: BTreeMap::new(),
                    env_multi_entities: BTreeMap::new(),
                    expression: format_expr(&lowered),
                });
            }
            Some(ty) => {
                let mut ents = view.entities_of_type(ty);
                ents.sort();
                ents.dedup();
                for ent in ents {
                    let var = aux
                        .var
                        .clone()
                        .unwrap_or_else(|| local_name(ty).to_ascii_lowercase());
                    let Some((env_single, env_multi)) = resolve_bindings(
                        view,
                        quads,
                        prefixes,
                        &ent,
                        &var,
                        &aux.bindings,
                        &bare,
                        &agg,
                        &format!("aux '{}'", aux.id),
                    )?
                    else {
                        continue;
                    };
                    let lowered = lower_inline_delays_in_expr(
                        &format!(
                            "aux_{}_{}",
                            sanitize_delay_id_part(&aux.id),
                            sanitize_delay_id_part(&ent)
                        ),
                        Some(&ent),
                        &env_single,
                        &env_multi,
                        ast,
                        delay_chains,
                        stock_keys_set,
                    )?;
                    instances.push(CompiledAuxInstance {
                        aux_id: aux.id.clone(),
                        entity: Some(ent),
                        env_entities: env_single,
                        env_multi_entities: env_multi,
                        expression: format_expr(&lowered),
                    });
                }
            }
        }
    }
    Ok(instances)
}
