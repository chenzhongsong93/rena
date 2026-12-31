//! 六态诚实认识论格、四级认识论资格阶梯与核验错误定义（`T-FINAL-07, T-FINAL-08`）。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// 四级认识论资格阶梯（护创新、严证成）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualificationLevel {
    L1OpenHypothesis,
    L2ConditionalWitness,
    L3KScopedCertified,
    L4AuthorizedEpochPromotion,
}

/// 预乘积熔断配额触发维度
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetTrigger {
    MaxActiveMechanisms,
    MaxExplicitAssumptions,
    MaxMinEnvsPerProp,
    MaxEnvRecordsPerReq,
    MaxAttemptedMerges,
    MaxProofNodes,
    MaxAllocBytes,
    MaxElapsedMs,
    MaxExtraSpans,
    MaxPass2Depth,
    MaxTransitionBranches,
    MaxMusOracleCalls,
    MaxHypergraphNodes,
}

/// 条件支持下的待排除反证或待核查条件
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnlessCondition {
    pub condition_id: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinguishing_field: Option<String>,
}

/// 局部封闭/覆盖凭据
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeCoverageCredential {
    pub closure_complete: bool,
    pub covered_sources: BTreeSet<String>,
    pub covered_predicates: BTreeSet<String>,
    pub valid_from_cursor: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// 同迹未辨识最小分歧世界对
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DivergingWorldPair {
    pub positive_world_id: String,
    pub negative_world_id: String,
    pub shared_authorized_observation: BTreeMap<String, serde_json::Value>,
}

/// 可切开剩余分歧的最低成本待查字段
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistinguishingField {
    pub field_name: String,
    pub acquisition_cost: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub positive_value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_value: Option<serde_json::Value>,
}

/// 六态诚实认识论格（严禁将未知/截断/未辨识折叠为肯定或零风险）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EpistemicVerdictStatus {
    CertifiedInK,
    ConditionallySupported {
        unless_conditions: Vec<UnlessCondition>,
        if_observed: Vec<String>,
        covered_scope: ScopeCoverageCredential,
    },
    UnidentifiedCompetingWorlds {
        diverging_pair: DivergingWorldPair,
        distinguishing_fields: Vec<DistinguishingField>,
    },
    UnknownUnobserved {
        missing_premises: Vec<String>,
    },
    TruncatedBudget {
        trigger: BudgetTrigger,
        consumed: u64,
        limit: u64,
        remaining_work: u64,
    },
    RefutedOrInconsistent {
        reason_code: String,
        details: Vec<String>,
    },
}

impl EpistemicVerdictStatus {
    /// 是否构成可发布的全称定论（仅 `CertifiedInK` 或完整覆盖 `REFUTED_IN_K` 为真）
    pub fn is_universal_assertion(&self) -> bool {
        matches!(self, Self::CertifiedInK)
            || matches!(
                self,
                Self::RefutedOrInconsistent { reason_code, .. } if reason_code == "REFUTED_IN_K"
            )
    }

    /// 映射到对应认识论资格上限
    pub fn qualification_level(&self) -> QualificationLevel {
        match self {
            Self::CertifiedInK => QualificationLevel::L3KScopedCertified,
            Self::ConditionallySupported { .. } | Self::UnidentifiedCompetingWorlds { .. } => {
                QualificationLevel::L2ConditionalWitness
            }
            Self::UnknownUnobserved { .. }
            | Self::TruncatedBudget { .. }
            | Self::RefutedOrInconsistent { .. } => QualificationLevel::L1OpenHypothesis,
        }
    }
}

/// 核验微内核结构化错误
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VerifyError {
    #[error("duplicate {kind} id: {id}")]
    DuplicateId { kind: &'static str, id: String },
    #[error("unknown {kind} reference: {id}")]
    UnknownReference { kind: &'static str, id: String },
    #[error("invalid input at {pointer}: {message}")]
    InvalidInput { pointer: String, message: String },
    #[error("tampered frozen challenge family: {0}")]
    TamperedChallengeFamily(String),
}
