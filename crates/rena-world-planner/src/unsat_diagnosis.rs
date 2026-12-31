//! `BOUNDED_UNSAT` 五路完备诊断划分与三类归纳不变式证书校验器（`0 HashMap/HashSet`）。

use crate::invariant_linear::verify_linear_conservation;
use rena_lo_spi::explorer::{
    ExplorerChangeSlot, InvariantCertificateSpec, UnsatDiagnosis5Way, UnsatDiagnosisSummaryDto,
};
use rena_world_spi::{ActionSchema, GraphEffect, ThresholdRule};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_QUOTIENT_STATES: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledInflowEvent {
    pub event_id: String,
    pub entity_iri: String,
    pub predicate_iri: String,
    pub delta_micros: i128,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowEdgeSpec {
    pub flow_id: String,
    pub source: Option<(String, String)>,
    pub target: Option<(String, String)>,
    pub max_rate_micros: i128,
}

#[derive(Debug, Clone, Default)]
pub struct InvariantCheckContext {
    pub initial_stocks_micros: BTreeMap<(String, String), i128>,
    pub goal_lower_bounds_micros: BTreeMap<(String, String), i128>,
    pub hard_stock_lower_bounds_micros: BTreeMap<(String, String), i128>,
    pub action_schemas: Vec<ActionSchema>,
    pub threshold_rules: Vec<ThresholdRule>,
    pub scheduled_inflows: Vec<ScheduledInflowEvent>,
    pub scheduled_property_sets: Vec<(String, String, String)>,
    pub srl_head_predicates: BTreeSet<String>,
    pub flow_edges: Vec<FlowEdgeSpec>,
    pub initial_predicates: BTreeSet<(Option<String>, String)>,
    pub goal_required_positives: BTreeSet<(Option<String>, String)>,
    pub goal_required_negatives: BTreeSet<(Option<String>, String)>,
    pub initial_abstract_state: Option<Vec<String>>,
    pub abstract_transitions: BTreeMap<Vec<String>, BTreeSet<Vec<String>>>,
    pub abstract_transitions_complete: bool,
    pub goal_abstract_states: BTreeSet<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantVerificationReport {
    pub certificate_id: String,
    pub verified: bool,
    pub init_non_empty_and_entailed: bool,
    pub transition_inductively_closed: bool,
    pub goal_mutually_exclusive: bool,
    pub counterexamples: Vec<String>,
}

/// 机械校验三类归纳不变式 `(I1) ∧ (I2) ∧ (I3)`（零外部 SMT 依赖、精确 `i128` 有向舍入与 checked 算术）。
pub fn verify_inductive_invariant(
    spec: &InvariantCertificateSpec,
    ctx: &InvariantCheckContext,
) -> InvariantVerificationReport {
    match spec {
        InvariantCertificateSpec::LinearConservationUpperTrap {
            certificate_id,
            weighted_stocks,
            upper_bound_micros,
        } => verify_linear_conservation(
            certificate_id,
            weighted_stocks,
            i128::from(*upper_bound_micros),
            ctx,
        ),
        InvariantCertificateSpec::MonotonePredicateTrap {
            certificate_id,
            forbidden_predicates,
            locked_predicates,
        } => {
            verify_monotone_predicate(certificate_id, forbidden_predicates, locked_predicates, ctx)
        }
        InvariantCertificateSpec::FiniteQuotientClosureTrap {
            certificate_id,
            projected_properties,
            closed_abstract_states,
        } => verify_finite_quotient(
            certificate_id,
            projected_properties,
            closed_abstract_states,
            ctx,
        ),
    }
}

fn precondition_proven_false_by_invariant(
    preconditions: &[String],
    forbidden: &BTreeSet<(Option<String>, String)>,
    locked: &BTreeSet<(Option<String>, String)>,
) -> bool {
    preconditions.iter().any(|raw| {
        let p = raw.trim();
        for (op, is_pos) in [("==", true), ("!=", false)] {
            if let Some((lhs, rhs)) = p.split_once(op) {
                let rhs_clean = rhs.trim().trim_matches('"').trim_matches('\'');
                let rhs_falsy = rhs_clean.is_empty()
                    || rhs_clean.eq_ignore_ascii_case("false")
                    || rhs_clean.eq_ignore_ascii_case("none")
                    || rhs_clean.eq_ignore_ascii_case("null")
                    || rhs_clean == "0";
                let lhs = lhs.trim();
                let (ent, pred) = match lhs
                    .find(".https://")
                    .or_else(|| lhs.find(".http://"))
                    .or_else(|| lhs.find(".urn:"))
                {
                    Some(i) => (Some(lhs[..i].trim().to_string()), lhs[i + 1..].trim()),
                    None => match lhs.rsplit_once('.') {
                        Some((e, pr)) => (Some(e.trim().to_string()), pr.trim()),
                        None => (None, lhs),
                    },
                };
                let exact = (ent, pred.to_string());
                let any = (None, pred.to_string());
                if is_pos && !rhs_falsy && (forbidden.contains(&exact) || forbidden.contains(&any))
                {
                    return true;
                }
                if !is_pos && !rhs_falsy && (locked.contains(&exact) || locked.contains(&any)) {
                    return true;
                }
            }
        }
        false
    })
}

fn hits_predicate_set(
    set: &BTreeSet<(Option<String>, String)>,
    target: &str,
    predicate: &str,
    is_param: bool,
) -> bool {
    if set.contains(&(None, predicate.to_string()))
        || set.contains(&(Some(target.to_string()), predicate.to_string()))
    {
        return true;
    }
    is_param && set.iter().any(|(_, p)| p == predicate)
}

fn verify_monotone_predicate(
    cert_id: &str,
    forbidden: &BTreeSet<(Option<String>, String)>,
    locked: &BTreeSet<(Option<String>, String)>,
    ctx: &InvariantCheckContext,
) -> InvariantVerificationReport {
    let mut counterexamples = Vec::new();
    let i1_ok = forbidden
        .iter()
        .all(|f| !ctx.initial_predicates.contains(f))
        && locked.iter().all(|l| ctx.initial_predicates.contains(l));
    if !i1_ok {
        counterexamples.push("initial state violates forbidden/locked predicates".into());
    }

    let mut i2_ok = true;
    let check_effects = |label: &str,
                         effects: &[GraphEffect],
                         params: &BTreeSet<&str>,
                         ce: &mut Vec<String>|
     -> bool {
        let mut ok = true;
        for eff in effects {
            match eff {
                GraphEffect::SetProperty {
                    target, predicate, ..
                } => {
                    let is_param = target.starts_with('?') || params.contains(target.as_str());
                    if hits_predicate_set(forbidden, target, predicate, is_param) {
                        ok = false;
                        ce.push(format!("{label}:writes_forbidden:{predicate}"));
                    }
                    if hits_predicate_set(locked, target, predicate, is_param) {
                        ok = false;
                        ce.push(format!("{label}:overwrites_locked:{predicate}"));
                    }
                }
                GraphEffect::SetRoutesFromStatus { .. } if !locked.is_empty() => {
                    ok = false;
                    ce.push(format!("{label}:route_mutation_may_break_locked"));
                }
                _ => {}
            }
        }
        ok
    };

    for schema in &ctx.action_schemas {
        if precondition_proven_false_by_invariant(&schema.preconditions, forbidden, locked) {
            continue;
        }
        let params: BTreeSet<&str> = schema.parameters.iter().map(|p| p.name.as_str()).collect();
        if !check_effects(
            &format!("action:{}", schema.id),
            &schema.effects,
            &params,
            &mut counterexamples,
        ) {
            i2_ok = false;
        }
    }
    for rule in &ctx.threshold_rules {
        let empty = BTreeSet::new();
        if !check_effects(
            &format!("threshold:{}", rule.id),
            &rule.graph_effects,
            &empty,
            &mut counterexamples,
        ) {
            i2_ok = false;
        }
    }
    for (ent, pred, _) in &ctx.scheduled_property_sets {
        if hits_predicate_set(forbidden, ent, pred, false)
            || hits_predicate_set(locked, ent, pred, false)
        {
            i2_ok = false;
            counterexamples.push(format!("scheduled_set:{pred}"));
        }
    }
    for head_pred in &ctx.srl_head_predicates {
        if forbidden.iter().any(|(_, p)| p == head_pred)
            || locked.iter().any(|(_, p)| p == head_pred)
        {
            i2_ok = false;
            counterexamples.push(format!("srl_rule_head:{head_pred}"));
        }
    }

    let i3_ok = forbidden
        .iter()
        .any(|f| ctx.goal_required_positives.contains(f))
        || locked
            .iter()
            .any(|l| ctx.goal_required_negatives.contains(l));
    if !i3_ok {
        counterexamples.push("goal does not conflict with forbidden/locked predicates".into());
    }

    InvariantVerificationReport {
        certificate_id: cert_id.to_string(),
        verified: i1_ok && i2_ok && i3_ok,
        init_non_empty_and_entailed: i1_ok,
        transition_inductively_closed: i2_ok,
        goal_mutually_exclusive: i3_ok,
        counterexamples,
    }
}

fn verify_finite_quotient(
    cert_id: &str,
    projected_properties: &[(String, String)],
    closed_states: &BTreeSet<Vec<String>>,
    ctx: &InvariantCheckContext,
) -> InvariantVerificationReport {
    let mut counterexamples = Vec::new();
    let dim = projected_properties.len();
    if dim == 0 || closed_states.is_empty() || closed_states.len() > MAX_QUOTIENT_STATES {
        counterexamples.push(format!(
            "invalid quotient dim={dim} or state count={} outside [1, {MAX_QUOTIENT_STATES}]",
            closed_states.len()
        ));
        return InvariantVerificationReport {
            certificate_id: cert_id.to_string(),
            verified: false,
            init_non_empty_and_entailed: false,
            transition_inductively_closed: false,
            goal_mutually_exclusive: false,
            counterexamples,
        };
    }
    let dims_ok = closed_states.iter().all(|s| s.len() == dim)
        && ctx.goal_abstract_states.iter().all(|s| s.len() == dim)
        && ctx
            .initial_abstract_state
            .as_ref()
            .is_some_and(|s| s.len() == dim);
    if !dims_ok {
        counterexamples.push(format!(
            "abstract state dimension mismatch (expected {dim})"
        ));
    }
    let i1_ok = dims_ok
        && ctx
            .initial_abstract_state
            .as_ref()
            .is_some_and(|s| closed_states.contains(s));
    if !i1_ok {
        counterexamples.push("initial abstract state missing from closed set".into());
    }
    let mut i2_ok = ctx.abstract_transitions_complete && dims_ok;
    if !ctx.abstract_transitions_complete {
        counterexamples.push("incomplete_abstract_transitions".into());
    }
    for st in closed_states {
        let Some(nexts) = ctx.abstract_transitions.get(st) else {
            i2_ok = false;
            counterexamples.push(format!("missing_transition_entry:{}", st.join("|")));
            continue;
        };
        for nxt in nexts {
            if !closed_states.contains(nxt) {
                i2_ok = false;
                counterexamples.push(format!(
                    "escaping_transition:{}->{}",
                    st.join("|"),
                    nxt.join("|")
                ));
            }
        }
    }
    let i3_ok = dims_ok
        && !ctx.goal_abstract_states.is_empty()
        && closed_states.is_disjoint(&ctx.goal_abstract_states);
    if !i3_ok {
        counterexamples.push("closed abstract states intersect goal states".into());
    }
    InvariantVerificationReport {
        certificate_id: cert_id.to_string(),
        verified: i1_ok && i2_ok && i3_ok,
        init_non_empty_and_entailed: i1_ok,
        transition_inductively_closed: i2_ok,
        goal_mutually_exclusive: i3_ok,
        counterexamples,
    }
}

/// 五路完备诊断确定性判定器（`core_conflict` 互斥排除 `InitialStateUncontrollability`）。
pub fn classify_unsat_5way(
    core_conflict: bool,
    invariant_report: Option<&InvariantVerificationReport>,
    envelope_clipped: bool,
    has_latent_premise_gap: bool,
    has_mechanism_or_goal_gap: bool,
    has_goal_gap: bool,
) -> (UnsatDiagnosisSummaryDto, Vec<ExplorerChangeSlot>) {
    let mut active = BTreeSet::new();
    let mut verified_invariant_id = None;
    let mut allowed = Vec::new();

    if core_conflict {
        active.insert(UnsatDiagnosis5Way::CoreConflict);
    } else if let Some(rep) = invariant_report {
        if rep.verified {
            active.insert(UnsatDiagnosis5Way::InitialStateUncontrollability);
            verified_invariant_id = Some(rep.certificate_id.clone());
        }
    }
    if envelope_clipped {
        active.insert(UnsatDiagnosis5Way::EnvelopeClipped);
    }
    if has_latent_premise_gap {
        active.insert(UnsatDiagnosis5Way::LatentPremiseGap);
        allowed.push(ExplorerChangeSlot::D1);
    }
    if has_mechanism_or_goal_gap || has_goal_gap {
        active.insert(UnsatDiagnosis5Way::MechanismOrGoalGap);
        if has_mechanism_or_goal_gap {
            allowed.push(ExplorerChangeSlot::D2Evid);
            allowed.push(ExplorerChangeSlot::D2Trans);
        }
        if has_goal_gap {
            allowed.push(ExplorerChangeSlot::D3);
        }
    }
    if active.is_empty() {
        active.insert(UnsatDiagnosis5Way::EnvelopeClipped);
    }
    if allowed.is_empty() {
        allowed.push(ExplorerChangeSlot::D0);
        allowed.push(ExplorerChangeSlot::D1);
        allowed.push(ExplorerChangeSlot::D2Trans);
    }

    let primary_branch = if active.contains(&UnsatDiagnosis5Way::CoreConflict) {
        UnsatDiagnosis5Way::CoreConflict
    } else if active.contains(&UnsatDiagnosis5Way::InitialStateUncontrollability) {
        UnsatDiagnosis5Way::InitialStateUncontrollability
    } else if active.contains(&UnsatDiagnosis5Way::EnvelopeClipped) {
        UnsatDiagnosis5Way::EnvelopeClipped
    } else if active.contains(&UnsatDiagnosis5Way::LatentPremiseGap) {
        UnsatDiagnosis5Way::LatentPremiseGap
    } else {
        UnsatDiagnosis5Way::MechanismOrGoalGap
    };

    (
        UnsatDiagnosisSummaryDto {
            primary_branch,
            active_branches: active,
            verified_invariant_id,
        },
        allowed,
    )
}
