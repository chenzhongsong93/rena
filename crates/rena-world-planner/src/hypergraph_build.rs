//! 全 IRI 精度、实体/极性感知、有界多跳后向展开的 AND-OR 证明超图构建器（`0 HashMap/HashSet`）。

use crate::explorer_helpers::{eval_goal_on_quads, ParsedGoalTarget};
use crate::goals::{parse_goal_clauses, GoalClause};
use crate::hypergraph_cut::{
    expand_iri_strict, AndEdge, AndOrHypergraph, BottleneckAtomKey, OrNode, RigidityTier,
};
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    ActionSchema, FlowTemplate, GraphEffect, MechanismBundle, PrefixMap, WorldView,
};
use std::collections::BTreeSet;

const MAX_EXPAND_DEPTH: usize = 3;
const MAX_BUILD_NODES: usize = 1_024;

#[derive(Clone)]
enum ClauseNeed {
    Numeric {
        entity: Option<String>,
        prop: String,
        op: String,
        target: f64,
    },
    Symbol {
        entity: Option<String>,
        prop: String,
        negated: bool,
        expected: String,
    },
    Epistemic {
        actor: String,
        claim: String,
    },
}

/// 从 `WorldView`、`MechanismBundle` 与目标表达式构建实体/极性精确的多跳 AND-OR 阻塞超图。
pub fn build_world_hypergraph(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
    goal_expr: &str,
) -> Option<(AndOrHypergraph, u32)> {
    let prefixes = view.prefixes();
    let quads = view.state_quads();
    let needs = parse_needs(prefixes, &quads, goal_expr)?;
    let mut hg = AndOrHypergraph::default();
    let mut clause_ors = Vec::new();

    for (idx, need) in needs.into_iter().enumerate() {
        let mut visiting = BTreeSet::new();
        let node = expand_clause_or(
            &mut hg,
            prefixes,
            &quads,
            bundle,
            &need,
            &format!("goal:{idx}"),
            0,
            &mut visiting,
        );
        clause_ors.push(node);
    }

    let root_edge = hg.add_and_edge(AndEdge {
        label: "goal_conjunction".into(),
        prerequisites: clause_ors,
        own_guards: Vec::new(),
    });
    let root_or = hg.add_or_node(OrNode {
        label: "goal_root".into(),
        initially_satisfied: false,
        leaf_atom: None,
        incoming_edges: vec![root_edge],
    });
    Some((hg, root_or))
}

fn parse_needs(prefixes: &PrefixMap, quads: &[Quad], expr: &str) -> Option<Vec<ClauseNeed>> {
    if let Ok(summary) = eval_goal_on_quads(prefixes, quads, expr) {
        return Some(
            summary
                .clauses
                .into_iter()
                .map(|c| match c {
                    ParsedGoalTarget::Numeric {
                        entity_iri,
                        predicate_iri,
                        op,
                        target,
                        ..
                    } => ClauseNeed::Numeric {
                        entity: Some(entity_iri),
                        prop: predicate_iri,
                        op,
                        target,
                    },
                    ParsedGoalTarget::Symbol {
                        entity_iri,
                        predicate_iri,
                        negated,
                        expected,
                        ..
                    } => ClauseNeed::Symbol {
                        entity: Some(entity_iri),
                        prop: predicate_iri,
                        negated,
                        expected,
                    },
                })
                .collect(),
        );
    }
    let clauses = parse_goal_clauses(expr).ok()?;
    Some(
        clauses
            .into_iter()
            .map(|cl| clause_to_need(prefixes, cl))
            .collect(),
    )
}

fn clause_to_need(prefixes: &PrefixMap, clause: GoalClause) -> ClauseNeed {
    match clause {
        GoalClause::NumericCmp {
            entity,
            prop,
            op,
            target,
        } => ClauseNeed::Numeric {
            entity: Some(expand_iri_strict(prefixes, &entity)),
            prop: expand_iri_strict(prefixes, &prop),
            op,
            target,
        },
        GoalClause::SymbolCmp {
            entity,
            prop,
            negated,
            expected,
        } => ClauseNeed::Symbol {
            entity: Some(expand_iri_strict(prefixes, &entity)),
            prop: expand_iri_strict(prefixes, &prop),
            negated,
            expected: expand_iri_strict(prefixes, &expected),
        },
        GoalClause::EpistemicCmp { actor, claim, .. } => ClauseNeed::Epistemic {
            actor: expand_iri_strict(prefixes, &actor),
            claim: expand_iri_strict(prefixes, &claim),
        },
    }
}

fn need_key(need: &ClauseNeed) -> String {
    match need {
        ClauseNeed::Numeric {
            entity,
            prop,
            op,
            target,
        } => format!(
            "N|{}|{prop}|{op}|{target:.6}",
            entity.as_deref().unwrap_or("*")
        ),
        ClauseNeed::Symbol {
            entity,
            prop,
            negated,
            expected,
        } => format!(
            "S|{}|{prop}|{}|{expected}",
            entity.as_deref().unwrap_or("*"),
            if *negated { "!=" } else { "==" }
        ),
        ClauseNeed::Epistemic { actor, claim } => format!("E|{actor}|{claim}"),
    }
}

fn need_satisfied(quads: &[Quad], need: &ClauseNeed) -> bool {
    match need {
        ClauseNeed::Numeric {
            entity: Some(ei),
            prop,
            op,
            target,
        } => check_quad_scalar(quads, ei, prop, op, *target),
        ClauseNeed::Symbol {
            entity: Some(ei),
            prop,
            negated,
            expected,
        } => check_quad_symbol(quads, ei, prop, *negated, expected),
        _ => false,
    }
}

fn need_atom(need: &ClauseNeed, clause_id: &str) -> BottleneckAtomKey {
    match need {
        ClauseNeed::Numeric {
            entity,
            prop,
            op,
            target,
        } => BottleneckAtomKey::GoalClause {
            clause_id: clause_id.to_string(),
            entity_iri: entity.clone(),
            predicate_iri: prop.clone(),
            operator: op.clone(),
            target_lexical: target.to_string(),
        },
        ClauseNeed::Symbol {
            entity,
            prop,
            negated,
            expected,
        } => BottleneckAtomKey::GoalClause {
            clause_id: clause_id.to_string(),
            entity_iri: entity.clone(),
            predicate_iri: prop.clone(),
            operator: if *negated { "!=" } else { "==" }.into(),
            target_lexical: expected.clone(),
        },
        ClauseNeed::Epistemic { actor, claim } => BottleneckAtomKey::GoalClause {
            clause_id: clause_id.to_string(),
            entity_iri: Some(actor.clone()),
            predicate_iri: claim.clone(),
            operator: "epistemic".into(),
            target_lexical: String::new(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_clause_or(
    hg: &mut AndOrHypergraph,
    prefixes: &PrefixMap,
    quads: &[Quad],
    bundle: &MechanismBundle,
    need: &ClauseNeed,
    clause_id: &str,
    depth: usize,
    visiting: &mut BTreeSet<String>,
) -> u32 {
    let sat = need_satisfied(quads, need);
    let rigidity = if depth == 0 {
        RigidityTier::RelaxableProxyGoal
    } else {
        RigidityTier::RelaxableTransitionMechanism
    };
    let leaf = hg.intern_atom(need_atom(need, clause_id), rigidity);
    let key = need_key(need);
    if sat
        || depth >= MAX_EXPAND_DEPTH
        || hg.or_nodes.len() >= MAX_BUILD_NODES
        || !visiting.insert(key.clone())
    {
        return hg.add_or_node(OrNode {
            label: format!("clause_or:{clause_id}"),
            initially_satisfied: sat,
            leaf_atom: if sat { None } else { Some(leaf) },
            incoming_edges: Vec::new(),
        });
    }

    let mut incoming = Vec::new();
    for act in &bundle.action_schemas {
        if action_advances_need(prefixes, act, need) {
            let mut prereqs = Vec::new();
            let mut guards = Vec::new();
            for (gi, pre) in act.preconditions.iter().enumerate() {
                let mut expanded_upstream = false;
                if depth + 1 < MAX_EXPAND_DEPTH && hg.or_nodes.len() < MAX_BUILD_NODES {
                    if let Some(sub_needs) = parse_needs(prefixes, quads, pre) {
                        if sub_needs.len() == 1 {
                            let sub_need = sub_needs[0].clone();
                            if has_any_producer(prefixes, bundle, &sub_need) {
                                let sub_or = expand_clause_or(
                                    hg,
                                    prefixes,
                                    quads,
                                    bundle,
                                    &sub_need,
                                    &format!("{}#pre:{gi}", act.id),
                                    depth + 1,
                                    visiting,
                                );
                                prereqs.push(sub_or);
                                expanded_upstream = true;
                            }
                        }
                    }
                }
                if !expanded_upstream {
                    guards.push(hg.intern_atom(
                        BottleneckAtomKey::ActionPreconditionGuard {
                            action_schema_iri: act.id.clone(),
                            guard_index: gi as u32,
                            canonical_expr: pre.trim().to_string(),
                        },
                        RigidityTier::RelaxableTransitionMechanism,
                    ));
                }
            }
            incoming.push(hg.add_and_edge(AndEdge {
                label: act.id.clone(),
                prerequisites: prereqs,
                own_guards: guards,
            }));
        }
    }

    for flow in &bundle.flow_templates {
        if flow_advances_need(prefixes, flow, need) {
            let mut prereqs = Vec::new();
            let mut guards = Vec::new();
            if let Some(ref cond) = flow.active_when {
                if !cond.trim().is_empty() {
                    let mut expanded_upstream = false;
                    if depth + 1 < MAX_EXPAND_DEPTH && hg.or_nodes.len() < MAX_BUILD_NODES {
                        if let Some(sub_needs) = parse_needs(prefixes, quads, cond) {
                            if sub_needs.len() == 1 {
                                let sub_need = sub_needs[0].clone();
                                if has_any_producer(prefixes, bundle, &sub_need) {
                                    prereqs.push(expand_clause_or(
                                        hg,
                                        prefixes,
                                        quads,
                                        bundle,
                                        &sub_need,
                                        &format!("{}#when:0", flow.id),
                                        depth + 1,
                                        visiting,
                                    ));
                                    expanded_upstream = true;
                                }
                            }
                        }
                    }
                    if !expanded_upstream {
                        guards.push(hg.intern_atom(
                            BottleneckAtomKey::ActionPreconditionGuard {
                                action_schema_iri: flow.id.clone(),
                                guard_index: 0,
                                canonical_expr: cond.trim().to_string(),
                            },
                            RigidityTier::RelaxableTransitionMechanism,
                        ));
                    }
                }
            } else {
                guards.push(hg.intern_atom(
                    BottleneckAtomKey::ActionPreconditionGuard {
                        action_schema_iri: flow.id.clone(),
                        guard_index: 0,
                        canonical_expr: flow.rate_expression.clone(),
                    },
                    RigidityTier::RelaxableTransitionMechanism,
                ));
            }
            incoming.push(hg.add_and_edge(AndEdge {
                label: flow.id.clone(),
                prerequisites: prereqs,
                own_guards: guards,
            }));
        }
    }

    visiting.remove(&key);
    hg.add_or_node(OrNode {
        label: format!("clause_or:{clause_id}"),
        initially_satisfied: false,
        leaf_atom: Some(leaf),
        incoming_edges: incoming,
    })
}

fn has_any_producer(prefixes: &PrefixMap, bundle: &MechanismBundle, need: &ClauseNeed) -> bool {
    bundle
        .action_schemas
        .iter()
        .any(|a| action_advances_need(prefixes, a, need))
        || bundle
            .flow_templates
            .iter()
            .any(|f| flow_advances_need(prefixes, f, need))
}

fn entity_compatible(
    prefixes: &PrefixMap,
    eff_target: &str,
    want_entity: Option<&str>,
    param_names: &BTreeSet<&str>,
) -> bool {
    let t = eff_target.trim();
    if t.starts_with('?') || param_names.contains(t) {
        return true;
    }
    match want_entity {
        None => true,
        Some(w) => expand_iri_strict(prefixes, t) == expand_iri_strict(prefixes, w),
    }
}

fn action_advances_need(prefixes: &PrefixMap, act: &ActionSchema, need: &ClauseNeed) -> bool {
    let params: BTreeSet<&str> = act.parameters.iter().map(|p| p.name.as_str()).collect();
    act.effects.iter().any(|eff| match (eff, need) {
        (
            GraphEffect::JumpStock {
                target,
                stock,
                delta,
                delta_param,
                delta_factor,
            },
            ClauseNeed::Numeric {
                entity, prop, op, ..
            },
        ) => {
            if expand_iri_strict(prefixes, stock) != *prop
                || !entity_compatible(prefixes, target, entity.as_deref(), &params)
            {
                return false;
            }
            if delta_param.is_some() {
                return true;
            }
            let eff_d = delta.unwrap_or(0.0) * delta_factor.unwrap_or(1.0);
            match op.as_str() {
                ">=" | ">" => eff_d > 0.0,
                "<=" | "<" => eff_d < 0.0,
                "==" | "!=" => eff_d.abs() > 0.0,
                _ => false,
            }
        }
        (
            GraphEffect::SetScalar {
                target,
                stock,
                value,
            },
            ClauseNeed::Numeric {
                entity,
                prop,
                op,
                target: want_v,
            },
        ) => {
            if expand_iri_strict(prefixes, stock) != *prop
                || !entity_compatible(prefixes, target, entity.as_deref(), &params)
            {
                return false;
            }
            match op.as_str() {
                ">=" => *value >= *want_v - 1e-9,
                ">" => *value > *want_v,
                "<=" => *value <= *want_v + 1e-9,
                "<" => *value < *want_v,
                "==" => (*value - *want_v).abs() <= 1e-9,
                "!=" => (*value - *want_v).abs() > 1e-9,
                _ => false,
            }
        }
        (
            GraphEffect::SetProperty {
                target,
                predicate,
                value,
            },
            ClauseNeed::Symbol {
                entity,
                prop,
                negated,
                expected,
            },
        ) => {
            if expand_iri_strict(prefixes, predicate) != *prop
                || !entity_compatible(prefixes, target, entity.as_deref(), &params)
            {
                return false;
            }
            let eq = expand_iri_strict(prefixes, value) == *expected || value == expected;
            if *negated {
                !eq
            } else {
                eq
            }
        }
        _ => false,
    })
}

fn flow_advances_need(prefixes: &PrefixMap, flow: &FlowTemplate, need: &ClauseNeed) -> bool {
    let ClauseNeed::Numeric {
        entity, prop, op, ..
    } = need
    else {
        return false;
    };
    let mut params = BTreeSet::new();
    if let Some(ref v) = flow.match_spec.var {
        params.insert(v.as_str());
    }
    for k in flow.match_spec.bindings.keys() {
        params.insert(k.as_str());
    }
    let endpoint = match op.as_str() {
        ">=" | ">" => flow.inflow.as_ref(),
        "<=" | "<" => flow.outflow.as_ref(),
        _ => return false,
    };
    endpoint.is_some_and(|ep| {
        expand_iri_strict(prefixes, &ep.stock) == *prop
            && entity_compatible(prefixes, &ep.target, entity.as_deref(), &params)
    })
}

fn check_quad_scalar(quads: &[Quad], ent: &str, pred: &str, op: &str, target: f64) -> bool {
    let latest = quads.iter().rev().find_map(|q| {
        if matches!(&q.s, Term::NamedNode(s) if s.0 == ent) && q.p.0 == pred {
            if let Term::Literal(l) = &q.o {
                return l
                    .lexical
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite());
            }
        }
        None
    });
    latest.is_some_and(|v| match op {
        ">=" => v >= target - 1e-9,
        ">" => v > target,
        "<=" => v <= target + 1e-9,
        "<" => v < target,
        "==" => (v - target).abs() <= 1e-9,
        "!=" => (v - target).abs() > 1e-9,
        _ => false,
    })
}

fn check_quad_symbol(quads: &[Quad], ent: &str, pred: &str, negated: bool, exp: &str) -> bool {
    let latest = quads.iter().rev().find_map(|q| {
        if matches!(&q.s, Term::NamedNode(s) if s.0 == ent) && q.p.0 == pred {
            return match &q.o {
                Term::NamedNode(n) => Some(n.0.clone()),
                Term::Literal(l) => Some(l.lexical.clone()),
                _ => None,
            };
        }
        None
    });
    latest.is_some_and(|val| {
        let eq = val == exp;
        if negated {
            !eq
        } else {
            eq
        }
    })
}
