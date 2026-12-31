use crate::compile_match::expand_prop_with_entity_ns;
use crate::compiler::local_name;
use crate::expr::{Expr, FuncName, MAX_EXPR_DEPTH};
use crate::expr_ast::{collect_multi_aliases, first_field_target};
use crate::integrator_plan::CompiledPlan;
use crate::slot_ir::{
    SlotAux, SlotBoundary, SlotDelay, SlotErrKind, SlotExpr, SlotFlow, SlotProgram, SlotThreshold,
};
use rena_world_spi::{BoundaryKind, StockKey};
use std::borrow::Cow;
use std::collections::BTreeMap;

struct CompileTables<'a> {
    plan: &'a CompiledPlan<'a>,
    stock_index: BTreeMap<(&'a str, &'a str), usize>,
    stock_by_ent: BTreeMap<&'a str, Vec<(&'a str, usize)>>,
    lookup_index: BTreeMap<&'a str, usize>,
    delay_by_chain: BTreeMap<&'a str, usize>,
    delay_global: BTreeMap<&'a str, usize>,
    delay_by_ent: BTreeMap<&'a str, BTreeMap<&'a str, usize>>,
    aux_global: BTreeMap<&'a str, usize>,
    aux_by_ent: BTreeMap<&'a str, BTreeMap<&'a str, usize>>,
}

struct TargetScope<'a> {
    matched_entity: Option<&'a str>,
    single_entities: &'a BTreeMap<String, String>,
    multi_entities: &'a BTreeMap<String, Vec<String>>,
    allow_entity_aux: bool,
    use_threshold_fallback: bool,
    threshold_primary_var: Option<&'a str>,
    use_empty_aux_delay: bool,
    context_kind: &'static str,
    context_id: &'a str,
}

impl<'a> TargetScope<'a> {
    fn base(
        context_kind: &'static str,
        context_id: &'a str,
        matched_entity: Option<&'a str>,
        single_entities: &'a BTreeMap<String, String>,
        multi_entities: &'a BTreeMap<String, Vec<String>>,
    ) -> Self {
        Self {
            matched_entity,
            single_entities,
            multi_entities,
            allow_entity_aux: true,
            use_threshold_fallback: false,
            threshold_primary_var: None,
            use_empty_aux_delay: false,
            context_kind,
            context_id,
        }
    }
}

impl<'a> CompileTables<'a> {
    fn stock_slot(&self, key: &StockKey) -> Option<usize> {
        self.stock_index
            .get(&(key.entity.as_str(), key.property.as_str()))
            .copied()
    }

    fn resolve_stock_or_scalar(&self, ent: &str, prop: &str) -> Result<SlotExpr, ()> {
        let dyn_c = self.plan.dynamics;
        let expanded = expand_prop_with_entity_ns(&dyn_c.prefixes, ent, prop);
        if let Some(&idx) = self.stock_index.get(&(ent, expanded.as_str())) {
            return Ok(SlotExpr::Stock(idx));
        }
        let target_local = local_name(prop);
        if let Some(list) = self.stock_by_ent.get(ent) {
            for (p, idx) in list {
                if local_name(p) == target_local {
                    return Ok(SlotExpr::Stock(*idx));
                }
            }
        }
        if let Some(props) = dyn_c.entity_scalars.get(ent) {
            if let Some(&val) = props.get(&expanded) {
                return Ok(SlotExpr::Number(val));
            }
            for (p, &val) in props {
                if local_name(p) == target_local {
                    return Ok(SlotExpr::Number(val));
                }
            }
        }
        Err(())
    }

    fn resolve_aux_scoped(&self, ent: Option<&str>, key: &str) -> Option<usize> {
        if let Some(e) = ent {
            if let Some(idx) = self.aux_by_ent.get(e).and_then(|m| m.get(key)) {
                return Some(*idx);
            }
        }
        self.aux_global.get(key).copied()
    }

    fn resolve_aux_on_entity(&self, ent: &str, prop: &str) -> Option<usize> {
        self.aux_by_ent
            .get(ent)
            .and_then(|m| m.get(local_name(prop)).copied())
    }

    fn resolve_delay_scoped(&self, ent: Option<&str>, key: &str) -> Option<usize> {
        if let Some(e) = ent {
            if let Some(idx) = self.delay_by_ent.get(e).and_then(|m| m.get(key)) {
                return Some(*idx);
            }
        }
        if let Some(&idx) = self.delay_global.get(key) {
            return Some(idx);
        }
        self.delay_by_chain.get(key).copied()
    }

    fn resolve_entity<'s>(
        &'s self,
        scope: &TargetScope<'s>,
        target: &'s str,
    ) -> Result<Cow<'s, str>, String> {
        if let Some(ent) = scope.single_entities.get(target) {
            return Ok(Cow::Borrowed(ent.as_str()));
        }
        if scope.use_threshold_fallback {
            if target == "self" || scope.threshold_primary_var == Some(target) {
                if let Some(m) = scope.matched_entity {
                    return Ok(Cow::Borrowed(m));
                }
            }
            let expanded = self.plan.dynamics.prefixes.expand(target);
            if self.plan.dynamics.entity_scalars.contains_key(&expanded) {
                return Ok(Cow::Owned(expanded));
            }
            return Ok(Cow::Borrowed(target));
        }
        if target.starts_with("urn:")
            || target.starts_with("http://")
            || target.starts_with("https://")
        {
            return Ok(Cow::Borrowed(target));
        }
        if let Some(m) = scope.matched_entity {
            if local_name(m).eq_ignore_ascii_case(target) {
                return Ok(Cow::Borrowed(m));
            }
        }
        if self.plan.dynamics.entity_scalars.contains_key(target) {
            return Ok(Cow::Borrowed(target));
        }
        Err(format!(
            "{} '{}' has no binding for target '{}'",
            scope.context_kind, scope.context_id, target
        ))
    }
}

pub(crate) fn compile_slot_program<'a>(
    plan: &'a CompiledPlan<'a>,
    initial_stocks: &'a BTreeMap<StockKey, f64>,
) -> SlotProgram {
    let mut stock_keys = Vec::with_capacity(initial_stocks.len());
    let mut init_stocks = Vec::with_capacity(initial_stocks.len());
    let mut stock_index = BTreeMap::new();
    let mut stock_by_ent: BTreeMap<&'a str, Vec<(&'a str, usize)>> = BTreeMap::new();
    for (idx, (k, &v)) in initial_stocks.iter().enumerate() {
        stock_keys.push(k.clone());
        init_stocks.push(v);
        stock_index.insert((k.entity.as_str(), k.property.as_str()), idx);
        stock_by_ent
            .entry(k.entity.as_str())
            .or_default()
            .push((k.property.as_str(), idx));
    }

    let mut lookup_tables = Vec::with_capacity(plan.dynamics.lookup_tables.len());
    let mut lookup_index = BTreeMap::new();
    for (idx, (name, tbl)) in plan.dynamics.lookup_tables.iter().enumerate() {
        lookup_index.insert(name.as_str(), idx);
        lookup_tables.push(tbl.clone());
    }

    let mut delay_by_chain = BTreeMap::new();
    let mut delay_global = BTreeMap::new();
    let mut delay_by_ent: BTreeMap<&'a str, BTreeMap<&'a str, usize>> = BTreeMap::new();
    let mut alias_counts: BTreeMap<&'a str, usize> = BTreeMap::new();
    let mut last_alias: BTreeMap<&'a str, usize> = BTreeMap::new();
    for (idx, dp) in plan.delay_plans.iter().enumerate() {
        delay_by_chain.insert(dp.chain.chain_id.as_str(), idx);
        let alias = dp.chain.alias_key.as_str();
        if let Some(ent) = &dp.chain.entity {
            delay_by_ent
                .entry(ent.as_str())
                .or_default()
                .insert(alias, idx);
        } else {
            delay_global.insert(alias, idx);
        }
        *alias_counts.entry(alias).or_insert(0) += 1;
        last_alias.insert(alias, idx);
    }
    for (alias, cnt) in alias_counts {
        if cnt == 1 && !delay_global.contains_key(alias) {
            if let Some(&idx) = last_alias.get(alias) {
                delay_global.insert(alias, idx);
            }
        }
    }

    let mut aux_total_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (inst, _) in &plan.aux_plans {
        *aux_total_counts.entry(inst.aux_id.as_str()).or_insert(0) += 1;
    }

    let mut tbl = CompileTables {
        plan,
        stock_index,
        stock_by_ent,
        lookup_index,
        delay_by_chain,
        delay_global,
        delay_by_ent,
        aux_global: BTreeMap::new(),
        aux_by_ent: BTreeMap::new(),
    };

    let empty_overrides = BTreeMap::new();
    let mut aux = Vec::with_capacity(plan.aux_plans.len());
    for (idx, (inst, expr_idx)) in plan.aux_plans.iter().enumerate() {
        let scope = TargetScope::base(
            "aux",
            &inst.aux_id,
            inst.entity.as_deref(),
            &inst.env_entities,
            &inst.env_multi_entities,
        );
        let compiled_expr = compile_expr(
            &plan.expr_pool[*expr_idx],
            &tbl,
            &scope,
            &empty_overrides,
            0,
        );
        aux.push(SlotAux {
            aux_id: inst.aux_id.clone(),
            expr: compiled_expr,
        });
        let aux_key = inst.aux_id.as_str();
        if let Some(ent) = &inst.entity {
            tbl.aux_by_ent
                .entry(ent.as_str())
                .or_default()
                .insert(aux_key, idx);
            if aux_total_counts.get(aux_key).copied() == Some(1) {
                tbl.aux_global.entry(aux_key).or_insert(idx);
            }
        } else {
            tbl.aux_global.insert(aux_key, idx);
        }
    }

    let mut delays = Vec::with_capacity(plan.delay_plans.len());
    for dp in &plan.delay_plans {
        let mut out_scope = TargetScope::base(
            "delay",
            &dp.chain.chain_id,
            dp.chain.entity.as_deref(),
            &dp.chain.env_entities,
            &dp.chain.env_multi_entities,
        );
        out_scope.allow_entity_aux = false;
        out_scope.use_empty_aux_delay = true;
        let tau_output = compile_expr(&dp.tau_ast, &tbl, &out_scope, &empty_overrides, 0);
        out_scope.use_empty_aux_delay = false;
        let tau_deriv = compile_expr(&dp.tau_ast, &tbl, &out_scope, &empty_overrides, 0);
        let input = compile_expr(&dp.input_ast, &tbl, &out_scope, &empty_overrides, 0);
        let stage_slots: Vec<usize> = dp
            .chain
            .stage_keys
            .iter()
            .filter_map(|sk| tbl.stock_slot(sk))
            .collect();
        let last_stage_slot = stage_slots.last().copied();
        delays.push(SlotDelay {
            chain_id: dp.chain.chain_id.clone(),
            order: f64::from(dp.chain.order),
            input,
            tau_output,
            tau_deriv,
            stage_slots,
            last_stage_slot,
        });
    }

    let mut flows = Vec::with_capacity(plan.flows.len());
    let mut has_active_when = false;
    for (flow, rate_idx, active_idx) in &plan.flows {
        let scope = TargetScope::base(
            "flow",
            &flow.template_id,
            Some(&flow.matched_entity),
            &flow.env_entities,
            &flow.env_multi_entities,
        );
        let rate = compile_expr(
            &plan.expr_pool[*rate_idx],
            &tbl,
            &scope,
            &empty_overrides,
            0,
        );
        let active_when =
            active_idx.map(|i| compile_expr(&plan.expr_pool[i], &tbl, &scope, &empty_overrides, 0));
        has_active_when |= active_when.is_some();
        flows.push(SlotFlow {
            template_id: flow.template_id.clone(),
            rate,
            active_when,
            outflow_slot: flow.outflow.as_ref().and_then(|k| tbl.stock_slot(k)),
            inflow_slot: flow.inflow.as_ref().and_then(|k| tbl.stock_slot(k)),
        });
    }

    let (empty_single, empty_multi) = (BTreeMap::new(), BTreeMap::new());
    let mut thresholds = Vec::with_capacity(plan.thresholds.len());
    for (th, cond_idx) in &plan.thresholds {
        let cond = &plan.expr_pool[*cond_idx];
        let mut scope = TargetScope::base(
            "threshold",
            &th.rule_id,
            Some(&th.matched_entity),
            &empty_single,
            &empty_multi,
        );
        scope.use_threshold_fallback = true;
        scope.threshold_primary_var = first_field_target(cond);
        thresholds.push(SlotThreshold {
            raw_condition: th.rule.condition.clone(),
            condition: compile_expr(cond, &tbl, &scope, &empty_overrides, 0),
        });
    }

    let mut boundaries = Vec::new();
    let mut has_depletion_boundary = false;
    for (key, bound) in &plan.dynamics.stock_boundaries {
        if let Some(slot) = tbl.stock_slot(key) {
            if bound.kind == BoundaryKind::DepletionOrSaturation {
                has_depletion_boundary = true;
            }
            boundaries.push(SlotBoundary {
                slot,
                entity: key.entity.clone(),
                property: key.property.clone(),
                min: bound.min,
                max: bound.max,
                kind: bound.kind,
            });
        }
    }

    SlotProgram {
        stock_keys,
        init_stocks,
        lookup_tables,
        aux,
        delays,
        flows,
        thresholds,
        boundaries,
        has_active_when,
        has_depletion_boundary,
    }
}

fn compile_expr<'s>(
    expr: &'s Expr,
    tbl: &CompileTables<'_>,
    scope: &TargetScope<'s>,
    overrides: &BTreeMap<String, String>,
    depth: usize,
) -> SlotExpr {
    if depth > MAX_EXPR_DEPTH {
        return SlotExpr::Error {
            kind: SlotErrKind::Parse,
            msg: format!("expression evaluation depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"),
        };
    }
    match expr {
        Expr::Number { value, .. } => SlotExpr::Number(*value),
        Expr::EntityRef(alias) => SlotExpr::Error {
            kind: SlotErrKind::Parse,
            msg: format!("bare entity alias '{alias}' is only allowed directly inside count()"),
        },
        Expr::Field { target, prop } => compile_field(target, prop, tbl, scope, overrides),
        Expr::Lookup { table, arg } => match tbl.lookup_index.get(table.as_str()) {
            Some(&table_idx) => SlotExpr::Lookup {
                table_idx,
                arg: Box::new(compile_expr(arg, tbl, scope, overrides, depth + 1)),
                table_name: table.clone(),
            },
            None => SlotExpr::Error {
                kind: SlotErrKind::UnknownEntity,
                msg: format!("lookup table '{table}' not found"),
            },
        },
        Expr::UnaryNeg(inner) => SlotExpr::UnaryNeg(Box::new(compile_expr(
            inner,
            tbl,
            scope,
            overrides,
            depth + 1,
        ))),
        Expr::Binary { op, left, right } => SlotExpr::Binary {
            op: *op,
            left: Box::new(compile_expr(left, tbl, scope, overrides, depth + 1)),
            right: Box::new(compile_expr(right, tbl, scope, overrides, depth + 1)),
        },
        Expr::Compare { op, left, right } => SlotExpr::Compare {
            op: *op,
            left: Box::new(compile_expr(left, tbl, scope, overrides, depth + 1)),
            right: Box::new(compile_expr(right, tbl, scope, overrides, depth + 1)),
        },
        Expr::Call { func, args } => compile_call(*func, args, tbl, scope, overrides, depth),
    }
}

fn compile_field<'s>(
    target: &'s str,
    prop: &str,
    tbl: &CompileTables<'_>,
    scope: &TargetScope<'s>,
    overrides: &BTreeMap<String, String>,
) -> SlotExpr {
    if !overrides.contains_key(target) && !scope.use_empty_aux_delay {
        if target == "aux" {
            if let Some(idx) = tbl.resolve_aux_scoped(scope.matched_entity, prop) {
                return SlotExpr::Aux(idx);
            }
        }
        if target == "delay" {
            if let Some(idx) = tbl.resolve_delay_scoped(scope.matched_entity, prop) {
                return SlotExpr::Delay(idx);
            }
        }
        if scope.multi_entities.contains_key(target) {
            return SlotExpr::Error {
                kind: SlotErrKind::Parse,
                msg: format!(
                    "multi-edge alias '{target}' cannot access '.{prop}' directly without sum/avg/count/min/max"
                ),
            };
        }
    }
    let resolved = match overrides.get(target) {
        Some(ov) => Cow::Borrowed(ov.as_str()),
        None => match tbl.resolve_entity(scope, target) {
            Ok(ent) => ent,
            Err(msg) => {
                return SlotExpr::Error {
                    kind: SlotErrKind::UnknownEntity,
                    msg,
                }
            }
        },
    };
    if let Ok(slot) = tbl.resolve_stock_or_scalar(&resolved, prop) {
        return slot;
    }
    if scope.allow_entity_aux && !scope.use_empty_aux_delay {
        if let Some(idx) = tbl.resolve_aux_on_entity(&resolved, prop) {
            return SlotExpr::Aux(idx);
        }
    }
    SlotExpr::Error {
        kind: SlotErrKind::UnknownProperty,
        msg: format!("scalar property '{prop}' not found on '{resolved}'"),
    }
}

fn compile_call<'s>(
    func: FuncName,
    args: &'s [Expr],
    tbl: &CompileTables<'_>,
    scope: &TargetScope<'s>,
    overrides: &BTreeMap<String, String>,
    depth: usize,
) -> SlotExpr {
    match func {
        FuncName::IfElse => {
            let [cond, then_e, else_e] = args else {
                return SlotExpr::Error {
                    kind: SlotErrKind::Parse,
                    msg: "wrong argument count for IfElse (expected 3)".into(),
                };
            };
            SlotExpr::IfElse {
                cond: Box::new(compile_expr(cond, tbl, scope, overrides, depth + 1)),
                then_e: Box::new(compile_expr(then_e, tbl, scope, overrides, depth + 1)),
                else_e: Box::new(compile_expr(else_e, tbl, scope, overrides, depth + 1)),
            }
        }
        FuncName::Delay1 | FuncName::Delay3 => SlotExpr::Error {
            kind: SlotErrKind::Parse,
            msg: "inline delay1/delay3 must be lowered during compile_dynamics".into(),
        },
        FuncName::Sum | FuncName::Avg | FuncName::Count | FuncName::Min | FuncName::Max
            if args.len() == 1 =>
        {
            compile_single_aggregate(func, &args[0], tbl, scope, overrides, depth)
        }
        _ => SlotExpr::Call {
            func,
            args: args
                .iter()
                .map(|a| compile_expr(a, tbl, scope, overrides, depth + 1))
                .collect(),
        },
    }
}

fn compile_single_aggregate<'s>(
    func: FuncName,
    arg: &'s Expr,
    tbl: &CompileTables<'_>,
    scope: &TargetScope<'s>,
    overrides: &BTreeMap<String, String>,
    depth: usize,
) -> SlotExpr {
    let multi_used = collect_multi_aliases(arg, scope.multi_entities, overrides);
    if multi_used.len() > 1 {
        return SlotExpr::Error {
            kind: SlotErrKind::Parse,
            msg: format!(
                "{func:?} cannot mix multiple 1-N aliases in one expression: {multi_used:?}"
            ),
        };
    }
    if let Some(alias) = multi_used.into_iter().next() {
        let entities = &scope.multi_entities[alias];
        if func == FuncName::Count && matches!(arg, Expr::EntityRef(a) if a == alias) {
            return SlotExpr::Number(entities.len() as f64);
        }
        if entities.is_empty() {
            return match func {
                FuncName::Sum | FuncName::Count => SlotExpr::Number(0.0),
                _ => SlotExpr::Error {
                    kind: SlotErrKind::Parse,
                    msg: format!("{func:?} over empty multi-edge binding '{alias}'"),
                },
            };
        }
        let mut next_overrides = overrides.clone();
        let mut items = Vec::with_capacity(entities.len());
        for ent in entities {
            next_overrides.insert(alias.to_string(), ent.clone());
            items.push(compile_expr(arg, tbl, scope, &next_overrides, depth + 1));
        }
        return SlotExpr::Aggregate { func, items };
    }
    if func == FuncName::Count {
        if let Expr::EntityRef(alias) = arg {
            if scope.single_entities.contains_key(alias) || overrides.contains_key(alias) {
                return SlotExpr::Number(1.0);
            }
            return SlotExpr::Error {
                kind: SlotErrKind::UnknownEntity,
                msg: format!("count(): unbound entity alias '{alias}'"),
            };
        }
        return SlotExpr::Aggregate {
            func: FuncName::Count,
            items: vec![compile_expr(arg, tbl, scope, overrides, depth + 1)],
        };
    }
    match func {
        FuncName::Sum | FuncName::Avg => compile_expr(arg, tbl, scope, overrides, depth + 1),
        _ => SlotExpr::Error {
            kind: SlotErrKind::Parse,
            msg: format!("wrong argument count for {func:?}"),
        },
    }
}
