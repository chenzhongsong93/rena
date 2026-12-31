//! `rena-explorer/1` 权限半格、五维槽位纯度矩阵、游标防回溯与防火墙指针辅助（`0 HashMap/HashSet`）。

use rena_lo_spi::explorer::ExplorerChangeSlot;
use rena_lo_spi::{LoError, LoResult, RMETA_NS, RMETA_RULE, RMETA_RULE_SET, RMETA_VALID_FROM};
use rena_lo_verify::{BudgetTrigger, ChangeSlot};
use rena_rdf::term::{Quad, Term};
use rena_storage::{PrincipalMarkings, RlsPrincipalTier};
use rena_world_kernel::auth_lattice::{AuthLatticeGrant, AuthLatticePolicy, AuthLatticeVerb};
use rena_world_planner::hypergraph_cut::CutBudgetTrigger;
use std::collections::BTreeSet;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_NS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL_NS: &str = "http://www.w3.org/2002/07/owl#";
const SHACL_NS: &str = "http://www.w3.org/ns/shacl#";
const SH_NODE_SHAPE: &str = "http://www.w3.org/ns/shacl#NodeShape";
const SH_PROPERTY_SHAPE: &str = "http://www.w3.org/ns/shacl#PropertyShape";

/// 将规划器预算熔断枚举 1:1 映射为认识论 `BudgetTrigger`。
pub fn map_cut_budget_trigger(trigger: CutBudgetTrigger) -> BudgetTrigger {
    match trigger {
        CutBudgetTrigger::MaxHypergraphNodes | CutBudgetTrigger::MaxDominatorIterations => {
            BudgetTrigger::MaxHypergraphNodes
        }
        CutBudgetTrigger::MaxMusOracleCalls => BudgetTrigger::MaxMusOracleCalls,
        CutBudgetTrigger::MaxAllocBytes => BudgetTrigger::MaxAllocBytes,
        CutBudgetTrigger::MaxElapsedMs => BudgetTrigger::MaxElapsedMs,
    }
}

pub(crate) fn map_change_slot(slot: ExplorerChangeSlot) -> ChangeSlot {
    match slot {
        ExplorerChangeSlot::D0 => ChangeSlot::DeltaFactAction,
        ExplorerChangeSlot::D1 => ChangeSlot::DeltaFactHypothesis,
        ExplorerChangeSlot::D2Evid => ChangeSlot::DeltaMechEvidence,
        ExplorerChangeSlot::D2Trans => ChangeSlot::DeltaMechTransition,
        ExplorerChangeSlot::D3 => ChangeSlot::DeltaGoal,
    }
}

fn contains_schema_or_ontology_quad(quads: &[Quad]) -> bool {
    quads.iter().any(|q| {
        q.p.0.starts_with(RMETA_NS)
            || q.p.0.starts_with(OWL_NS)
            || q.p.0.starts_with(SHACL_NS)
            || (q.p.0.starts_with(RDFS_NS)
                && matches!(
                    q.p.0.as_str(),
                    "http://www.w3.org/2000/01/rdf-schema#subPropertyOf"
                        | "http://www.w3.org/2000/01/rdf-schema#subClassOf"
                        | "http://www.w3.org/2000/01/rdf-schema#domain"
                        | "http://www.w3.org/2000/01/rdf-schema#range"
                ))
            || (q.p.0 == RDF_TYPE
                && matches!(
                    &q.o,
                    Term::NamedNode(n)
                        if n.0 == RMETA_RULE
                            || n.0 == RMETA_RULE_SET
                            || n.0 == SH_NODE_SHAPE
                            || n.0 == SH_PROPERTY_SHAPE
                ))
    })
}

fn slot_err(msg: impl Into<String>, pointer: &str) -> LoError {
    LoError::Structured {
        status: 422,
        code: "SLOT_PAYLOAD_MISMATCH".into(),
        message: msg.into(),
        details: serde_json::json!({ "pointer": pointer }),
    }
}

pub(crate) fn validate_slot_purity(
    slot: ExplorerChangeSlot,
    adds: &[Quad],
    deletes: &[Quad],
    patch_quads: &[Quad],
    reencoded_goal_expr: Option<&str>,
) -> LoResult<()> {
    let has_reencoded = reencoded_goal_expr.is_some_and(|s| !s.trim().is_empty());
    match slot {
        ExplorerChangeSlot::D0 | ExplorerChangeSlot::D1 => {
            if !patch_quads.is_empty()
                || contains_schema_or_ontology_quad(adds)
                || contains_schema_or_ontology_quad(deletes)
            {
                return Err(slot_err(
                    "D0/D1 must not carry schema, OWL, SHACL, or rmeta patch payloads",
                    "/change_slot",
                ));
            }
            if has_reencoded {
                return Err(slot_err(
                    "only D3 may supply reencoded_goal_expr",
                    "/reencoded_goal_expr",
                ));
            }
        }
        ExplorerChangeSlot::D2Evid | ExplorerChangeSlot::D2Trans => {
            if has_reencoded {
                return Err(slot_err(
                    "D2_evid/D2_trans must not supply reencoded_goal_expr",
                    "/reencoded_goal_expr",
                ));
            }
        }
        ExplorerChangeSlot::D3 => {
            if !has_reencoded {
                return Err(slot_err(
                    "D3 requires non-empty reencoded_goal_expr",
                    "/reencoded_goal_expr",
                ));
            }
            if !adds.is_empty() || !deletes.is_empty() || !patch_quads.is_empty() {
                return Err(slot_err(
                    "D3 must not carry adds, deletes, or schema patch payloads",
                    "/change_slot",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn check_patch_valid_from_cursor(
    patch_quads: &[Quad],
    base_cursor: u64,
) -> LoResult<()> {
    for q in patch_quads {
        if q.p.0 == RMETA_VALID_FROM {
            let vf = match &q.o {
                Term::Literal(l) => l.lexical.trim().parse::<u64>().ok(),
                _ => None,
            };
            let Some(vf) = vf else {
                return Err(LoError::Structured {
                    status: 422,
                    code: "RETROACTIVE_HISTORY_VIOLATION".into(),
                    message: "schema patch rmeta:validFrom must be a valid non-negative integer"
                        .into(),
                    details: serde_json::json!({ "pointer": "/candidate_schema_patch_trig" }),
                });
            };
            if vf < base_cursor {
                return Err(LoError::Structured {
                    status: 422,
                    code: "RETROACTIVE_HISTORY_VIOLATION".into(),
                    message: format!(
                        "schema patch declares rmeta:validFrom {vf} < base_cursor {base_cursor}"
                    ),
                    details: serde_json::json!({ "pointer": "/candidate_schema_patch_trig" }),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn check_auth_lattice_with_policy(
    explicit: Option<AuthLatticePolicy>,
    caller: &PrincipalMarkings,
) -> LoResult<()> {
    let policy = explicit.unwrap_or_else(|| {
        let mut allow_verbs = BTreeSet::from([AuthLatticeVerb::Observe]);
        match caller.tier {
            RlsPrincipalTier::SystemAdmin
            | RlsPrincipalTier::TrustedPlatformProxy
            | RlsPrincipalTier::HumanAuthor => {
                allow_verbs.extend([
                    AuthLatticeVerb::Propose,
                    AuthLatticeVerb::Simulate,
                    AuthLatticeVerb::Commit,
                ]);
            }
            RlsPrincipalTier::RestrictedCaller => {
                if !caller.principal_id.trim().is_empty()
                    && !caller.allow_markings.contains("verb:observe_only")
                {
                    allow_verbs.extend([AuthLatticeVerb::Propose, AuthLatticeVerb::Simulate]);
                }
            }
        }
        let mut deny_verbs = BTreeSet::new();
        for m in &caller.deny_markings {
            let low = m.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "propose" | "verb:propose" | "deny:propose") {
                deny_verbs.insert(AuthLatticeVerb::Propose);
            }
            if matches!(low.as_str(), "simulate" | "verb:simulate" | "deny:simulate") {
                deny_verbs.insert(AuthLatticeVerb::Simulate);
            }
        }
        let mut p = AuthLatticePolicy::default();
        p.grants.insert(
            caller.principal_id.clone(),
            AuthLatticeGrant {
                allow_verbs,
                deny_verbs,
                allow_markings: caller.allow_markings.clone(),
                deny_markings: caller.deny_markings.clone(),
            },
        );
        p
    });
    let empty = BTreeSet::new();
    let ok = policy.permits(
        &caller.principal_id,
        AuthLatticeVerb::Propose,
        &empty,
        &empty,
    ) && policy.permits(
        &caller.principal_id,
        AuthLatticeVerb::Simulate,
        &empty,
        &empty,
    );
    if !ok {
        return Err(LoError::Structured {
            status: 403,
            code: "insufficient_auth_lattice".into(),
            message: "caller lacks Propose and Simulate capabilities in auth lattice".into(),
            details: serde_json::json!({ "pointer": "/change_slot" }),
        });
    }
    Ok(())
}

pub(crate) fn resolve_firewall_pointer(
    adds: &[Quad],
    deletes: &[Quad],
    patch_quads: &[Quad],
    violated_predicates: &[String],
    cone_traces: &[String],
) -> &'static str {
    if !patch_quads.is_empty()
        && (cone_traces.iter().any(|t| t.contains("immutable_rule"))
            || adds.is_empty()
            || violated_predicates.iter().any(|p| {
                patch_quads
                    .iter()
                    .any(|q| q.p.0 == *p || matches!(&q.s, Term::NamedNode(sn) if sn.0 == *p))
            }))
    {
        "/candidate_schema_patch_trig"
    } else if adds.is_empty() && !deletes.is_empty() {
        "/deletes"
    } else {
        "/adds"
    }
}
