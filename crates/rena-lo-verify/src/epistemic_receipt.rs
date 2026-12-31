//! Phase 1 `PR-5` 诚实六态认识论回执与请求级因式 `UNLESS` 推导（`#176` / `RENA-NW-LO-10`）。
//!
//! 严格维持两项不变性：
//! 1. 展示预算无关（`T-FINAL-04`）：输入绝不包含 `signals_capped`、`ppr_bridges_capped`、
//!    `dormant_nodes_capped` 或 `display_budget_truncated`；
//! 2. 受限角色非干涉（`T-FINAL-05`）：当 `scoped_actor.is_some()` 时，绝不读取隐藏世界真值、
//!    隐藏源图名或未脱敏隐蔽违例，仅基于当前作用域可见投影与脱敏 IRI 构造回执。

use crate::factored_eval::{evaluate_proposition, FactoredEvalBudget};
use crate::sparse_ledger::{
    AndOrDerivationEdge, AssumptionAtom, LedgerSnapshotRef, MechanismRecord, NogoodSet,
    SparseEnsembleLedger,
};
use crate::verdict::{
    BudgetTrigger, EpistemicVerdictStatus, QualificationLevel, ScopeCoverageCredential,
    UnlessCondition,
};
use rena_lo_spi::{AuthorityMode, ScopedShaclViolationDto, LO_SH_VIOLATION};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// 请求级因式假设展开查询（预乘积配额熔断保护）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoredHypothesisQuery {
    pub proposition_id: String,
    #[serde(default)]
    pub mechanisms: Vec<MechanismRecord>,
    #[serde(default)]
    pub assumptions: Vec<AssumptionAtom>,
    #[serde(default)]
    pub derivation_edges: Vec<AndOrDerivationEdge>,
    #[serde(default)]
    pub nogoods: Vec<NogoodSet>,
    #[serde(default)]
    pub budget: FactoredEvalBudget,
}

/// 在线 JSON 化的诚实六态认识论回执（挂载于 `/lo/awaken` 与 `/lo/ripple`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpistemicReceiptDto {
    pub verdict: EpistemicVerdictStatus,
    pub qualification_level: QualificationLevel,
    pub universal_assertion: bool,
    pub factored_unless_count: usize,
    pub covered_scope: ScopeCoverageCredential,
}

impl Default for EpistemicReceiptDto {
    fn default() -> Self {
        let verdict = EpistemicVerdictStatus::UnknownUnobserved {
            missing_premises: vec!["uninitialized".into()],
        };
        Self {
            qualification_level: verdict.qualification_level(),
            universal_assertion: verdict.is_universal_assertion(),
            verdict,
            factored_unless_count: 0,
            covered_scope: ScopeCoverageCredential::default(),
        }
    }
}

/// 唤醒回执推导输入（严禁包含任何展示预算裁剪标志）
#[derive(Debug, Clone)]
pub struct AwakenReceiptInputs<'a> {
    pub cursor: u64,
    pub schema_epoch: u64,
    pub has_active_epoch: bool,
    pub scoped_actor: Option<&'a str>,
    pub shacl_violations: &'a [ScopedShaclViolationDto],
    pub exposure_fanout_capped_count: usize,
    pub not_rules_suspended_by_fanout_cap: bool,
    pub suspended_rule_iris: &'a [String],
    pub proof_truncated: bool,
    pub srl_compute_capped: bool,
    pub ppr_beam_pruned: bool,
    pub unscoped_naked_triples_skipped: usize,
    pub open_slot_count: usize,
    pub ablation_active: bool,
    pub covered_sources: BTreeSet<String>,
    pub covered_predicates: BTreeSet<String>,
    pub factored_hypotheses: Option<&'a FactoredHypothesisQuery>,
}

fn build_receipt(
    verdict: EpistemicVerdictStatus,
    factored_unless_count: usize,
    covered_scope: ScopeCoverageCredential,
) -> EpistemicReceiptDto {
    let qualification_level = verdict.qualification_level();
    let universal_assertion = verdict.is_universal_assertion();
    EpistemicReceiptDto {
        verdict,
        qualification_level,
        universal_assertion,
        factored_unless_count,
        covered_scope,
    }
}

fn build_request_ledger(
    fq: &FactoredHypothesisQuery,
    cursor: u64,
    schema_epoch: u64,
) -> Result<SparseEnsembleLedger, String> {
    let mut ledger = SparseEnsembleLedger::new(LedgerSnapshotRef {
        ref_id: "request".into(),
        graph_generations: Default::default(),
        schema_epoch,
        cursor,
        authority_mode: AuthorityMode::Upstream,
    });
    if !fq.mechanisms.is_empty() {
        for m in &fq.mechanisms {
            ledger
                .register_mechanism(m.clone())
                .map_err(|e| e.to_string())?;
        }
    } else {
        let mut auto_mechs = BTreeSet::new();
        for a in &fq.assumptions {
            if let Some(mid) = &a.mechanism_id {
                auto_mechs.insert(mid.clone());
            }
        }
        for e in &fq.derivation_edges {
            if let Some(mid) = &e.mechanism_id {
                auto_mechs.insert(mid.clone());
            }
        }
        for mid in auto_mechs {
            ledger
                .register_mechanism(MechanismRecord {
                    mechanism_id: mid,
                    version: "request-local".into(),
                    valid_from_cursor: cursor,
                    description: "request-scoped mechanism".into(),
                    active: true,
                })
                .map_err(|e| e.to_string())?;
        }
    }
    for atom in &fq.assumptions {
        ledger
            .register_assumption(atom.clone())
            .map_err(|e| e.to_string())?;
    }
    for edge in &fq.derivation_edges {
        ledger
            .add_support_edge(edge.clone())
            .map_err(|e| e.to_string())?;
    }
    for ng in &fq.nogoods {
        ledger.add_nogood(ng.clone()).map_err(|e| e.to_string())?;
    }
    Ok(ledger)
}

fn append_world_unless_conditions(
    inputs: &AwakenReceiptInputs<'_>,
    unless_conditions: &mut Vec<UnlessCondition>,
) {
    if inputs.not_rules_suspended_by_fanout_cap {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:not_rules_suspended_fanout_cap".into(),
            description: format!(
                "negated SRL rules suspended by exposure fanout cap: [{}]",
                inputs.suspended_rule_iris.join(", ")
            ),
            distinguishing_field: Some("suspended_rule_iris".into()),
        });
    }
    if inputs.exposure_fanout_capped_count > 0 {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:exposure_fanout_capped".into(),
            description: format!(
                "{} exposure broadcast group(s) reached maxFanout cap",
                inputs.exposure_fanout_capped_count
            ),
            distinguishing_field: Some("exposure_fanout_capped".into()),
        });
    }
    if let Some(actor) = inputs.scoped_actor {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:actor_scoped_partial_observation".into(),
            description: format!("evaluated under actor-scoped blindfold for '{actor}'"),
            distinguishing_field: Some("caller_scope_actor".into()),
        });
    }
    if inputs.unscoped_naked_triples_skipped > 0 {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:unscoped_naked_triples_skipped".into(),
            description: format!(
                "{} unscoped historical triple(s) omitted from validity-window check",
                inputs.unscoped_naked_triples_skipped
            ),
            distinguishing_field: Some("unscoped_naked_triples_skipped".into()),
        });
    }
    if inputs.scoped_actor.is_none() && inputs.open_slot_count > 0 {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:unresolved_open_slots".into(),
            description: format!(
                "{} unresolved rmeta:Open slot(s) remain active",
                inputs.open_slot_count
            ),
            distinguishing_field: Some("open_slots".into()),
        });
    }
    if inputs.ablation_active {
        unless_conditions.push(UnlessCondition {
            condition_id: "unless:ablation_active".into(),
            description: "diagnostic ablation flags disabled one or more inference stages".into(),
            distinguishing_field: Some("ablation_mask_bits".into()),
        });
    }
}

/// 确定性推导 `/lo/awaken` 诚实六态回执与 `UNLESS` 条件集合
pub fn derive_awaken_epistemic_receipt(inputs: &AwakenReceiptInputs<'_>) -> EpistemicReceiptDto {
    let scoped_open_slots = if inputs.scoped_actor.is_some() {
        0
    } else {
        inputs.open_slot_count
    };
    let closure_complete = inputs.has_active_epoch
        && inputs.scoped_actor.is_none()
        && !inputs.not_rules_suspended_by_fanout_cap
        && inputs.exposure_fanout_capped_count == 0
        && !inputs.proof_truncated
        && !inputs.srl_compute_capped
        && !inputs.ppr_beam_pruned
        && inputs.unscoped_naked_triples_skipped == 0
        && scoped_open_slots == 0
        && !inputs.ablation_active;

    let mut covered_scope = ScopeCoverageCredential {
        closure_complete,
        covered_sources: inputs.covered_sources.clone(),
        covered_predicates: inputs.covered_predicates.clone(),
        valid_from_cursor: inputs.cursor,
        valid_until_cursor: Some(inputs.cursor),
        notes: Vec::new(),
    };
    if let Some(actor) = inputs.scoped_actor {
        covered_scope
            .notes
            .push(format!("scoped_actor_blindfold:{actor}"));
    }

    let hard_violation_shapes = collect_hard_violation_shapes(inputs.shacl_violations);
    if !hard_violation_shapes.is_empty() {
        let reason_code = if closure_complete {
            "REFUTED_IN_K"
        } else {
            "SHACL_HARD_VIOLATION"
        };
        return build_receipt(
            EpistemicVerdictStatus::RefutedOrInconsistent {
                reason_code: reason_code.into(),
                details: hard_violation_shapes,
            },
            0,
            covered_scope,
        );
    }

    if inputs.srl_compute_capped || inputs.proof_truncated {
        return build_receipt(
            EpistemicVerdictStatus::TruncatedBudget {
                trigger: BudgetTrigger::MaxProofNodes,
                consumed: 1,
                limit: 1,
                remaining_work: 1,
            },
            0,
            covered_scope,
        );
    }
    if inputs.ppr_beam_pruned {
        return build_receipt(
            EpistemicVerdictStatus::TruncatedBudget {
                trigger: BudgetTrigger::MaxPass2Depth,
                consumed: 1,
                limit: 1,
                remaining_work: 1,
            },
            0,
            covered_scope,
        );
    }

    let mut unless_conditions = Vec::new();
    let mut if_observed = Vec::new();

    if let Some(fq) = inputs.factored_hypotheses {
        let ledger = match build_request_ledger(fq, inputs.cursor, inputs.schema_epoch) {
            Ok(l) => l,
            Err(err) => {
                covered_scope.closure_complete = false;
                return build_receipt(
                    EpistemicVerdictStatus::UnknownUnobserved {
                        missing_premises: vec![format!("invalid_factored_query:{err}")],
                    },
                    0,
                    covered_scope,
                );
            }
        };
        let prop_res = evaluate_proposition(&ledger, &fq.proposition_id, &fq.budget);
        match prop_res.verdict {
            EpistemicVerdictStatus::TruncatedBudget { .. } => {
                covered_scope.closure_complete = false;
                return build_receipt(prop_res.verdict, 0, covered_scope);
            }
            EpistemicVerdictStatus::RefutedOrInconsistent { .. } => {
                covered_scope.closure_complete = false;
                return build_receipt(
                    EpistemicVerdictStatus::RefutedOrInconsistent {
                        reason_code: "FACTORED_ASSUMPTIONS_CONTRADICTED".into(),
                        details: vec![fq.proposition_id.clone()],
                    },
                    0,
                    covered_scope,
                );
            }
            EpistemicVerdictStatus::UnknownUnobserved { .. } => {
                covered_scope.closure_complete = false;
                return build_receipt(
                    EpistemicVerdictStatus::UnknownUnobserved {
                        missing_premises: vec![format!("proposition:{}", fq.proposition_id)],
                    },
                    0,
                    covered_scope,
                );
            }
            EpistemicVerdictStatus::ConditionallySupported {
                unless_conditions: factored_unless,
                ..
            } => {
                covered_scope.closure_complete = false;
                let mut non_empty_idx = 0usize;
                for env in &prop_res.minimal_envs {
                    if env.is_empty() {
                        continue;
                    }
                    let atoms: Vec<String> = env.iter().cloned().collect();
                    unless_conditions.push(UnlessCondition {
                        condition_id: format!("unless:factored_env:{non_empty_idx}"),
                        description: format!(
                            "proposition '{}' holds assuming [{}]",
                            fq.proposition_id,
                            atoms.join(", ")
                        ),
                        distinguishing_field: Some(fq.proposition_id.clone()),
                    });
                    non_empty_idx += 1;
                }
                if factored_unless
                    .iter()
                    .any(|u| u.condition_id == "open_world_negation")
                {
                    unless_conditions.push(UnlessCondition {
                        condition_id: "unless:factored_open_world_negation".into(),
                        description: format!(
                            "negated subgoals for '{}' lack closed-world credential",
                            fq.proposition_id
                        ),
                        distinguishing_field: Some(fq.proposition_id.clone()),
                    });
                }
                if_observed.push(format!("factored_proposition:{}", fq.proposition_id));
            }
            EpistemicVerdictStatus::CertifiedInK
            | EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. } => {
                if_observed.push(format!("factored_proposition:{}", fq.proposition_id));
            }
        }
    }

    if !inputs.has_active_epoch {
        return build_receipt(
            EpistemicVerdictStatus::UnknownUnobserved {
                missing_premises: vec!["active_schema_epoch".into()],
            },
            0,
            covered_scope,
        );
    }

    append_world_unless_conditions(inputs, &mut unless_conditions);
    if unless_conditions.is_empty() {
        build_receipt(EpistemicVerdictStatus::CertifiedInK, 0, covered_scope)
    } else {
        covered_scope.closure_complete = false;
        let factored_unless_count = unless_conditions.len();
        build_receipt(
            EpistemicVerdictStatus::ConditionallySupported {
                unless_conditions,
                if_observed,
                covered_scope: covered_scope.clone(),
            },
            factored_unless_count,
            covered_scope,
        )
    }
}

/// 提取去重有序的 `sh:Violation` shape IRI 列表
pub fn collect_hard_violation_shapes(violations: &[ScopedShaclViolationDto]) -> Vec<String> {
    violations
        .iter()
        .filter(|v| v.severity == LO_SH_VIOLATION)
        .map(|v| v.shape_iri.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 在风洞候选上融合脱敏后的新增隐蔽世界硬违例（严禁写入未脱敏隐蔽 IRI）
pub fn derive_ripple_candidate_receipt(
    base: &EpistemicReceiptDto,
    shacl_violations: &[ScopedShaclViolationDto],
) -> EpistemicReceiptDto {
    let hard_violation_shapes = collect_hard_violation_shapes(shacl_violations);
    if !hard_violation_shapes.is_empty()
        && !matches!(
            base.verdict,
            EpistemicVerdictStatus::RefutedOrInconsistent { .. }
        )
    {
        let reason_code = if base.covered_scope.closure_complete {
            "REFUTED_IN_K"
        } else {
            "SHACL_HARD_VIOLATION"
        };
        return build_receipt(
            EpistemicVerdictStatus::RefutedOrInconsistent {
                reason_code: reason_code.into(),
                details: hard_violation_shapes,
            },
            0,
            base.covered_scope.clone(),
        );
    }
    base.clone()
}
