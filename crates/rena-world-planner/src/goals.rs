pub use crate::effects::double_literal;
use crate::effects::{apply_graph_effect_to_delta, term_iri};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    ActionSchema, CommittedEvent, IntegrationSegment, PrefixMap, SpiError, SpiResult, StockKey,
    Truth4, WorldDelta, WorldView,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Parsed atomic clause inside a conjunction goal expression.
#[derive(Debug, Clone)]
pub enum GoalClause {
    NumericCmp {
        entity: String,
        prop: String,
        op: String,
        target: f64,
    },
    SymbolCmp {
        entity: String,
        prop: String,
        negated: bool,
        expected: String,
    },
    EpistemicCmp {
        actor: String,
        claim: String,
        negated: bool,
        target: Truth4,
    },
}

/// Open-world three-valued satisfaction outcome for a `GoalSpec` evaluation (`T-14`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalTriState {
    Ok,
    Unsupported,
    Contradicts,
}

impl GoalTriState {
    #[inline]
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Contradicts, _) | (_, Self::Contradicts) => Self::Contradicts,
            (Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
            (Self::Ok, Self::Ok) => Self::Ok,
        }
    }
}

/// Evaluates a goal expression (`A && B`) against a `WorldView`, returning `(satisfied, deficit)`.
pub fn evaluate_goal(view: &dyn WorldView, expr: &str) -> SpiResult<(bool, f64)> {
    let (state, deficit) = evaluate_goal_tristate(view, expr)?;
    Ok((state == GoalTriState::Ok, deficit))
}

/// Evaluates a goal expression (`A && B`) against a `WorldView` under open-world three-valued semantics.
pub fn evaluate_goal_tristate(view: &dyn WorldView, expr: &str) -> SpiResult<(GoalTriState, f64)> {
    let quads = view.state_quads();
    evaluate_goal_internal(view.prefixes(), &quads, Some(view), expr)
}

/// Evaluates a goal expression using pre-fetched quads to avoid redundant clones.
pub fn evaluate_goal_with_quads(
    prefixes: &PrefixMap,
    quads: &[Quad],
    expr: &str,
) -> SpiResult<(bool, f64)> {
    let (state, deficit) = evaluate_goal_tristate_with_quads(prefixes, quads, expr)?;
    Ok((state == GoalTriState::Ok, deficit))
}

/// Evaluates a goal expression using pre-fetched quads under open-world three-valued semantics.
pub fn evaluate_goal_tristate_with_quads(
    prefixes: &PrefixMap,
    quads: &[Quad],
    expr: &str,
) -> SpiResult<(GoalTriState, f64)> {
    evaluate_goal_internal(prefixes, quads, None, expr)
}

fn evaluate_goal_internal(
    prefixes: &PrefixMap,
    quads: &[Quad],
    view_opt: Option<&dyn WorldView>,
    expr: &str,
) -> SpiResult<(GoalTriState, f64)> {
    let clauses = parse_goal_clauses(expr)?;
    let mut aggregate = GoalTriState::Ok;
    let mut total_deficit = 0.0;

    for clause in clauses {
        let (clause_state, gap) = match clause {
            GoalClause::NumericCmp {
                entity,
                prop,
                op,
                target,
            } => {
                let ent_iri = resolve_entity_ref_quads(prefixes, quads, &entity);
                match lookup_scalar(prefixes, quads, &ent_iri, &prop) {
                    Some(val) => {
                        let (ok, gap) = match op.as_str() {
                            ">=" => (val >= target - 1e-9, (target - val).max(0.0)),
                            "<=" => (val <= target + 1e-9, (val - target).max(0.0)),
                            ">" => (val > target, (target - val + 1e-6).max(0.0)),
                            "<" => (val < target, (val - target + 1e-6).max(0.0)),
                            "==" => ((val - target).abs() <= 1e-9, (val - target).abs()),
                            "!=" => (
                                (val - target).abs() > 1e-9,
                                if (val - target).abs() <= 1e-9 {
                                    1.0
                                } else {
                                    0.0
                                },
                            ),
                            _ => {
                                return Err(SpiError::ParseError(format!("unsupported op '{op}'")))
                            }
                        };
                        let st = if ok {
                            GoalTriState::Ok
                        } else {
                            GoalTriState::Contradicts
                        };
                        (st, gap)
                    }
                    None => {
                        if !matches!(op.as_str(), ">=" | "<=" | ">" | "<" | "==" | "!=") {
                            return Err(SpiError::ParseError(format!("unsupported op '{op}'")));
                        }
                        (GoalTriState::Unsupported, target.abs().max(1.0))
                    }
                }
            }
            GoalClause::SymbolCmp {
                entity,
                prop,
                negated,
                expected,
            } => {
                let ent_iri = resolve_entity_ref_quads(prefixes, quads, &entity);
                let exp_iri = resolve_value_ref(prefixes, &ent_iri, &expected);
                match lookup_symbol(prefixes, quads, &ent_iri, &prop) {
                    Some(actual) => {
                        let eq = actual == exp_iri || local_name(&actual) == local_name(&exp_iri);
                        let ok = if negated { !eq } else { eq };
                        if ok {
                            (GoalTriState::Ok, 0.0)
                        } else {
                            (GoalTriState::Contradicts, 1.0)
                        }
                    }
                    None => (GoalTriState::Unsupported, 1.0),
                }
            }
            GoalClause::EpistemicCmp {
                actor,
                claim,
                negated,
                target,
            } => {
                let view = view_opt.ok_or_else(|| {
                    SpiError::ParseError("epistemic claim goal requires full WorldView".into())
                })?;
                let actor_iri = resolve_entity_ref_quads(prefixes, quads, &actor);
                let claim_iri = resolve_value_ref(prefixes, &actor_iri, &claim);
                let truth = eval_actor_claim_truth(view, quads, &actor_iri, &claim_iri);
                if truth == Truth4::Unknown {
                    if !negated && target == Truth4::Unknown {
                        (GoalTriState::Ok, 0.0)
                    } else if negated && target == Truth4::Unknown {
                        (GoalTriState::Contradicts, 1.0)
                    } else {
                        (GoalTriState::Unsupported, 1.0)
                    }
                } else {
                    let ok = if negated {
                        truth != target
                    } else {
                        truth == target
                    };
                    if ok {
                        (GoalTriState::Ok, 0.0)
                    } else {
                        (GoalTriState::Contradicts, 1.0)
                    }
                }
            }
        };
        aggregate = aggregate.combine(clause_state);
        total_deficit += gap;
    }
    Ok((aggregate, total_deficit))
}

fn eval_actor_claim_truth(
    view: &dyn WorldView,
    quads: &[Quad],
    actor_iri: &str,
    claim_iri: &str,
) -> Truth4 {
    const RDFS_SUBPROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
    const RMETA_MEMBERSHIP: &str = "https://rena.xingdongweitu.com/meta#membership";
    let mut membership_props = std::collections::BTreeSet::from([RMETA_MEMBERSHIP.to_string()]);
    for q in quads {
        if q.p.0 == RDFS_SUBPROPERTY_OF && term_iri(&q.o).as_deref() == Some(RMETA_MEMBERSHIP) {
            if let Some(sub) = term_iri(&q.s) {
                membership_props.insert(sub);
            }
        }
    }
    let mut assertions = view.cognition_for(&actor_iri.to_string());
    for q in quads {
        if membership_props.contains(&q.p.0) && term_iri(&q.o).as_deref() == Some(actor_iri) {
            if let Some(member) = term_iri(&q.s) {
                assertions.extend(view.cognition_for(&member));
            }
        }
    }
    let want_local = local_name(claim_iri);
    let mut pos = false;
    let mut neg = false;
    for a in assertions {
        if a.claim == claim_iri || local_name(&a.claim) == want_local {
            let (p, n) = a.truth.pair();
            pos |= p;
            neg |= n;
        }
    }
    Truth4::supports(pos, neg)
}

pub fn parse_goal_clauses(expr: &str) -> SpiResult<Vec<GoalClause>> {
    let parts: Vec<&str> = expr
        .split("&&")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(SpiError::ParseError("empty goal expression".into()));
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let (lhs_raw, op, rhs_raw) = split_cmp(part)
            .ok_or_else(|| SpiError::ParseError(format!("invalid goal clause '{part}'")))?;
        let lhs = lhs_raw.trim();
        let rhs = rhs_raw.trim();
        if let Some(inner) = lhs.strip_prefix("claim(").and_then(|s| s.strip_suffix(')')) {
            if op != "==" && op != "!=" {
                return Err(SpiError::ParseError(format!(
                    "claim() goal only supports == or !=, got '{op}'"
                )));
            }
            let args: Vec<&str> = inner
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if args.len() != 2 {
                return Err(SpiError::ParseError(format!(
                    "claim() goal requires 2 arguments in '{part}'"
                )));
            }
            out.push(GoalClause::EpistemicCmp {
                actor: args[0].to_string(),
                claim: args[1].to_string(),
                negated: op == "!=",
                target: Truth4::from_code(rhs)?,
            });
            continue;
        }
        let (entity, prop) = lhs.rsplit_once('.').ok_or_else(|| {
            SpiError::ParseError(format!("goal lhs must be entity.prop: '{part}'"))
        })?;
        if let Ok(num) = rhs.parse::<f64>() {
            out.push(GoalClause::NumericCmp {
                entity: entity.trim().to_string(),
                prop: prop.trim().to_string(),
                op: op.to_string(),
                target: num,
            });
        } else if op == "==" || op == "!=" {
            out.push(GoalClause::SymbolCmp {
                entity: entity.trim().to_string(),
                prop: prop.trim().to_string(),
                negated: op == "!=",
                expected: rhs.to_string(),
            });
        } else {
            return Err(SpiError::ParseError(format!(
                "numeric rhs required for '{op}' in goal '{part}'"
            )));
        }
    }
    Ok(out)
}

/// Converts pre-fetched quads into a compact scalar map.
pub fn collect_scalars_from_quads(prefixes: &PrefixMap, quads: &[Quad]) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for q in quads {
        if let (Term::NamedNode(s), Term::Literal(lit)) = (&q.s, &q.o) {
            if let Ok(v) = lit.lexical.parse::<f64>() {
                out.insert(
                    format!("{}.{}", prefixes.compact(&s.0), local_name(&q.p.0)),
                    v,
                );
            }
        }
    }
    out
}

/// Estimates constraint violation deficit using pre-fetched quads.
pub fn estimate_schema_guard_deficit_quads(
    quads: &[Quad],
    schemas: &[ActionSchema],
    goal_schemas: &[String],
) -> f64 {
    let mut deficit = 0.0;
    for s in schemas {
        if !goal_schemas.is_empty() && !goal_schemas.iter().any(|id| id == &s.id) {
            continue;
        }
        for pre in &s.preconditions {
            if let Some((lhs_raw, op, rhs_raw)) = split_cmp(pre) {
                let rhs_num = rhs_raw
                    .trim()
                    .split('[')
                    .next()
                    .and_then(|t| t.trim().parse::<f64>().ok());
                if let (Some((_param, prop)), Some(target)) =
                    (lhs_raw.trim().split_once('.'), rhs_num)
                {
                    let want = local_name(prop.trim());
                    for q in quads {
                        if local_name(&q.p.0) == want {
                            if let Term::Literal(lit) = &q.o {
                                if let Ok(val) = lit.lexical.parse::<f64>() {
                                    let gap = match op {
                                        ">=" => (target - val).max(0.0),
                                        "<=" => (val - target).max(0.0),
                                        _ => 0.0,
                                    };
                                    deficit += gap;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    deficit
}

/// Estimates constraint violation deficit against numeric preconditions across terminal/goal schemas.
pub fn estimate_schema_guard_deficit(
    view: &dyn WorldView,
    schemas: &[ActionSchema],
    goal_schemas: &[String],
) -> f64 {
    let quads = view.state_quads();
    estimate_schema_guard_deficit_quads(&quads, schemas, goal_schemas)
}

/// Converts a continuous `IntegrationSegment` into a SPI `WorldDelta`.
pub fn segment_to_delta(
    view: &dyn WorldView,
    seg: &IntegrationSegment,
    tracked: &[StockKey],
) -> SpiResult<WorldDelta> {
    let mut delta = WorldDelta {
        world_id: view.world_id().clone(),
        branch_id: view.branch_id().clone(),
        new_time: Some(seg.end_time),
        threshold_updates: seg.threshold_states.clone(),
        ..WorldDelta::default()
    };

    for key in tracked {
        if let Some(&new_val) = seg.stocks.get(key) {
            let subj = Term::NamedNode(NamedNode::new(key.entity.clone()));
            let pred = NamedNode::new(key.property.clone());
            for old_o in view.object_values(&key.entity, &key.property) {
                delta
                    .quad_deletes
                    .push(Quad::triple(subj.clone(), pred.clone(), old_o));
            }
            delta.quad_inserts.push(Quad::triple(
                subj,
                pred,
                Term::Literal(double_literal(new_val)),
            ));
        }
    }

    let prefixes = view.prefixes();
    let quads = view.state_quads();
    for trig in &seg.triggered {
        for eff in &trig.effects {
            apply_graph_effect_to_delta(
                view,
                prefixes,
                &quads,
                &trig.target_entity,
                eff,
                &mut delta,
            );
        }
        delta.events.push(CommittedEvent {
            event_id: trig.key.index()?,
            kind: trig.emit_event.clone(),
            time: trig.crossing_time,
            target_entity: trig.target_entity.clone(),
            cause_ref: Some(trig.rule_id.clone()),
            summary: format!("{} @ t={:.4}", trig.emit_event, trig.crossing_time),
            head_digest: String::new(),
            ..CommittedEvent::default()
        });
    }
    Ok(delta)
}

pub fn merge_deltas(a: &WorldDelta, b: &WorldDelta) -> WorldDelta {
    let mut out = a.clone();
    out.quad_deletes.extend(b.quad_deletes.iter().cloned());
    out.quad_inserts.extend(b.quad_inserts.iter().cloned());
    out.gate_updates.extend(b.gate_updates.iter().cloned());
    out.cognition_adds.extend(b.cognition_adds.iter().cloned());
    out.threshold_updates.extend(
        b.threshold_updates
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    out.events.extend(b.events.iter().cloned());
    out
}

pub fn canonical_action_sha(text: &str) -> String {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    format!("{:x}", h.finalize())
}

pub fn collect_all_scalars(view: &dyn WorldView) -> BTreeMap<String, f64> {
    let quads = view.state_quads();
    collect_scalars_from_quads(view.prefixes(), &quads)
}

pub fn lookup_scalar(prefixes: &PrefixMap, quads: &[Quad], ent: &str, prop: &str) -> Option<f64> {
    let exp = prefixes.expand(prop);
    let want = local_name(prop);
    for q in quads {
        if term_iri(&q.s).as_deref() == Some(ent) && (q.p.0 == exp || local_name(&q.p.0) == want) {
            if let Term::Literal(lit) = &q.o {
                return lit.lexical.parse::<f64>().ok();
            }
        }
    }
    None
}

pub fn lookup_symbol(
    prefixes: &PrefixMap,
    quads: &[Quad],
    ent: &str,
    prop: &str,
) -> Option<String> {
    let exp = prefixes.expand(prop);
    let want = local_name(prop);
    for q in quads {
        if term_iri(&q.s).as_deref() == Some(ent) && (q.p.0 == exp || local_name(&q.p.0) == want) {
            return match &q.o {
                Term::NamedNode(n) => Some(n.0.clone()),
                Term::Literal(l) => Some(l.lexical.clone()),
                _ => None,
            };
        }
    }
    None
}

pub(crate) fn resolve_entity_ref_quads(prefixes: &PrefixMap, quads: &[Quad], raw: &str) -> String {
    let exp = prefixes.expand(raw);
    if exp != raw || raw.starts_with("urn:") || raw.starts_with("http://") {
        return exp;
    }
    let want = local_name(raw);
    for q in quads {
        if let Term::NamedNode(s) = &q.s {
            if local_name(&s.0) == want {
                return s.0.clone();
            }
        }
    }
    exp
}

pub(crate) fn resolve_value_ref(prefixes: &PrefixMap, sibling: &str, raw: &str) -> String {
    let exp = prefixes.expand(raw);
    if exp != raw {
        return exp;
    }
    if let Some(i) = sibling.rfind([':', '#', '/']) {
        return format!("{}{}", &sibling[..=i], local_name(raw));
    }
    exp
}

pub fn local_name(iri: &str) -> &str {
    match iri.rfind([':', '#', '/']) {
        Some(idx) => &iri[idx + 1..],
        None => iri,
    }
}

pub fn split_cmp(s: &str) -> Option<(&str, &str, &str)> {
    for op in [">=", "<=", "==", "!=", ">", "<"] {
        if let Some(i) = s.find(op) {
            return Some((&s[..i], op, &s[i + op.len()..]));
        }
    }
    None
}
