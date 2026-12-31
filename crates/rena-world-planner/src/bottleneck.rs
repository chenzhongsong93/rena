//! 向后兼容 `BottleneckCore` 门面（废止 `.take(4)` 截断与跨命名空间 `local_name` 串扰）。

use crate::goals::{
    evaluate_goal, local_name, parse_goal_clauses, resolve_entity_ref_quads, resolve_value_ref,
    split_cmp, GoalClause,
};
use crate::hypergraph_cut::expand_iri_strict;
use rena_world_spi::{
    ActionSchema, BottleneckCore, FlowTemplate, GraphEffect, MechanismBundle, PrefixMap, WorldView,
};
use std::collections::{BTreeMap, BTreeSet};

/// 若 `target_iri` 含命名空间或前缀（`:`），严格按完整展开 IRI 精确比较（零跨命名空间串扰）；
/// 仅当 `target_iri` 是调用方显式省略前缀的裸本地名时，才兼容匹配旧单域本地名。
fn prop_matches_target(prefixes: &PrefixMap, candidate: &str, target_iri: &str) -> bool {
    let cand_full = expand_iri_strict(prefixes, candidate);
    if target_iri.contains(':') {
        cand_full == target_iri
    } else {
        cand_full == target_iri || local_name(&cand_full) == target_iri
    }
}

/// 静态结构不可达分析（全 IRI 精度，彻底废止跨命名空间 `local_name` 串扰）。
pub fn check_static_unreachability(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
    goal_expr: &str,
) -> Option<BottleneckCore> {
    if let Ok((true, _)) = evaluate_goal(view, goal_expr) {
        return None;
    }
    let Ok(clauses) = parse_goal_clauses(goal_expr) else {
        return None;
    };
    let prefixes = view.prefixes();
    let mut visited_props = BTreeSet::new();
    let mut blocked = Vec::new();
    let mut reasons = Vec::new();

    for clause in clauses {
        if let GoalClause::NumericCmp {
            entity,
            prop,
            op,
            target,
        } = clause
        {
            if op == ">=" || op == ">" {
                let ent_iri = expand_iri_strict(prefixes, &entity);
                let prop_iri = expand_iri_strict(prefixes, &prop);
                trace_positive_requirement(
                    view,
                    bundle,
                    Some(&ent_iri),
                    &prop_iri,
                    target,
                    &mut visited_props,
                    &mut blocked,
                    &mut reasons,
                );
            }
        }
    }

    if blocked.is_empty() {
        return None;
    }
    blocked.sort();
    blocked.dedup();
    reasons.sort();
    reasons.dedup();
    Some(BottleneckCore {
        reason: reasons.join("; "),
        blocked_rules: blocked,
    })
}

#[allow(clippy::too_many_arguments)]
fn trace_positive_requirement(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
    target_entity: Option<&str>,
    prop_iri: &str,
    required_min: f64,
    visited: &mut BTreeSet<String>,
    blocked: &mut Vec<String>,
    reasons: &mut Vec<String>,
) {
    let visit_key = format!("{}|{prop_iri}", target_entity.unwrap_or("*"));
    if !visited.insert(visit_key) {
        return;
    }
    let prefixes = view.prefixes();
    let quads = view.state_quads();
    for q in &quads {
        let ent_ok = match target_entity {
            None => true,
            Some(ent) => {
                matches!(&q.s, rena_rdf::term::Term::NamedNode(sn) if expand_iri_strict(prefixes, &sn.0) == ent)
            }
        };
        if ent_ok && prop_matches_target(prefixes, &q.p.0, prop_iri) {
            if let rena_rdf::term::Term::Literal(lit) = &q.o {
                if lit
                    .lexical
                    .parse::<f64>()
                    .is_ok_and(|v| v >= required_min - 1e-9)
                {
                    return;
                }
            }
        }
    }

    let producing_flows: Vec<&FlowTemplate> = bundle
        .flow_templates
        .iter()
        .filter(|f| {
            f.inflow
                .as_ref()
                .is_some_and(|inf| prop_matches_target(prefixes, &inf.stock, prop_iri))
        })
        .collect();
    let producing_actions: Vec<&ActionSchema> = bundle
        .action_schemas
        .iter()
        .filter(|a| schema_raises_prop(prefixes, a, prop_iri))
        .collect();

    if producing_flows.is_empty() && producing_actions.is_empty() {
        blocked.push(format!("immutable_requirement:{prop_iri}>={required_min}"));
        reasons.push(format!(
            "required property '{prop_iri} >= {required_min}' is false initially and has no enabling action or inflow"
        ));
        return;
    }

    let mut candidate_schemas: Vec<&ActionSchema> = producing_actions;
    for flow in producing_flows {
        for act in &bundle.action_schemas {
            if !candidate_schemas.iter().any(|x| x.id == act.id)
                && schema_unlocks_flow(prefixes, act, flow)
            {
                candidate_schemas.push(act);
            }
        }
    }
    if candidate_schemas.is_empty() {
        return;
    }

    let mut schema_blocks = Vec::new();
    for schema in &candidate_schemas {
        if let Some(reason) = diagnose_permanently_blocked_schema(view, bundle, schema, visited) {
            schema_blocks.push(reason);
        } else {
            return;
        }
    }
    if schema_blocks.len() == candidate_schemas.len() && !schema_blocks.is_empty() {
        for (rule_id, msg) in schema_blocks {
            blocked.push(rule_id);
            reasons.push(msg);
        }
    }
}

fn schema_raises_prop(prefixes: &PrefixMap, schema: &ActionSchema, prop_iri: &str) -> bool {
    schema.effects.iter().any(|eff| match eff {
        GraphEffect::SetScalar { stock, value, .. } => {
            prop_matches_target(prefixes, stock, prop_iri) && *value > 0.0
        }
        GraphEffect::JumpStock { stock, delta, .. } => {
            prop_matches_target(prefixes, stock, prop_iri) && delta.is_none_or(|d| d > 0.0)
        }
        _ => false,
    })
}

fn contains_word_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b':' || b == b'-';
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(token) {
        let start = from + rel;
        let end = start + token.len();
        let left_ok = start == 0 || !is_ident(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = start + token.len();
    }
    false
}

fn schema_unlocks_flow(prefixes: &PrefixMap, schema: &ActionSchema, flow: &FlowTemplate) -> bool {
    schema.effects.iter().any(|eff| match eff {
        GraphEffect::SetScalar { stock, value, .. } => {
            let s_iri = expand_iri_strict(prefixes, stock);
            *value > 0.0
                && (flow.rate_expression.contains(&s_iri)
                    || contains_word_token(&flow.rate_expression, stock.as_str())
                    || (!stock.contains(':')
                        && contains_word_token(&flow.rate_expression, local_name(&s_iri))))
        }
        _ => false,
    })
}

fn diagnose_permanently_blocked_schema(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
    schema: &ActionSchema,
    visited: &mut BTreeSet<String>,
) -> Option<(String, String)> {
    let prefixes = view.prefixes();
    for pre in &schema.preconditions {
        let trimmed = pre.trim();
        if let Some((lhs, op, rhs)) = split_cmp(trimmed) {
            if !lhs.contains('+')
                && !lhs.contains('-')
                && !lhs.contains('*')
                && (op == ">=" || op == ">")
            {
                if let (Some((raw_ent, prop)), Ok(target)) =
                    (lhs.trim().split_once('.'), rhs.trim().parse::<f64>())
                {
                    let ent_trimmed = raw_ent.trim();
                    let is_param = ent_trimmed.starts_with('?')
                        || schema.parameters.iter().any(|p| p.name == ent_trimmed);
                    let sub_ent = if is_param {
                        None
                    } else {
                        Some(expand_iri_strict(prefixes, ent_trimmed))
                    };
                    let prop_iri = expand_iri_strict(prefixes, prop.trim());
                    let mut sub_blocked = Vec::new();
                    let mut sub_reasons = Vec::new();
                    trace_positive_requirement(
                        view,
                        bundle,
                        sub_ent.as_deref(),
                        &prop_iri,
                        target,
                        visited,
                        &mut sub_blocked,
                        &mut sub_reasons,
                    );
                    if !sub_blocked.is_empty() {
                        return Some((
                            format!("{}->{sub}", schema.id, sub = sub_blocked.join(",")),
                            sub_reasons.join("; "),
                        ));
                    }
                }
            }
        }
    }
    None
}

/// 汇总前沿耗尽瓶颈（废止 `.take(4)` 硬截断，保留完整排序守卫列表）。
pub fn summarize_frontier_bottleneck(
    goal_expr: &str,
    best_deficit: f64,
    blocked_guard_counts: &BTreeMap<String, usize>,
    min_stocks: &BTreeMap<String, f64>,
) -> BottleneckCore {
    summarize_world_bottleneck(
        None,
        None,
        goal_expr,
        best_deficit,
        blocked_guard_counts,
        min_stocks,
    )
}

/// 结合守卫频次与实时世界拓扑汇总瓶颈核（零 `.take(4)` 截断、全 IRI 精确匹配）。
pub fn summarize_world_bottleneck(
    view: Option<&dyn WorldView>,
    bundle: Option<&MechanismBundle>,
    goal_expr: &str,
    best_deficit: f64,
    blocked_guard_counts: &BTreeMap<String, usize>,
    min_stocks: &BTreeMap<String, f64>,
) -> BottleneckCore {
    let mut ranked: Vec<(&String, &usize)> = blocked_guard_counts.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));

    let mut blocked_rules: Vec<String> = ranked.into_iter().map(|(k, _)| k.clone()).collect();
    let mut extra_notes = Vec::new();
    if let (Some(v), Some(b)) = (view, bundle) {
        diagnose_symbolic_frontier_bottleneck(
            v,
            b,
            goal_expr,
            &mut blocked_rules,
            &mut extra_notes,
        );
    }

    let highlights: Vec<String> = min_stocks
        .iter()
        .map(|(k, v)| format!("{k}_min={v:.3}"))
        .collect();
    let mut detail_parts = Vec::new();
    if !highlights.is_empty() {
        detail_parts.push(highlights.join(", "));
    }
    if !extra_notes.is_empty() {
        detail_parts.push(extra_notes.join("; "));
    }
    let detail_str = detail_parts.join("; ");
    BottleneckCore {
        reason: format!(
            "goal '{goal_expr}' reached no feasible witness within horizon (closest deficit={best_deficit:.4}; {detail_str})"
        ),
        blocked_rules,
    }
}

fn diagnose_symbolic_frontier_bottleneck(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
    goal_expr: &str,
    blocked_rules: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    let Ok(clauses) = parse_goal_clauses(goal_expr) else {
        return;
    };
    let prefixes = view.prefixes();
    let quads = view.state_quads();
    for clause in clauses {
        match clause {
            GoalClause::EpistemicCmp { actor, claim, .. } => {
                let actor_iri = resolve_entity_ref_quads(prefixes, &quads, &actor);
                let claim_iri = resolve_value_ref(prefixes, &actor_iri, &claim);
                if view.cognition_for(&actor_iri).is_empty() {
                    let c_name = prefixes.compact(&claim_iri);
                    blocked_rules.push(format!("epistemic_unreachable:{c_name}"));
                    notes.push(format!(
                        "claim '{c_name}' has no accessible epistemic support for actor"
                    ));
                }
            }
            GoalClause::SymbolCmp { prop, .. } => {
                let prop_iri = expand_iri_strict(prefixes, &prop);
                let mut found_guard = false;
                for schema in &bundle.action_schemas {
                    let touches_prop = schema.effects.iter().any(|eff| match eff {
                        GraphEffect::SetProperty { predicate, .. } => {
                            prop_matches_target(prefixes, predicate, &prop_iri)
                        }
                        _ => false,
                    });
                    if touches_prop {
                        for pre in &schema.preconditions {
                            blocked_rules.push(format!(
                                "symbolic_guard:{}:{}",
                                schema.id,
                                pre.trim()
                            ));
                            found_guard = true;
                        }
                    }
                }
                if !found_guard && blocked_rules.is_empty() {
                    blocked_rules.push(format!("symbolic_unreachable:{prop_iri}"));
                }
                notes.push(format!(
                    "symbolic goal property '{prop_iri}' had no reachable transition sequence"
                ));
            }
            GoalClause::NumericCmp { .. } => {}
        }
    }
    let mut deduped = Vec::with_capacity(blocked_rules.len());
    for r in blocked_rules.drain(..) {
        if !deduped.contains(&r) {
            deduped.push(r);
        }
    }
    *blocked_rules = deduped;
}
