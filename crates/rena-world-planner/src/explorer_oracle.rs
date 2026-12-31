//! 确定性定量包络与动作可达性 Oracle + 活跃约束自动抽取（`0 HashMap/HashSet`）。

use crate::explorer_helpers::{GoalEvalSummary, ParsedGoalTarget};
use crate::hypergraph_cut::{
    expand_iri_strict, BottleneckAtomKey, BoundPolarity, RigidityTier, TruncationAbort,
};
use crate::mus_quickxplain::FeasibilityOracle;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{GraphEffect, MechanismBundle, PrefixMap};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const SH_NODE_SHAPE: &str = "http://www.w3.org/ns/shacl#NodeShape";
const SH_TARGET_NODE: &str = "http://www.w3.org/ns/shacl#targetNode";
const SH_PATH: &str = "http://www.w3.org/ns/shacl#path";
const SH_PROPERTY: &str = "http://www.w3.org/ns/shacl#property";

/// 判断谓词/单位是否明确表征时间/交期/延迟约束（严禁将非时间库存下界与 `horizon_ticks` 直接比较）。
fn is_temporal_bound(prop_iri: &str, unit_iri: Option<&str>) -> bool {
    let p_low = prop_iri.to_ascii_lowercase();
    if p_low.contains("leadtime")
        || p_low.contains("lead_time")
        || p_low.contains("delay")
        || p_low.contains("duration")
        || p_low.contains("horizon")
        || p_low.contains("latency")
    {
        return true;
    }
    if let Some(u) = unit_iri {
        let u_low = u.to_ascii_lowercase();
        return u_low.contains("tick")
            || u_low.contains("day")
            || u_low.contains("hour")
            || u_low.contains("second")
            || u_low.contains("minute");
    }
    false
}

/// 当调用方未手传 `candidate_constraints` 时，自动从机制包与 SHACL 形状抽取活跃约束候选池。
pub fn auto_extract_active_candidates(
    prefixes: &PrefixMap,
    quads: &[Quad],
    bundle: Option<&MechanismBundle>,
    epoch_quads: &[Quad],
    goal: &GoalEvalSummary,
) -> Vec<(BottleneckAtomKey, RigidityTier)> {
    let mut out = Vec::new();
    let mut entities_by_type: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in quads {
        if q.p.0 == RDF_TYPE {
            if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                entities_by_type
                    .entry(on.0.clone())
                    .or_default()
                    .insert(sn.0.clone());
            }
        }
    }
    if let Some(b) = bundle {
        for act in &b.action_schemas {
            for (gi, pre) in act.preconditions.iter().enumerate() {
                out.push((
                    BottleneckAtomKey::ActionPreconditionGuard {
                        action_schema_iri: act.id.clone(),
                        guard_index: gi as u32,
                        canonical_expr: pre.trim().to_string(),
                    },
                    RigidityTier::RelaxableTransitionMechanism,
                ));
            }
        }
        for bd in &b.stock_boundaries {
            let et = expand_iri_strict(prefixes, &bd.entity_type);
            let stock = expand_iri_strict(prefixes, &bd.stock);
            let matched: Vec<String> = entities_by_type
                .get(&et)
                .map(|s| {
                    s.iter()
                        .filter(|e| {
                            goal.goal_entities.is_empty() || goal.goal_entities.contains(*e)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for ent in matched {
                if let Some(min_v) = bd.min.filter(|v| v.is_finite()) {
                    out.push((
                        BottleneckAtomKey::ResourceBound {
                            entity_iri: ent.clone(),
                            stock_predicate_iri: stock.clone(),
                            bound_kind: BoundPolarity::LowerBound,
                            bound_value_bp: (min_v * 1_000_000.0).round() as i128,
                            unit_iri: None,
                        },
                        RigidityTier::ImmutableBackground,
                    ));
                }
                if let Some(max_v) = bd.max.filter(|v| v.is_finite()) {
                    out.push((
                        BottleneckAtomKey::ResourceBound {
                            entity_iri: ent,
                            stock_predicate_iri: stock.clone(),
                            bound_kind: BoundPolarity::UpperBound,
                            bound_value_bp: (max_v * 1_000_000.0).round() as i128,
                            unit_iri: None,
                        },
                        RigidityTier::RelaxableTransitionMechanism,
                    ));
                }
            }
        }
    }
    let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut prop_paths: BTreeMap<String, String> = BTreeMap::new();
    let mut shape_props: BTreeMap<String, Vec<String>> = BTreeMap::new();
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
                    shape_props.entry(sk).or_default().push(ok);
                }
            }
            SH_PATH => {
                if let Term::NamedNode(on) = &q.o {
                    prop_paths.insert(sk, on.0.clone());
                }
            }
            _ => {}
        }
    }
    for sh in shapes {
        if sh.starts_with("_:") {
            continue;
        }
        let ts = targets.get(&sh).cloned().unwrap_or_default();
        if ts.iter().any(|t| goal.goal_entities.contains(t)) {
            let path = shape_props
                .get(&sh)
                .and_then(|ps| ps.first())
                .and_then(|pn| prop_paths.get(pn))
                .cloned();
            out.push((
                BottleneckAtomKey::HardShaclShape {
                    shape_iri: sh,
                    focus_node_lexical: ts.first().cloned(),
                    path_iri: path,
                },
                RigidityTier::RelaxableTransitionMechanism,
            ));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 确定性定量包络与动作备选路径可达性 Oracle（绝不使用伪 `is_subset` 或下标哈希冒充证明）。
pub struct SemanticConstraintOracle {
    goal_satisfied_base: bool,
    unsatisfied_clauses: Vec<ParsedGoalTarget>,
    /// 按目标实体分别映射直接一跳关联实体，避免多目标合取时跨目标误阻断。
    related_by_goal_entity: BTreeMap<String, BTreeSet<String>>,
    candidates: Vec<(BottleneckAtomKey, RigidityTier)>,
    /// 每条未满足目标子句对应的备选推进动作 ID 列表（若为空则无已知动作路径限制）。
    clause_enabling_actions: Vec<Vec<String>>,
    /// 每个动作 ID 关联的 `ActionPreconditionGuard` 候选下标集合。
    action_guard_indices: BTreeMap<String, Vec<u32>>,
    horizon_ticks: Option<u64>,
    pub used_non_monotone_envelope: bool,
}

impl SemanticConstraintOracle {
    pub fn build(
        goal: &GoalEvalSummary,
        prefixes: &PrefixMap,
        quads: &[Quad],
        bundle: Option<&MechanismBundle>,
        ordered_candidates: &[(BottleneckAtomKey, RigidityTier)],
        horizon_ticks: Option<u64>,
    ) -> Self {
        let unsatisfied_clauses: Vec<ParsedGoalTarget> = goal
            .clauses
            .iter()
            .filter(|c| match c {
                ParsedGoalTarget::Numeric { satisfied, .. }
                | ParsedGoalTarget::Symbol { satisfied, .. } => !*satisfied,
            })
            .cloned()
            .collect();
        let mut related_by_goal_entity: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for g_ent in &goal.goal_entities {
            let mut rel = BTreeSet::new();
            rel.insert(g_ent.clone());
            for q in quads {
                if let Term::NamedNode(sn) = &q.s {
                    if sn.0 == *g_ent {
                        if let Term::NamedNode(on) = &q.o {
                            rel.insert(on.0.clone());
                        }
                    }
                }
            }
            related_by_goal_entity.insert(g_ent.clone(), rel);
        }
        let mut action_guard_indices: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (idx, (atom, _)) in ordered_candidates.iter().enumerate() {
            if let BottleneckAtomKey::ActionPreconditionGuard {
                action_schema_iri, ..
            } = atom
            {
                action_guard_indices
                    .entry(action_schema_iri.clone())
                    .or_default()
                    .push(idx as u32);
            }
        }
        let mut clause_enabling_actions = Vec::with_capacity(unsatisfied_clauses.len());
        if let Some(b) = bundle {
            for clause in &unsatisfied_clauses {
                let mut acts = Vec::new();
                for act in &b.action_schemas {
                    let params: BTreeSet<&str> =
                        act.parameters.iter().map(|p| p.name.as_str()).collect();
                    let matches = act.effects.iter().any(|eff| match (eff, clause) {
                        (
                            GraphEffect::JumpStock {
                                target,
                                stock,
                                delta,
                                delta_param,
                                delta_factor,
                            },
                            ParsedGoalTarget::Numeric {
                                entity_iri,
                                predicate_iri,
                                op,
                                ..
                            },
                        ) => {
                            let ent_ok = target.starts_with('?')
                                || params.contains(target.as_str())
                                || expand_iri_strict(prefixes, target) == *entity_iri;
                            if !ent_ok || expand_iri_strict(prefixes, stock) != *predicate_iri {
                                return false;
                            }
                            if delta_param.is_some() {
                                return true;
                            }
                            let eff_d = delta.unwrap_or(0.0) * delta_factor.unwrap_or(1.0);
                            match op.as_str() {
                                ">=" | ">" => eff_d > 0.0,
                                "<=" | "<" => eff_d < 0.0,
                                _ => eff_d.abs() > 0.0,
                            }
                        }
                        (
                            GraphEffect::SetProperty {
                                target,
                                predicate,
                                value,
                            },
                            ParsedGoalTarget::Symbol {
                                entity_iri,
                                predicate_iri,
                                negated,
                                expected,
                                ..
                            },
                        ) => {
                            let ent_ok = target.starts_with('?')
                                || params.contains(target.as_str())
                                || expand_iri_strict(prefixes, target) == *entity_iri;
                            let eq = expand_iri_strict(prefixes, value) == *expected
                                || value == expected;
                            ent_ok
                                && expand_iri_strict(prefixes, predicate) == *predicate_iri
                                && if *negated { !eq } else { eq }
                        }
                        _ => false,
                    });
                    if matches {
                        acts.push(act.id.clone());
                    }
                }
                clause_enabling_actions.push(acts);
            }
        } else {
            clause_enabling_actions.resize(unsatisfied_clauses.len(), Vec::new());
        }
        Self {
            goal_satisfied_base: goal.satisfied,
            unsatisfied_clauses,
            related_by_goal_entity,
            candidates: ordered_candidates.to_vec(),
            clause_enabling_actions,
            action_guard_indices,
            horizon_ticks,
            used_non_monotone_envelope: horizon_ticks.is_some_and(|h| h > 0),
        }
    }

    /// 评估单条激活约束在当前目标子句上是否构成真实量化/结构阻断（宽松上限绝不阻断！）。
    fn atom_blocks_clause(&self, atom: &BottleneckAtomKey, clause: &ParsedGoalTarget) -> bool {
        match (atom, clause) {
            (
                BottleneckAtomKey::ResourceBound {
                    entity_iri,
                    stock_predicate_iri,
                    bound_kind,
                    bound_value_bp,
                    unit_iri,
                },
                ParsedGoalTarget::Numeric {
                    entity_iri: g_ent,
                    predicate_iri: g_prop,
                    op,
                    target_micros,
                    deficit_micros,
                    ..
                },
            ) => {
                let ent_in_scope = entity_iri == g_ent
                    || self
                        .related_by_goal_entity
                        .get(g_ent)
                        .is_some_and(|s| s.contains(entity_iri));
                if !ent_in_scope {
                    return false;
                }
                if stock_predicate_iri == g_prop && entity_iri == g_ent {
                    // 目标同一库存属性直接约束：必须严格紧于目标阈值才会阻断！
                    match (op.as_str(), bound_kind) {
                        (">=", BoundPolarity::UpperBound | BoundPolarity::ExactConservation) => {
                            *bound_value_bp < *target_micros
                        }
                        (">", BoundPolarity::UpperBound | BoundPolarity::ExactConservation) => {
                            *bound_value_bp <= *target_micros
                        }
                        ("<=", BoundPolarity::LowerBound | BoundPolarity::ExactConservation) => {
                            *bound_value_bp > *target_micros
                        }
                        ("<", BoundPolarity::LowerBound | BoundPolarity::ExactConservation) => {
                            *bound_value_bp >= *target_micros
                        }
                        ("==", BoundPolarity::UpperBound) => *bound_value_bp < *target_micros,
                        ("==", BoundPolarity::LowerBound) => *bound_value_bp > *target_micros,
                        ("==", BoundPolarity::ExactConservation) => {
                            *bound_value_bp != *target_micros
                        }
                        _ => false,
                    }
                } else {
                    // 外部渠道/供给/延迟约束：上界仅在严格小于目标缺口时阻断（宽松 maxCap 自动过滤）；
                    // 下界仅在显式时间/交期单位且超过 horizon_ticks 时阻断。
                    match bound_kind {
                        BoundPolarity::UpperBound | BoundPolarity::ExactConservation
                            if matches!(op.as_str(), ">=" | ">") =>
                        {
                            *bound_value_bp < *deficit_micros
                        }
                        BoundPolarity::LowerBound
                            if is_temporal_bound(stock_predicate_iri, unit_iri.as_deref()) =>
                        {
                            self.horizon_ticks
                                .is_some_and(|h| *bound_value_bp > (h as i128) * 1_000_000)
                        }
                        _ => false,
                    }
                }
            }
            (
                BottleneckAtomKey::HardShaclShape {
                    focus_node_lexical, ..
                },
                ParsedGoalTarget::Numeric { entity_iri, .. }
                | ParsedGoalTarget::Symbol { entity_iri, .. },
            ) => focus_node_lexical.as_ref().is_none_or(|f| {
                f == entity_iri
                    || self
                        .related_by_goal_entity
                        .get(entity_iri)
                        .is_some_and(|s| s.contains(f))
            }),
            (
                BottleneckAtomKey::SrlRulePremise { .. }
                | BottleneckAtomKey::MissingFactOrOpenPremise { .. }
                | BottleneckAtomKey::LedgerNogood { .. },
                _,
            ) => true,
            _ => false,
        }
    }
}

impl FeasibilityOracle for SemanticConstraintOracle {
    fn check_feasible(
        &mut self,
        active_indices: &BTreeSet<u32>,
    ) -> Result<Option<String>, TruncationAbort> {
        if self.goal_satisfied_base || self.unsatisfied_clauses.is_empty() {
            return Ok(Some("sha256:goal_already_satisfied".into()));
        }
        let mut witness_parts = Vec::new();
        for (c_idx, clause) in self.unsatisfied_clauses.iter().enumerate() {
            for &idx in active_indices {
                if let Some((atom, _)) = self.candidates.get(idx as usize) {
                    if self.atom_blocks_clause(atom, clause) {
                        return Ok(None);
                    }
                }
            }
            // 若该子句关联多个备选推进动作，当且仅当所有备选动作均被激活守卫锁死时判定 UNSAT。
            let acts = &self.clause_enabling_actions[c_idx];
            if !acts.is_empty() {
                let any_guarded = acts
                    .iter()
                    .any(|aid| self.action_guard_indices.contains_key(aid));
                if any_guarded {
                    let unlocked = acts.iter().find(|aid| {
                        self.action_guard_indices
                            .get(*aid)
                            .is_none_or(|gs| gs.iter().all(|g| !active_indices.contains(g)))
                    });
                    match unlocked {
                        Some(act_id) => witness_parts.push(format!("c{c_idx}:action={act_id}")),
                        None => return Ok(None),
                    }
                } else {
                    witness_parts.push(format!("c{c_idx}:envelope_open"));
                }
            } else {
                witness_parts.push(format!("c{c_idx}:envelope_open"));
            }
        }
        let inactive: Vec<String> = (0..self.candidates.len() as u32)
            .filter(|i| !active_indices.contains(i))
            .filter_map(|i| {
                self.candidates
                    .get(i as usize)
                    .map(|(a, _)| a.canonical_id())
            })
            .collect();
        let payload = format!(
            "feasible_envelope|{}|relaxed=[{}]",
            witness_parts.join(","),
            inactive.join(",")
        );
        let digest = Sha256::digest(payload.as_bytes());
        Ok(Some(format!(
            "sha256:{}",
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )))
    }
}
