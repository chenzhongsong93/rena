use crate::aux_dag::{compile_aux_instances, validate_and_order_aux_formulas};
use crate::boundary::compile_stock_boundaries;
use crate::compile_match::{
    build_registry, default_match_var, entity_has_status, entity_matches_required_props,
    index_quads, preseed_property_units, resolve_bindings, MultiStringMap, ScalarMap, StringMap,
};
pub use crate::compile_match::{expand_prop_with_entity_ns, local_name, lookup_entity_scalar};
use crate::delay::{compile_explicit_delays, lower_inline_delays_in_expr, sanitize_delay_id_part};
use crate::expr::{
    collect_lookup_tables, collect_target_usage, format_expr,
    infer_and_check_dimensions_with_context, parse_expr, Expr,
};
use rena_rdf::term::Quad;
use rena_world_spi::{
    validate_dynamics_specs, ActiveFlowInstance, ActiveThresholdInstance, AuxFormula,
    CalibrationSource, CompiledDelayChain, CompiledDynamics, DelaySpec, DimensionRegistry,
    DimensionVector, EquationSpec, FlowTemplate, LookupTable, PrefixMap, SpiError, SpiResult,
    StockKey, ThresholdRule, WorldView,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn compile_dynamics(
    view: &dyn WorldView,
    templates: &[FlowTemplate],
    rules: &[ThresholdRule],
) -> SpiResult<CompiledDynamics> {
    let prefixes = view.prefixes().clone();
    let registry = build_registry(view)?;
    let mut known_props = preseed_property_units(view)?;

    let (mut bundle_aux, mut lookup_map, mut delay_specs, mut stock_boundaries_spec) =
        (Vec::new(), BTreeMap::new(), Vec::new(), Vec::new());
    if let Some(bundle) = view.mechanisms() {
        bundle_aux = bundle.aux_formulas.clone();
        for t in &bundle.lookup_tables {
            lookup_map.insert(t.id.clone(), t.clone());
        }
        delay_specs = bundle.delay_chains.clone();
        stock_boundaries_spec = bundle.stock_boundaries.clone();
    }
    let eq_pairs: Vec<(&str, &EquationSpec)> = templates
        .iter()
        .filter_map(|t| t.equation_spec.as_ref().map(|s| (t.id.as_str(), s)))
        .collect();
    validate_dynamics_specs(
        &bundle_aux,
        &lookup_map.values().cloned().collect::<Vec<_>>(),
        &delay_specs,
        &stock_boundaries_spec,
        &eq_pairs,
    )?;

    let quads = view.state_quads();
    let (entity_scalars, entity_strings, entity_multi_strings) = index_quads(&quads)?;

    let mut calibration_sources: BTreeMap<String, CalibrationSource> = BTreeMap::new();
    let ordered_aux =
        validate_and_order_aux_formulas(&bundle_aux, &lookup_map, &mut calibration_sources)?;
    let mut known_aux_dims = BTreeMap::new();
    for (aux, _) in &ordered_aux {
        if let Some(u) = &aux.unit {
            known_aux_dims.insert(aux.id.clone(), DimensionVector::parse(u)?);
        }
    }

    let resolved_templates = resolve_flow_equations(templates, &mut calibration_sources)?;
    check_all_dimensions_and_tables(
        &registry,
        &mut known_props,
        &ordered_aux,
        &resolved_templates,
        rules,
        &delay_specs,
        &lookup_map,
        &known_aux_dims,
    )?;

    let mut stock_keys_set = BTreeSet::new();
    let mut delay_chains = Vec::new();
    let aux_instances = compile_aux_instances(
        view,
        &quads,
        &prefixes,
        &ordered_aux,
        &mut delay_chains,
        &mut stock_keys_set,
    )?;
    compile_explicit_delays(
        view,
        &quads,
        &prefixes,
        &delay_specs,
        &mut delay_chains,
        &mut stock_keys_set,
    )?;
    let flows = compile_flows(
        view,
        &quads,
        &prefixes,
        &entity_scalars,
        &entity_strings,
        &entity_multi_strings,
        &resolved_templates,
        &mut delay_chains,
        &mut stock_keys_set,
    )?;
    let stock_boundaries = compile_stock_boundaries(
        view,
        &stock_boundaries_spec,
        &prefixes,
        &entity_scalars,
        &mut stock_keys_set,
    )?;
    let thresholds = compile_thresholds(view, rules, &prefixes);

    Ok(CompiledDynamics {
        world_head: view.head_digest().clone(),
        compiled_at: view.current_time(),
        prefixes,
        registry,
        entity_scalars,
        entity_strings,
        entity_multi_strings,
        stock_keys: stock_keys_set.into_iter().collect(),
        flows,
        thresholds,
        templates: resolved_templates,
        aux_instances,
        lookup_tables: lookup_map,
        delay_chains,
        stock_boundaries,
        calibration_sources,
    })
}

fn resolve_flow_equations(
    templates: &[FlowTemplate],
    cal_sources: &mut BTreeMap<String, CalibrationSource>,
) -> SpiResult<Vec<FlowTemplate>> {
    let mut out = Vec::with_capacity(templates.len());
    for tpl in templates {
        let mut cloned = tpl.clone();
        if let Some(spec) = &tpl.equation_spec {
            match spec {
                EquationSpec::Qualitative { drivers, .. } => {
                    return Err(SpiError::InvalidDimension(format!(
                        "flow '{}' has Qualitative EquationSpec ({} drivers) and cannot compile for RK4",
                        tpl.id, drivers.len()
                    )));
                }
                EquationSpec::Calibrated {
                    expr, calibration, ..
                } => {
                    if cloned.rate_expression.trim().is_empty() {
                        cloned.rate_expression = expr.clone();
                    } else if parse_expr(&cloned.rate_expression)? != parse_expr(expr)? {
                        return Err(SpiError::ParseError(format!(
                            "flow '{}' rate_expression conflicts with EquationSpec::Calibrated expr",
                            tpl.id
                        )));
                    }
                    cal_sources.insert(tpl.id.clone(), *calibration);
                }
            }
        }
        out.push(cloned);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn check_all_dimensions_and_tables(
    registry: &DimensionRegistry,
    known_props: &mut BTreeMap<String, DimensionVector>,
    ordered_aux: &[(AuxFormula, Expr)],
    templates: &[FlowTemplate],
    rules: &[ThresholdRule],
    delay_specs: &[DelaySpec],
    lookup_map: &BTreeMap<String, LookupTable>,
    known_aux: &BTreeMap<String, DimensionVector>,
) -> SpiResult<()> {
    let mut checks: Vec<(Expr, Option<DimensionVector>, String)> = Vec::new();
    for (aux, ast) in ordered_aux {
        let unit = aux
            .unit
            .as_deref()
            .map(DimensionVector::parse)
            .transpose()?;
        checks.push((ast.clone(), unit, format!("aux {}", aux.id)));
    }
    for tpl in templates {
        let rate_ast = parse_expr(&tpl.rate_expression)?;
        checks.push((
            rate_ast,
            Some(DimensionVector::parse(&tpl.rate_unit)?),
            format!("flow {}", tpl.id),
        ));
        if let Some(cond) = &tpl.active_when {
            checks.push((
                parse_expr(cond)?,
                Some(DimensionVector::dimensionless()),
                format!("flow {} active_when", tpl.id),
            ));
        }
    }
    for rule in rules {
        checks.push((
            parse_expr(&rule.condition)?,
            Some(DimensionVector::dimensionless()),
            format!("threshold {}", rule.id),
        ));
    }
    for d in delay_specs {
        let unit = d.unit.as_deref().map(DimensionVector::parse).transpose()?;
        checks.push((
            parse_expr(&d.input_expression)?,
            unit.clone(),
            format!("delay {} input", d.id),
        ));
        checks.push((
            parse_expr(&d.delay_time_expression)?,
            None,
            format!("delay {} tau", d.id),
        ));
        if let Some(init) = &d.initial_output_expression {
            checks.push((parse_expr(init)?, unit, format!("delay {} init", d.id)));
        }
    }
    let mut tables_used = BTreeSet::new();
    for (ast, _, label) in &checks {
        collect_lookup_tables(ast, &mut tables_used);
        for tbl in &tables_used {
            if !lookup_map.contains_key(tbl) {
                return Err(SpiError::UnknownEntity(format!(
                    "{label} references unknown lookup table '{tbl}'"
                )));
            }
        }
        tables_used.clear();
    }
    let refs: Vec<(&Expr, Option<DimensionVector>, &str)> = checks
        .iter()
        .map(|(e, d, c)| (e, d.clone(), c.as_str()))
        .collect();
    infer_and_check_dimensions_with_context(registry, known_props, &refs, lookup_map, known_aux)
}

#[allow(clippy::too_many_arguments)]
fn compile_flows(
    view: &dyn WorldView,
    quads: &[Quad],
    prefixes: &PrefixMap,
    entity_scalars: &ScalarMap,
    entity_strings: &StringMap,
    entity_multi_strings: &MultiStringMap,
    templates: &[FlowTemplate],
    delay_chains: &mut Vec<CompiledDelayChain>,
    stock_keys_set: &mut BTreeSet<StockKey>,
) -> SpiResult<Vec<ActiveFlowInstance>> {
    let mut flows = Vec::new();
    for tpl in templates {
        let rate_ast = parse_expr(&tpl.rate_expression)?;
        let (mut bare, mut agg) = collect_target_usage(&rate_ast);
        if let Some(cond) = &tpl.active_when {
            let (cb, ca) = collect_target_usage(&parse_expr(cond)?);
            bare.extend(cb);
            agg.extend(ca);
        }
        for ep in [tpl.outflow.as_ref(), tpl.inflow.as_ref()]
            .into_iter()
            .flatten()
        {
            bare.insert(ep.target.clone());
        }
        let mut candidates = view.entities_of_type(&tpl.match_spec.entity_type);
        candidates.sort();
        candidates.dedup();
        for entity_iri in candidates {
            if let Some(req_status) = &tpl.match_spec.required_status {
                if !entity_has_status(
                    entity_strings,
                    entity_multi_strings,
                    &entity_iri,
                    prefixes,
                    &prefixes.expand(req_status),
                ) {
                    continue;
                }
            }
            if !entity_matches_required_props(
                entity_scalars,
                entity_multi_strings,
                &entity_iri,
                prefixes,
                &tpl.match_spec.required_properties,
            ) {
                continue;
            }
            let var_name = default_match_var(&tpl.match_spec.entity_type, tpl);
            let Some((env_entities, env_multi_entities)) = resolve_bindings(
                view,
                quads,
                prefixes,
                &entity_iri,
                &var_name,
                &tpl.match_spec.bindings,
                &bare,
                &agg,
                &format!("flow '{}'", tpl.id),
            )?
            else {
                continue;
            };
            let resolve_ep = |ep: &rena_world_spi::FlowEndpoint| -> SpiResult<StockKey> {
                let ent = env_entities.get(&ep.target).ok_or_else(|| {
                    SpiError::UnknownEntity(format!(
                        "flow {} endpoint target alias '{}' unbound",
                        tpl.id, ep.target
                    ))
                })?;
                Ok(StockKey {
                    entity: ent.clone(),
                    property: expand_prop_with_entity_ns(prefixes, ent, &ep.stock),
                })
            };
            let outflow = tpl.outflow.as_ref().map(resolve_ep).transpose()?;
            let inflow = tpl.inflow.as_ref().map(resolve_ep).transpose()?;
            if let Some(k) = &outflow {
                stock_keys_set.insert(k.clone());
            }
            if let Some(k) = &inflow {
                stock_keys_set.insert(k.clone());
            }
            let lowered_rate = lower_inline_delays_in_expr(
                &format!(
                    "flow_{}_{}",
                    sanitize_delay_id_part(&tpl.id),
                    sanitize_delay_id_part(&entity_iri)
                ),
                Some(&entity_iri),
                &env_entities,
                &env_multi_entities,
                &rate_ast,
                delay_chains,
                stock_keys_set,
            )?;
            flows.push(ActiveFlowInstance {
                template_id: tpl.id.clone(),
                matched_entity: entity_iri,
                env_entities,
                env_multi_entities,
                rate_expression: format_expr(&lowered_rate),
                rate_unit: DimensionVector::parse(&tpl.rate_unit)?,
                outflow,
                inflow,
            });
        }
    }
    Ok(flows)
}

fn compile_thresholds(
    view: &dyn WorldView,
    rules: &[ThresholdRule],
    prefixes: &PrefixMap,
) -> Vec<ActiveThresholdInstance> {
    let mut thresholds = Vec::new();
    for rule in rules {
        let mut ents = view.entities_of_type(&rule.match_type);
        ents.sort();
        ents.dedup();
        for entity_iri in ents {
            thresholds.push(ActiveThresholdInstance {
                threshold_id: format!("{}:{}", rule.id, prefixes.compact(&entity_iri)),
                rule_id: rule.id.clone(),
                matched_entity: entity_iri,
                rule: rule.clone(),
            });
        }
    }
    thresholds.sort_by(|a, b| a.threshold_id.cmp(&b.threshold_id));
    thresholds
}
