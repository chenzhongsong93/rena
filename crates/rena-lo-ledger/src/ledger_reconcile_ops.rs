//! Quine–Duhem 观测残差容差评估、三路分诊、训留不相交检查、非回溯合并与 RDF 1.2 前缀过滤（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`、使用 checked 定点 `i128` 运算消除 `f64` 漂移与溢出。

use crate::ledger_firewall::{RDF_TYPE, SH_NODE_SHAPE};
use crate::ledger_firewall_safety::{is_reserved_system_iri, reject_nested_rmeta_or_sys_subject};
use crate::ledger_patch_helpers::non_neg_lit;
use rena_lo_ops::{dedup_quads_canonical, parse_u64_term, reject_rmeta_subject_writes, sha256_hex};
use rena_lo_spi::{
    lo_bad_req, JsonTerm, LoError, LoResult, ObservationExpectation, ResidualAttributionKind,
    RMETA_IN_RULE_SET, RMETA_RULE, RMETA_RULE_SET, RMETA_SUPERSEDES, RMETA_VALID_FROM,
    RMETA_VALID_UNTIL,
};
use rena_lo_verify::NogoodSet;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

const SH_TARGET_PREFIX: &str = "http://www.w3.org/ns/shacl#target";

/// 容差带判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandEvaluationResult {
    Matched {
        observed_value_micros: Option<i128>,
        residual_delta_micros: Option<i128>,
    },
    Deviated {
        observed_value_micros: Option<i128>,
        residual_delta_micros: Option<i128>,
    },
}

/// 以定点 `i128`（`10^-6`）或词项精确比较评估观测是否落在预期容差带内。
pub fn evaluate_observation_band(
    expectation: &ObservationExpectation,
    observed_value_micros: Option<i128>,
    observed_term: Option<&JsonTerm>,
    observed_unit_iri: Option<&str>,
) -> LoResult<BandEvaluationResult> {
    match expectation {
        ObservationExpectation::ExactTerm { expected, .. } => {
            let obs = observed_term.ok_or_else(|| {
                lo_bad_req(
                    "/observed_term",
                    "missing_observed_term",
                    "ExactTerm expectation requires observed_term",
                    "JsonTerm",
                )
            })?;
            if obs == expected {
                Ok(BandEvaluationResult::Matched {
                    observed_value_micros: None,
                    residual_delta_micros: Some(0),
                })
            } else {
                Ok(BandEvaluationResult::Deviated {
                    observed_value_micros: None,
                    residual_delta_micros: None,
                })
            }
        }
        ObservationExpectation::NumericBandMicros {
            target_micros,
            tolerance_micros,
            unit_iri,
            ..
        } => {
            if *tolerance_micros < 0 {
                return Err(lo_bad_req(
                    "/receipt/expectation/tolerance_micros",
                    "invalid_tolerance",
                    "tolerance_micros must be >= 0",
                    "non-negative integer",
                ));
            }
            let obs_unit = observed_unit_iri.map(str::trim).unwrap_or("");
            if obs_unit.is_empty() || obs_unit != unit_iri {
                return Err(LoError::Structured {
                    status: 422,
                    code: "observation_unit_mismatch".into(),
                    message: format!(
                        "observation unit '{obs_unit}' does not match receipt unit '{unit_iri}'"
                    ),
                    details: serde_json::json!({
                        "pointer": "/unit_iri",
                        "expected": unit_iri,
                        "actual": obs_unit
                    }),
                });
            }
            let obs = observed_value_micros.ok_or_else(|| {
                lo_bad_req(
                    "/observed_value_micros",
                    "missing_observed_value",
                    "NumericBandMicros expectation requires observed_value_micros",
                    "i128",
                )
            })?;
            let diff_abs = obs.abs_diff(*target_micros);
            let delta = obs.checked_sub(*target_micros).ok_or_else(|| {
                lo_bad_req(
                    "/observed_value_micros",
                    "numeric_overflow",
                    "fixed-point i128 residual overflow",
                    "i128 within non-overflow range",
                )
            })?;
            let tol_u = *tolerance_micros as u128;
            if diff_abs <= tol_u {
                Ok(BandEvaluationResult::Matched {
                    observed_value_micros: Some(obs),
                    residual_delta_micros: Some(delta),
                })
            } else {
                Ok(BandEvaluationResult::Deviated {
                    observed_value_micros: Some(obs),
                    residual_delta_micros: Some(delta),
                })
            }
        }
    }
}

/// Quine–Duhem 前置三路分诊：`NogoodSet` 按标准 ATMS 子集包含 $N \subseteq A_{\text{dep}}$ 判定。
pub fn triage_quine_duhem(
    dependent_assumptions: &[String],
    closure_complete: Option<bool>,
    nogoods: &BTreeMap<String, NogoodSet>,
    observation_anomaly: bool,
    primary_mechanism: Option<&str>,
    extra_candidates: &[String],
) -> (ResidualAttributionKind, Vec<String>) {
    let mut candidates = BTreeSet::new();
    if let Some(m) = primary_mechanism.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.insert(m.to_string());
    }
    for c in extra_candidates {
        let trimmed = c.trim();
        if !trimmed.is_empty() {
            candidates.insert(trimmed.to_string());
        }
    }
    let dep_set: BTreeSet<&str> = dependent_assumptions.iter().map(String::as_str).collect();
    let hit_nogood = nogoods.values().any(|ng| {
        !ng.assumptions.is_empty() && ng.assumptions.iter().all(|a| dep_set.contains(a.as_str()))
    });
    let attr = if observation_anomaly {
        ResidualAttributionKind::ObservationAnomalyOrUnitMismatch
    } else if closure_complete == Some(false) || hit_nogood {
        ResidualAttributionKind::AuxiliaryAssumptionOrSliceGap
    } else {
        ResidualAttributionKind::CompetingMechanismDivergence
    };
    (attr, candidates.into_iter().collect())
}

/// 严格核验训练残差与留出回执非空、无重复且物理不相交：`R_train ∩ R_holdout = ∅`。
pub fn validate_train_holdout_disjoint(
    train_residual_ids: &[String],
    train_receipt_ids: &BTreeSet<String>,
    holdout_receipt_ids: &[String],
    min_holdout_size: usize,
) -> LoResult<()> {
    if train_residual_ids.is_empty() {
        return Err(lo_bad_req(
            "/train_residual_ids",
            "empty_train_residuals",
            "train_residual_ids must contain at least 1 residual note id",
            "non-empty array",
        ));
    }
    let mut train_res_set = BTreeSet::new();
    for raw in train_residual_ids {
        let id = raw.trim();
        if id.is_empty() || !train_res_set.insert(id.to_string()) {
            return Err(lo_bad_req(
                "/train_residual_ids",
                "duplicate_train_residual_id",
                format!("empty or duplicate train residual id '{id}'"),
                "distinct non-empty residual ids",
            ));
        }
    }
    let mut holdout_set = BTreeSet::new();
    for raw in holdout_receipt_ids {
        let id = raw.trim();
        if id.is_empty() || !holdout_set.insert(id.to_string()) {
            return Err(lo_bad_req(
                "/holdout_receipt_ids",
                "duplicate_holdout_receipt_id",
                format!("empty or duplicate holdout receipt id '{id}'"),
                "distinct non-empty holdout receipt ids",
            ));
        }
    }
    if holdout_set.len() < min_holdout_size {
        return Err(lo_bad_req(
            "/holdout_receipt_ids",
            "insufficient_holdout_samples",
            format!(
                "holdout_receipt_ids requires at least {min_holdout_size} distinct receipts, got {}",
                holdout_set.len()
            ),
            "distinct holdout receipt ids",
        ));
    }
    for hid in &holdout_set {
        if train_res_set.contains(hid) || train_receipt_ids.contains(hid) {
            return Err(LoError::Structured {
                status: 422,
                code: "holdout_train_leakage".into(),
                message: format!(
                    "holdout receipt '{hid}' overlaps with training residual/receipt evidence"
                ),
                details: serde_json::json!({ "pointer": "/holdout_receipt_ids", "overlapping_id": hid }),
            });
        }
    }
    Ok(())
}

/// 校验提案补丁的非回溯与结构合法性，并与基纪元规则合并为候选纪元四元组集。
pub fn validate_and_merge_proposal_patch(
    base_epoch_quads: &[Quad],
    patch_quads: &[Quad],
    valid_from_cursor: u64,
    live_watermark_cursor: u64,
    patch_trig_raw: &str,
) -> LoResult<(Vec<Quad>, String, BTreeSet<String>)> {
    if valid_from_cursor < live_watermark_cursor {
        return Err(LoError::Structured {
            status: 422,
            code: "retroactive_epoch_rule_forbidden".into(),
            message: format!(
                "proposal valid_from_cursor ({valid_from_cursor}) < live watermark ({live_watermark_cursor})"
            ),
            details: serde_json::json!({
                "pointer": "/valid_from_cursor",
                "valid_from_cursor": valid_from_cursor,
                "live_watermark_cursor": live_watermark_cursor,
            }),
        });
    }
    if patch_quads.is_empty() {
        return Err(lo_bad_req(
            "/schema_delta_trig",
            "empty_schema_patch",
            "schema_delta_trig must contain at least one statement",
            "non-empty TriG-star patch",
        ));
    }
    reject_rmeta_subject_writes(patch_quads)?;
    reject_nested_rmeta_or_sys_subject(patch_quads)?;

    let mut immutable_base: BTreeSet<String> = BTreeSet::new();
    let mut replaceable_targets: BTreeSet<String> = BTreeSet::new();
    let mut existing_valid_until: BTreeMap<String, u64> = BTreeMap::new();
    for q in base_epoch_quads {
        if let Term::NamedNode(sn) = &q.s {
            immutable_base.insert(sn.0.clone());
            if q.p.0 == RDF_TYPE {
                if let Term::NamedNode(on) = &q.o {
                    if on.0 == RMETA_RULE || on.0 == SH_NODE_SHAPE {
                        replaceable_targets.insert(sn.0.clone());
                    }
                }
            } else if q.p.0 == RMETA_IN_RULE_SET {
                if let Term::NamedNode(rs_nn) = &q.o {
                    immutable_base.insert(rs_nn.0.clone());
                }
            } else if q.p.0 == RMETA_VALID_UNTIL {
                if let Some(vu) = parse_u64_term(&q.o) {
                    existing_valid_until
                        .entry(sn.0.clone())
                        .and_modify(|cur| *cur = (*cur).min(vu))
                        .or_insert(vu);
                }
            }
        }
    }

    let mut patch_rule_or_shape: BTreeSet<String> = BTreeSet::new();
    let mut targeted_shapes: BTreeSet<String> = BTreeSet::new();
    let mut patch_valid_from: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut patch_valid_until: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut supersedes_edges: Vec<(String, String)> = Vec::new();
    for q in patch_quads {
        if matches!(&q.s, Term::BlankNode(_))
            && (q.p.0.starts_with(SH_TARGET_PREFIX)
                || (q.p.0 == RDF_TYPE
                    && matches!(&q.o, Term::NamedNode(on) if on.0 == RMETA_RULE || on.0 == RMETA_RULE_SET || on.0 == SH_NODE_SHAPE)))
        {
            return Err(LoError::Structured {
                status: 422,
                code: "blank_node_schema_entity_forbidden".into(),
                message: "new Rule, RuleSet, sh:NodeShape, or targeted SHACL shape in proposal must use a named IRI"
                    .into(),
                details: serde_json::json!({ "pointer": "/schema_delta_trig" }),
            });
        }
        let Term::NamedNode(sn) = &q.s else {
            continue;
        };
        if is_reserved_system_iri(&sn.0) || immutable_base.contains(&sn.0) {
            return Err(LoError::Structured {
                status: 422,
                code: "retroactive_epoch_rule_forbidden".into(),
                message: format!(
                    "proposal patch must not mutate existing Epoch entity '{}'; declare a new IRI with rmeta:supersedes",
                    sn.0
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": sn.0 }),
            });
        }
        if q.p.0.starts_with(SH_TARGET_PREFIX) {
            targeted_shapes.insert(sn.0.clone());
        }
        if q.p.0 == RDF_TYPE {
            if let Term::NamedNode(on) = &q.o {
                if on.0 == RMETA_RULE || on.0 == SH_NODE_SHAPE {
                    patch_rule_or_shape.insert(sn.0.clone());
                }
            }
        } else if q.p.0 == RMETA_VALID_FROM {
            let vf = parse_u64_term(&q.o).ok_or_else(|| LoError::Structured {
                status: 422,
                code: "missing_rule_valid_from".into(),
                message: format!(
                    "rmeta:validFrom on '{}' must be a non-negative integer",
                    sn.0
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig" }),
            })?;
            patch_valid_from.entry(sn.0.clone()).or_default().push(vf);
        } else if q.p.0 == RMETA_VALID_UNTIL {
            let vu = parse_u64_term(&q.o).ok_or_else(|| LoError::Structured {
                status: 422,
                code: "invalid_rule_valid_until".into(),
                message: format!(
                    "rmeta:validUntil on '{}' must be a non-negative integer",
                    sn.0
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig" }),
            })?;
            patch_valid_until.entry(sn.0.clone()).or_default().push(vu);
        } else if q.p.0 == RMETA_SUPERSEDES {
            let old_nn = match &q.o {
                Term::NamedNode(n) => n,
                _ => {
                    return Err(LoError::Structured {
                        status: 422,
                        code: "invalid_supersedes_target".into(),
                        message: "rmeta:supersedes target must be a named IRI".into(),
                        details: serde_json::json!({ "pointer": "/schema_delta_trig" }),
                    });
                }
            };
            supersedes_edges.push((sn.0.clone(), old_nn.0.clone()));
        }
    }

    for s in &targeted_shapes {
        if !patch_rule_or_shape.contains(s) {
            return Err(LoError::Structured {
                status: 422,
                code: "missing_rule_valid_from".into(),
                message: format!(
                    "targeted SHACL shape '{s}' must explicitly declare rdf:type sh:NodeShape and rmeta:validFrom >= {valid_from_cursor}"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": s }),
            });
        }
    }

    for subj in &patch_rule_or_shape {
        let Some(vfs) = patch_valid_from.get(subj) else {
            return Err(LoError::Structured {
                status: 422,
                code: "missing_rule_valid_from".into(),
                message: format!(
                    "new rule/shape '{subj}' must explicitly declare rmeta:validFrom >= {valid_from_cursor}"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": subj }),
            });
        };
        if vfs.len() != 1 {
            return Err(LoError::Structured {
                status: 422,
                code: "missing_rule_valid_from".into(),
                message: format!(
                    "new rule/shape '{subj}' must declare exactly one rmeta:validFrom"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": subj }),
            });
        }
        let vf = vfs[0];
        if vf < valid_from_cursor {
            return Err(LoError::Structured {
                status: 422,
                code: "retroactive_epoch_rule_forbidden".into(),
                message: format!(
                    "rule/shape '{subj}' declares rmeta:validFrom {vf} < proposal valid_from_cursor {valid_from_cursor}"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": subj }),
            });
        }
        if let Some(vus) = patch_valid_until.get(subj) {
            if vus.iter().any(|&vu| vu <= vf) {
                return Err(LoError::Structured {
                    status: 422,
                    code: "invalid_rule_valid_until".into(),
                    message: format!("rule/shape '{subj}' must satisfy validUntil > validFrom"),
                    details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": subj }),
                });
            }
        }
    }

    let mut superseded_old: BTreeSet<String> = BTreeSet::new();
    for (src, old_iri) in supersedes_edges {
        if !patch_rule_or_shape.contains(&src) {
            return Err(LoError::Structured {
                status: 422,
                code: "invalid_supersedes_target".into(),
                message: format!(
                    "rmeta:supersedes subject '{src}' must be a newly declared Rule or sh:NodeShape"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "subject": src }),
            });
        }
        if !replaceable_targets.contains(&old_iri) {
            return Err(LoError::Structured {
                status: 422,
                code: "invalid_supersedes_target".into(),
                message: format!(
                    "rmeta:supersedes target '{old_iri}' does not exist as a Rule or sh:NodeShape in base epoch"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "target": old_iri }),
            });
        }
        if let Some(&old_vu) = existing_valid_until.get(&old_iri) {
            if old_vu <= valid_from_cursor {
                return Err(LoError::Structured {
                    status: 422,
                    code: "retroactive_epoch_rule_forbidden".into(),
                    message: format!(
                        "cannot re-supersede '{old_iri}' already closed at validUntil={old_vu} <= {valid_from_cursor}"
                    ),
                    details: serde_json::json!({ "pointer": "/schema_delta_trig", "target": old_iri }),
                });
            }
        }
        superseded_old.insert(old_iri);
    }

    let mut merged: Vec<Quad> = base_epoch_quads
        .iter()
        .filter(|q| {
            if q.p.0 == RMETA_VALID_UNTIL {
                if let Term::NamedNode(sn) = &q.s {
                    return !superseded_old.contains(&sn.0);
                }
            }
            true
        })
        .cloned()
        .collect();
    for old_iri in &superseded_old {
        let new_vu = existing_valid_until
            .get(old_iri)
            .map_or(valid_from_cursor, |&cur| cur.min(valid_from_cursor));
        merged.push(Quad::triple(
            Term::NamedNode(NamedNode::new(old_iri.clone())),
            NamedNode::new(RMETA_VALID_UNTIL),
            non_neg_lit(new_vu),
        ));
    }
    merged.extend(patch_quads.iter().cloned());
    for q in &mut merged {
        q.g = None;
    }
    dedup_quads_canonical(&mut merged);

    let canonical_patch = patch_trig_raw.replace("\r\n", "\n").trim().to_string();
    let patch_sha256 = sha256_hex(canonical_patch.as_bytes());
    Ok((merged, patch_sha256, superseded_old))
}
