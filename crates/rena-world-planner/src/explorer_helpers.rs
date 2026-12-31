//! 面向 `rena-explorer/1` 的全 IRI 目标求值、不变式上下文构建与规范化 DTO 转换（`0 HashMap/HashSet`）。

pub use crate::explorer_dto::{
    candidate_to_atom, parse_bound_number_bp, parse_rigidity, to_cut_atom_dto,
};
pub use crate::explorer_oracle::{auto_extract_active_candidates, SemanticConstraintOracle};
use crate::hypergraph_cut::expand_iri_strict;
use crate::unsat_diagnosis::{FlowEdgeSpec, InvariantCheckContext, ScheduledInflowEvent};
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    GraphEffect, MechanismBundle, PrefixMap, SYS_DELAY_LEVEL_PROP, SYS_DELAY_PREFIX,
};
use std::collections::{BTreeMap, BTreeSet};

const MICROS_SCALE: f64 = 1_000_000.0;
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const SH_NODE_SHAPE: &str = "http://www.w3.org/ns/shacl#NodeShape";
const SH_TARGET_NODE: &str = "http://www.w3.org/ns/shacl#targetNode";
const SH_PROPERTY: &str = "http://www.w3.org/ns/shacl#property";
const SH_PATH: &str = "http://www.w3.org/ns/shacl#path";
const SH_MIN_INCLUSIVE: &str = "http://www.w3.org/ns/shacl#minInclusive";

/// 单个目标子句的结构化展开表示（供 Oracle 与超图共用，零 `local_name` 串扰）。
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedGoalTarget {
    Numeric {
        entity_iri: String,
        predicate_iri: String,
        op: String,
        target: f64,
        target_micros: i128,
        initial_micros: Option<i128>,
        satisfied: bool,
        deficit_micros: i128,
    },
    Symbol {
        entity_iri: String,
        predicate_iri: String,
        negated: bool,
        expected: String,
        satisfied: bool,
    },
}

/// 全 IRI 合取目标求值汇总。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GoalEvalSummary {
    pub satisfied: bool,
    pub clauses: Vec<ParsedGoalTarget>,
    pub lower_bounds_micros: BTreeMap<(String, String), i128>,
    pub required_positives: BTreeSet<(Option<String>, String)>,
    pub required_negatives: BTreeSet<(Option<String>, String)>,
    pub goal_entities: BTreeSet<String>,
}

/// 构建不变式上下文时的补充持久化输入（由 `rena-lo-evolve` 从 `LoRef` 快照与 Epoch 提取）。
#[derive(Debug, Clone, Default)]
pub struct SnapshotInvariantExtras<'a> {
    pub epoch_quads: &'a [Quad],
    pub scheduled_inflows: Vec<ScheduledInflowEvent>,
    pub scheduled_property_sets: Vec<(String, String, String)>,
    pub srl_head_predicates: BTreeSet<String>,
}

fn parse_f64_term(term: &Term) -> Option<f64> {
    match term {
        Term::Literal(l) => l
            .lexical
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite()),
        _ => None,
    }
}

fn term_value_string(term: &Term) -> Option<String> {
    match term {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::Literal(l) => Some(l.lexical.clone()),
        _ => None,
    }
}

fn split_entity_and_prop(lhs: &str) -> Option<(String, String)> {
    for marker in [".https://", ".http://", ".urn:"] {
        if let Some(idx) = lhs.find(marker) {
            let ent = lhs[..idx].trim().to_string();
            let prop = lhs[idx + 1..].trim().to_string();
            return Some((ent, prop));
        }
    }
    let (ent, prop) = lhs.rsplit_once('.')?;
    Some((ent.trim().to_string(), prop.trim().to_string()))
}

/// 解析目标子句（同时支持数值与符号比较、完整 IRI 与前缀名）。
pub fn split_goal_entity_prop_op(clause: &str) -> Option<(String, String, String, f64)> {
    let ops = [">=", "<=", "==", "!=", ">", "<"];
    let mut best: Option<(usize, &str)> = None;
    for op in ops {
        if let Some(pos) = clause.find(op) {
            if best.is_none_or(|(bp, _)| pos < bp) {
                best = Some((pos, op));
            }
        }
    }
    let (pos, op) = best?;
    let lhs = clause[..pos].trim();
    let rhs = clause[pos + op.len()..].trim().parse::<f64>().ok()?;
    if !rhs.is_finite() {
        return None;
    }
    let (ent, prop) = split_entity_and_prop(lhs)?;
    Some((ent, prop, op.to_string(), rhs))
}

fn split_clause_raw(clause: &str) -> Option<(String, String, String, String)> {
    let ops = [">=", "<=", "==", "!=", ">", "<"];
    let mut best: Option<(usize, &str)> = None;
    for op in ops {
        if let Some(pos) = clause.find(op) {
            if best.is_none_or(|(bp, _)| pos < bp) {
                best = Some((pos, op));
            }
        }
    }
    let (pos, op) = best?;
    let lhs = clause[..pos].trim();
    let rhs = clause[pos + op.len()..].trim();
    if rhs.is_empty() {
        return None;
    }
    let (ent, prop) = split_entity_and_prop(lhs)?;
    if ent.is_empty() || prop.is_empty() {
        return None;
    }
    Some((ent, prop, op.to_string(), rhs.to_string()))
}

/// 统一全 IRI 目标求值器（数值 + 符号，支持前缀展开，下界侧严格扣除 `1e-9` 容差并向下取整）。
pub fn eval_goal_on_quads(
    prefixes: &PrefixMap,
    quads: &[Quad],
    goal_expr: &str,
) -> Result<GoalEvalSummary, String> {
    let parts: Vec<&str> = goal_expr
        .split("&&")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("goal_expr must be non-empty".into());
    }
    let mut summary = GoalEvalSummary {
        satisfied: true,
        ..Default::default()
    };
    for part in parts {
        let Some((raw_ent, raw_prop, op, raw_rhs)) = split_clause_raw(part) else {
            return Err(format!("invalid goal clause: '{part}'"));
        };
        let ent = expand_iri_strict(prefixes, &raw_ent);
        let prop = expand_iri_strict(prefixes, &raw_prop);
        summary.goal_entities.insert(ent.clone());

        if let Ok(target) = raw_rhs.parse::<f64>().and_then(|v| {
            if v.is_finite() {
                Ok(v)
            } else {
                Err(raw_rhs.parse::<f64>().unwrap_err())
            }
        }) {
            if matches!(op.as_str(), ">=") {
                let lb = ((target - 1e-9) * MICROS_SCALE).floor() as i128;
                summary
                    .lower_bounds_micros
                    .insert((ent.clone(), prop.clone()), lb);
            } else if op == ">" {
                let lb = (target * MICROS_SCALE).floor() as i128;
                summary
                    .lower_bounds_micros
                    .insert((ent.clone(), prop.clone()), lb);
            }
            let val = quads.iter().rev().find_map(|q| {
                if matches!(&q.s, Term::NamedNode(sn) if sn.0 == ent) && q.p.0 == prop {
                    parse_f64_term(&q.o)
                } else {
                    None
                }
            });
            let sat = val.is_some_and(|v| match op.as_str() {
                ">=" => v >= target - 1e-9,
                "<=" => v <= target + 1e-9,
                ">" => v > target,
                "<" => v < target,
                "==" => (v - target).abs() <= 1e-9,
                "!=" => (v - target).abs() > 1e-9,
                _ => false,
            });
            let target_micros = (target * MICROS_SCALE).round() as i128;
            let initial_micros = val.map(|v| (v * MICROS_SCALE).round() as i128);
            let deficit_micros = match (op.as_str(), initial_micros) {
                (">=" | ">", Some(iv)) => (target_micros - iv).max(0),
                ("<=" | "<", Some(iv)) => (iv - target_micros).max(0),
                _ if !sat => target_micros.abs().max(1),
                _ => 0,
            };
            summary.satisfied &= sat;
            summary.clauses.push(ParsedGoalTarget::Numeric {
                entity_iri: ent,
                predicate_iri: prop,
                op,
                target,
                target_micros,
                initial_micros,
                satisfied: sat,
                deficit_micros,
            });
        } else if matches!(op.as_str(), "==" | "!=") {
            let negated = op == "!=";
            let stripped = raw_rhs.trim_matches('"').trim_matches('\'');
            let expected = expand_iri_strict(prefixes, stripped);
            if negated {
                summary
                    .required_negatives
                    .insert((Some(ent.clone()), prop.clone()));
            } else {
                summary
                    .required_positives
                    .insert((Some(ent.clone()), prop.clone()));
            }
            let cur = quads.iter().rev().find_map(|q| {
                if matches!(&q.s, Term::NamedNode(sn) if sn.0 == ent) && q.p.0 == prop {
                    term_value_string(&q.o)
                } else {
                    None
                }
            });
            let sat = cur.is_some_and(|v| {
                let eq = v == expected || v == stripped;
                if negated {
                    !eq
                } else {
                    eq
                }
            });
            summary.satisfied &= sat;
            summary.clauses.push(ParsedGoalTarget::Symbol {
                entity_iri: ent,
                predicate_iri: prop,
                negated,
                expected,
                satisfied: sat,
            });
        } else {
            return Err(format!(
                "unsupported non-numeric operator '{op}' in '{part}'"
            ));
        }
    }
    Ok(summary)
}

/// 向后兼容薄包装：按默认空前缀表求值目标。
pub fn eval_numeric_goal_on_quads(
    quads: &[Quad],
    goal_expr: &str,
) -> (bool, BTreeMap<(String, String), i128>, BTreeSet<String>) {
    match eval_goal_on_quads(&PrefixMap::default(), quads, goal_expr) {
        Ok(s) => (s.satisfied, s.lower_bounds_micros, s.goal_entities),
        Err(_) => (false, BTreeMap::new(), BTreeSet::new()),
    }
}

fn expand_effect_iris(prefixes: &PrefixMap, eff: &GraphEffect) -> GraphEffect {
    match eff {
        GraphEffect::SetProperty {
            target,
            predicate,
            value,
        } => GraphEffect::SetProperty {
            target: if target.starts_with('?') {
                target.clone()
            } else {
                expand_iri_strict(prefixes, target)
            },
            predicate: expand_iri_strict(prefixes, predicate),
            value: expand_iri_strict(prefixes, value),
        },
        GraphEffect::SetScalar {
            target,
            stock,
            value,
        } => GraphEffect::SetScalar {
            target: if target.starts_with('?') {
                target.clone()
            } else {
                expand_iri_strict(prefixes, target)
            },
            stock: expand_iri_strict(prefixes, stock),
            value: *value,
        },
        GraphEffect::JumpStock {
            target,
            stock,
            delta,
            delta_param,
            delta_factor,
        } => GraphEffect::JumpStock {
            target: if target.starts_with('?') {
                target.clone()
            } else {
                expand_iri_strict(prefixes, target)
            },
            stock: expand_iri_strict(prefixes, stock),
            delta: *delta,
            delta_param: delta_param.clone(),
            delta_factor: *delta_factor,
        },
        other => other.clone(),
    }
}

fn extract_shacl_min_bounds(epoch_quads: &[Quad], out: &mut BTreeMap<(String, String), i128>) {
    let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut prop_nodes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    let mut mins: BTreeMap<String, i128> = BTreeMap::new();
    let mut shapes = BTreeSet::new();
    let node_key = |t: &Term| match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::BlankNode(b) => Some(format!("_:{b}")),
        _ => None,
    };
    for q in epoch_quads {
        let Some(sk) = node_key(&q.s) else { continue };
        match q.p.0.as_str() {
            RDF_TYPE if matches!(&q.o, Term::NamedNode(on) if on.0 == SH_NODE_SHAPE) => {
                shapes.insert(sk);
            }
            SH_TARGET_NODE => {
                if let Term::NamedNode(on) = &q.o {
                    targets.entry(sk).or_default().push(on.0.clone());
                }
            }
            SH_PROPERTY => {
                if let Some(ok) = node_key(&q.o) {
                    prop_nodes.entry(sk).or_default().push(ok);
                }
            }
            SH_PATH => {
                if let Term::NamedNode(on) = &q.o {
                    paths.insert(sk, on.0.clone());
                }
            }
            SH_MIN_INCLUSIVE => {
                if let Some(v) = parse_f64_term(&q.o) {
                    mins.insert(sk, (v * MICROS_SCALE).ceil() as i128);
                }
            }
            _ => {}
        }
    }
    for sh in shapes {
        let Some(ts) = targets.get(&sh) else { continue };
        let Some(ps) = prop_nodes.get(&sh) else {
            continue;
        };
        for pn in ps {
            if let (Some(path), Some(&lb)) = (paths.get(pn), mins.get(pn)) {
                for t in ts {
                    out.entry((t.clone(), path.clone()))
                        .and_modify(|cur| *cur = (*cur).max(lb))
                        .or_insert(lb);
                }
            }
        }
    }
}

/// 基于可见快照、机制包、已持久化定时事件、在途延迟流与 SRL/SHACL 约束构建真实不变式上下文。
pub fn build_invariant_ctx_from_snapshot(
    prefixes: &PrefixMap,
    quads: &[Quad],
    bundle: Option<&MechanismBundle>,
    goal_expr: &str,
    extras: SnapshotInvariantExtras<'_>,
) -> InvariantCheckContext {
    let mut initial_stocks = BTreeMap::new();
    let mut initial_preds = BTreeSet::new();
    let mut entities_by_type: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in quads {
        if let Term::NamedNode(sn) = &q.s {
            initial_preds.insert((Some(sn.0.clone()), q.p.0.clone()));
            initial_preds.insert((None, q.p.0.clone()));
            if q.p.0 == RDF_TYPE {
                if let Term::NamedNode(on) = &q.o {
                    entities_by_type
                        .entry(on.0.clone())
                        .or_default()
                        .insert(sn.0.clone());
                }
            }
            if let Some(v) = parse_f64_term(&q.o) {
                initial_stocks.insert(
                    (sn.0.clone(), q.p.0.clone()),
                    (v * MICROS_SCALE).ceil() as i128,
                );
            }
        }
    }
    let summary = eval_goal_on_quads(prefixes, quads, goal_expr).unwrap_or_default();
    let mut hard_lbs = BTreeMap::new();
    extract_shacl_min_bounds(extras.epoch_quads, &mut hard_lbs);

    let mut scheduled_inflows = extras.scheduled_inflows;
    let mut action_schemas = Vec::new();
    let mut threshold_rules = Vec::new();
    let mut flow_edges = Vec::new();

    if let Some(b) = bundle {
        for s in &b.action_schemas {
            let mut ex = s.clone();
            ex.effects = s
                .effects
                .iter()
                .map(|e| expand_effect_iris(prefixes, e))
                .collect();
            action_schemas.push(ex);
        }
        for r in &b.threshold_rules {
            let mut er = r.clone();
            er.graph_effects = r
                .graph_effects
                .iter()
                .map(|e| expand_effect_iris(prefixes, e))
                .collect();
            threshold_rules.push(er);
        }
        for f in &b.flow_templates {
            let max_rate_micros = match f.rate_expression.trim().parse::<f64>() {
                Ok(v) if v.is_finite() => (v.max(0.0) * MICROS_SCALE).ceil() as i128,
                _ => 1_000_000,
            };
            flow_edges.push(FlowEdgeSpec {
                flow_id: f.id.clone(),
                source: f.outflow.as_ref().map(|o| {
                    (
                        expand_iri_strict(prefixes, &o.target),
                        expand_iri_strict(prefixes, &o.stock),
                    )
                }),
                target: f.inflow.as_ref().map(|i| {
                    (
                        expand_iri_strict(prefixes, &i.target),
                        expand_iri_strict(prefixes, &i.stock),
                    )
                }),
                max_rate_micros,
            });
        }
        for bd in &b.stock_boundaries {
            if let Some(min_v) = bd.min.filter(|v| v.is_finite()) {
                let et = expand_iri_strict(prefixes, &bd.entity_type);
                let stock_iri = expand_iri_strict(prefixes, &bd.stock);
                let lb = (min_v * MICROS_SCALE).ceil() as i128;
                if let Some(ents) = entities_by_type.get(&et) {
                    for ent in ents {
                        hard_lbs
                            .entry((ent.clone(), stock_iri.clone()))
                            .and_modify(|cur| *cur = (*cur).max(lb))
                            .or_insert(lb);
                    }
                }
            }
        }
        // 将快照中在途 delay1..6 管线存量按消费该延迟链的下游 flow inflow 纳入 (I2) 校验。
        for q in quads {
            if let Term::NamedNode(sn) = &q.s {
                if sn.0.starts_with(SYS_DELAY_PREFIX) && q.p.0 == SYS_DELAY_LEVEL_PROP {
                    if let Some(lvl) = parse_f64_term(&q.o).filter(|&v| v > 0.0) {
                        for dc in &b.delay_chains {
                            if sn.0.contains(&dc.id) {
                                for fl in &b.flow_templates {
                                    if fl.rate_expression.contains(&dc.id) {
                                        if let Some(ref inf) = fl.inflow {
                                            scheduled_inflows.push(ScheduledInflowEvent {
                                                event_id: format!("delay_pipeline:{}", sn.0),
                                                entity_iri: expand_iri_strict(
                                                    prefixes,
                                                    &inf.target,
                                                ),
                                                predicate_iri: expand_iri_strict(
                                                    prefixes, &inf.stock,
                                                ),
                                                delta_micros: (lvl * MICROS_SCALE).ceil() as i128,
                                                cancelled: false,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    InvariantCheckContext {
        initial_stocks_micros: initial_stocks,
        goal_lower_bounds_micros: summary.lower_bounds_micros,
        hard_stock_lower_bounds_micros: hard_lbs,
        action_schemas,
        threshold_rules,
        scheduled_inflows,
        scheduled_property_sets: extras.scheduled_property_sets,
        srl_head_predicates: extras.srl_head_predicates,
        flow_edges,
        initial_predicates: initial_preds,
        goal_required_positives: summary.required_positives,
        goal_required_negatives: summary.required_negatives,
        ..Default::default()
    }
}
