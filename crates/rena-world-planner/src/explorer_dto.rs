//! `rena-explorer/1` 约束解析与规范化 Wire DTO 转换辅助（`0 HashMap/HashSet`）。

use crate::hypergraph_cut::{
    format_micros_decimal, BottleneckAtomKey, BoundPolarity, RigidityTier,
};
use rena_lo_spi::explorer::{BottleneckCandidateConstraintDto, MinimalCutAtomDto};
use rena_lo_spi::JsonTerm;

pub fn parse_rigidity(raw: &str) -> RigidityTier {
    match raw.trim() {
        "immutable_background" => RigidityTier::ImmutableBackground,
        "relaxable_latent_premise" => RigidityTier::RelaxableLatentPremise,
        "relaxable_evidence_mechanism" => RigidityTier::RelaxableEvidenceMechanism,
        "relaxable_proxy_goal" => RigidityTier::RelaxableProxyGoal,
        _ => RigidityTier::RelaxableTransitionMechanism,
    }
}

/// 解析约束边界表达式（支持可选尾随 `unit_iri`，如 `"<= 40.0 https://example.org/unit#Pallet"`）。
pub fn parse_bound_number_bp(bound_expr: &str) -> (BoundPolarity, i128, Option<String>) {
    let trimmed = bound_expr.trim();
    for (op, pol) in [
        ("<=", BoundPolarity::UpperBound),
        ("<", BoundPolarity::UpperBound),
        (">=", BoundPolarity::LowerBound),
        (">", BoundPolarity::LowerBound),
        ("==", BoundPolarity::ExactConservation),
    ] {
        if let Some(rest) = trimmed.strip_prefix(op) {
            let mut toks = rest.split_whitespace();
            let val = toks
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .map(|v| (v * 1_000_000.0).round() as i128)
                .unwrap_or(0);
            let unit = toks.next().map(ToString::to_string);
            return (pol, val, unit);
        }
    }
    (BoundPolarity::LowerBound, 0, None)
}

pub fn candidate_to_atom(
    c: &BottleneckCandidateConstraintDto,
) -> (BottleneckAtomKey, RigidityTier) {
    let (bound_kind, bound_value_bp, unit_iri) = parse_bound_number_bp(&c.bound_expr);
    (
        BottleneckAtomKey::ResourceBound {
            entity_iri: c.entity_iri.clone(),
            stock_predicate_iri: c.property_iri.clone(),
            bound_kind,
            bound_value_bp,
            unit_iri,
        },
        parse_rigidity(&c.rigidity),
    )
}

/// 确定性规范化 Wire DTO 转换（零 Rust `Debug` 格式泄漏，保留 `unit_iri` 与 `focus_node`）。
pub fn to_cut_atom_dto(atom: &BottleneckAtomKey) -> MinimalCutAtomDto {
    match atom {
        BottleneckAtomKey::ResourceBound {
            entity_iri,
            stock_predicate_iri,
            bound_kind,
            bound_value_bp,
            unit_iri,
        } => {
            let op = match bound_kind {
                BoundPolarity::LowerBound => ">=",
                BoundPolarity::UpperBound => "<=",
                BoundPolarity::ExactConservation => "==",
            };
            let num = format_micros_decimal(*bound_value_bp);
            let bound_expr = match unit_iri {
                Some(u) if !u.is_empty() => format!("{op} {num} {u}"),
                _ => format!("{op} {num}"),
            };
            MinimalCutAtomDto::ResourceOrFlowBound {
                entity_iri: entity_iri.clone(),
                property_iri: stock_predicate_iri.clone(),
                bound_expr,
            }
        }
        BottleneckAtomKey::ActionPreconditionGuard {
            action_schema_iri,
            canonical_expr,
            ..
        } => MinimalCutAtomDto::ActionPrecondition {
            action_schema_id: action_schema_iri.clone(),
            guard_label: canonical_expr.clone(),
        },
        BottleneckAtomKey::HardShaclShape {
            shape_iri,
            focus_node_lexical,
            path_iri,
        } => MinimalCutAtomDto::HardShaclConstraint {
            shape_iri: shape_iri.clone(),
            path_iri: path_iri.clone(),
            focus_node: focus_node_lexical
                .as_ref()
                .map(|s| JsonTerm::Iri { value: s.clone() }),
        },
        BottleneckAtomKey::SrlRulePremise {
            rule_iri,
            stratum,
            negated,
            ..
        } => MinimalCutAtomDto::SrlRulePremise {
            rule_iri: rule_iri.clone(),
            stratum: *stratum as usize,
            negated: *negated,
        },
        BottleneckAtomKey::GoalClause {
            entity_iri,
            predicate_iri,
            operator,
            target_lexical,
            ..
        } => MinimalCutAtomDto::ResourceOrFlowBound {
            entity_iri: entity_iri.clone().unwrap_or_default(),
            property_iri: predicate_iri.clone(),
            bound_expr: format!("{operator} {target_lexical}"),
        },
        BottleneckAtomKey::MissingFactOrOpenPremise {
            subject_iri,
            predicate_iri,
            expected_object_lexical,
        } => MinimalCutAtomDto::ResourceOrFlowBound {
            entity_iri: subject_iri.clone().unwrap_or_default(),
            property_iri: predicate_iri.clone(),
            bound_expr: expected_object_lexical.clone().unwrap_or_default(),
        },
        BottleneckAtomKey::LedgerNogood { nogood_id, .. } => {
            MinimalCutAtomDto::ActionPrecondition {
                action_schema_id: nogood_id.clone(),
                guard_label: "ledger_nogood".into(),
            }
        }
    }
}
