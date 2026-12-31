//! 持久稀疏账本 `urn:rena:lo:ledger`、Quine–Duhem 残差对账与 `EpochChangeProposal` 契约（WP-4 `#219`）。
//!
//! 全部控制面与账本类型/谓词严格位于私有命名空间 `urn:rena:lo:sys#`，绝不写入公共 `rmeta.ttl`。

use crate::i128_wire;
use crate::lo_contract::JsonTerm;
use serde::{de, Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

// --- `urn:rena:lo:ledger` 私有系统类型与谓词 (`urn:rena:lo:sys#`) ---
pub const LO_SYS_LEDGER_HEADER: &str = "urn:rena:lo:sys#LedgerHeader";
pub const LO_SYS_LEDGER_GENERATION: &str = "urn:rena:lo:sys#ledgerGeneration";
pub const LO_SYS_BOUND_EPOCH: &str = "urn:rena:lo:sys#boundEpoch";
pub const LO_SYS_VERIFIED_FACT: &str = "urn:rena:lo:sys#VerifiedFact";
pub const LO_SYS_PROP_KEY: &str = "urn:rena:lo:sys#propKey";
pub const LO_SYS_MECHANISM_RECORD: &str = "urn:rena:lo:sys#MechanismRecord";
pub const LO_SYS_MECH_VERSION: &str = "urn:rena:lo:sys#mechVersion";
pub const LO_SYS_MECH_ACTIVE: &str = "urn:rena:lo:sys#mechActive";
pub const LO_SYS_DESCRIPTION: &str = "urn:rena:lo:sys#description";
pub const LO_SYS_ASSUMPTION_ATOM: &str = "urn:rena:lo:sys#AssumptionAtom";
pub const LO_SYS_ASSUMPTION_SOURCE: &str = "urn:rena:lo:sys#assumptionSource";
pub const LO_SYS_UNDER_MECHANISM: &str = "urn:rena:lo:sys#underMechanism";
pub const LO_SYS_AND_OR_EDGE: &str = "urn:rena:lo:sys#AndOrEdge";
pub const LO_SYS_TARGET_PROP: &str = "urn:rena:lo:sys#targetProp";
pub const LO_SYS_REQUIRES_PROP: &str = "urn:rena:lo:sys#requiresProp";
pub const LO_SYS_REQUIRES_ASSUMPTION: &str = "urn:rena:lo:sys#requiresAssumption";
pub const LO_SYS_NEGATES_PROP: &str = "urn:rena:lo:sys#negatesProp";
pub const LO_SYS_NEGATION_CLOSED: &str = "urn:rena:lo:sys#negationClosed";
pub const LO_SYS_NOGOOD_SET: &str = "urn:rena:lo:sys#NogoodSet";
pub const LO_SYS_NOGOOD_ASSUMPTION: &str = "urn:rena:lo:sys#nogoodAssumption";
pub const LO_SYS_REASON: &str = "urn:rena:lo:sys#reason";
pub const LO_SYS_PREDICTION_RECEIPT: &str = "urn:rena:lo:sys#PredictionReceipt";
pub const LO_SYS_TARGET_REF: &str = "urn:rena:lo:sys#targetRef";
pub const LO_SYS_TARGET_SUBJECT: &str = "urn:rena:lo:sys#targetSubject";
pub const LO_SYS_EXPECTATION_SPEC_JSON: &str = "urn:rena:lo:sys#expectationSpecJson";
pub const LO_SYS_TOLERANCE_MICROS: &str = "urn:rena:lo:sys#toleranceMicros";
pub const LO_SYS_UNIT_IRI: &str = "urn:rena:lo:sys#unitIri";
pub const LO_SYS_DUE_AT_CURSOR: &str = "urn:rena:lo:sys#dueAtCursor";
pub const LO_SYS_DEPENDS_ON_ASSUMPTION: &str = "urn:rena:lo:sys#dependsOnAssumption";
pub const LO_SYS_RECEIPT_STATUS: &str = "urn:rena:lo:sys#receiptStatus";
pub const LO_SYS_OBSERVED_PAYLOAD_JSON: &str = "urn:rena:lo:sys#observedPayloadJson";
pub const LO_SYS_OBSERVED_VALUE_MICROS: &str = "urn:rena:lo:sys#observedValueMicros";
pub const LO_SYS_RESIDUAL_DELTA_MICROS: &str = "urn:rena:lo:sys#residualDeltaMicros";
pub const LO_SYS_COMPETING_RESIDUAL_NOTE: &str = "urn:rena:lo:sys#CompetingResidualNote";
pub const LO_SYS_FOR_RECEIPT: &str = "urn:rena:lo:sys#forReceipt";
pub const LO_SYS_ATTRIBUTION_KIND: &str = "urn:rena:lo:sys#attributionKind";
pub const LO_SYS_CANDIDATE_MECHANISM: &str = "urn:rena:lo:sys#candidateMechanism";
pub const LO_SYS_NOTE: &str = "urn:rena:lo:sys#note";
pub const LO_SYS_CLOSURE_COMPLETE: &str = "urn:rena:lo:sys#closureComplete";
pub const LO_SYS_INVALIDATED_REASON: &str = "urn:rena:lo:sys#invalidatedReason";

// --- `urn:rena:lo:proposals` 私有系统类型与谓词 (`urn:rena:lo:sys#`) ---
pub const LO_SYS_EPOCH_CHANGE_PROPOSAL: &str = "urn:rena:lo:sys#EpochChangeProposal";
pub const LO_SYS_PROPOSAL_STATUS: &str = "urn:rena:lo:sys#proposalStatus";
pub const LO_SYS_BASE_EPOCH: &str = "urn:rena:lo:sys#baseEpoch";
pub const LO_SYS_TRAIN_RESIDUAL: &str = "urn:rena:lo:sys#trainResidual";
pub const LO_SYS_HOLDOUT_RECEIPT: &str = "urn:rena:lo:sys#holdoutReceipt";
pub const LO_SYS_SCHEMA_PATCH_TRIG: &str = "urn:rena:lo:sys#schemaPatchTrig";
pub const LO_SYS_PATCH_SHA256: &str = "urn:rena:lo:sys#patchSha256";
pub const LO_SYS_HOLDOUT_REPORT_JSON: &str = "urn:rena:lo:sys#holdoutReportJson";
pub const LO_SYS_HOLDOUT_DIGEST: &str = "urn:rena:lo:sys#holdoutDigest";
pub const LO_SYS_PROPOSER_PRINCIPAL: &str = "urn:rena:lo:sys#proposerPrincipal";
pub const LO_SYS_APPROVER_PRINCIPAL: &str = "urn:rena:lo:sys#approverPrincipal";
pub const LO_SYS_ACTIVATED_EPOCH: &str = "urn:rena:lo:sys#activatedEpoch";
pub const LO_SYS_CAPABILITY_REQS_JSON: &str = "urn:rena:lo:sys#capabilityReqsJson";
pub const LO_SYS_REJECTION_REASON: &str = "urn:rena:lo:sys#rejectionReason";
pub const LO_SYS_PROPOSED_AT_MS: &str = "urn:rena:lo:sys#proposedAtMs";
pub const LO_SYS_COMPETING_MECHANISM_IRI: &str = "urn:rena:lo:sys#competingMechanismIri";

// --- 局部 IRI 命名空间前缀（per-dataset 自包含，S2） ---
pub const LO_LEDGER_HEADER_PREFIX: &str = "urn:rena:lo:ledger:header:";
pub const LO_LEDGER_FACT_PREFIX: &str = "urn:rena:lo:ledger:fact:";
pub const LO_LEDGER_MECH_PREFIX: &str = "urn:rena:lo:ledger:mech:";
pub const LO_LEDGER_ASSUMP_PREFIX: &str = "urn:rena:lo:ledger:assump:";
pub const LO_LEDGER_EDGE_PREFIX: &str = "urn:rena:lo:ledger:edge:";
pub const LO_LEDGER_NOGOOD_PREFIX: &str = "urn:rena:lo:ledger:nogood:";
pub const LO_LEDGER_RECEIPT_PREFIX: &str = "urn:rena:lo:ledger:receipt:";
pub const LO_LEDGER_RESIDUAL_PREFIX: &str = "urn:rena:lo:ledger:residual:";
pub const LO_PROPOSALS_ITEM_PREFIX: &str = "urn:rena:lo:proposals:item:";

/// `EpochChangeProposal` 演进状态机枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpochProposalStatus {
    Proposed,
    HoldoutVerified,
    ApprovedAndActivated,
    Rejected,
    Superseded,
}

impl EpochProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::HoldoutVerified => "holdout_verified",
            Self::ApprovedAndActivated => "approved_and_activated",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "proposed" => Some(Self::Proposed),
            "holdout_verified" => Some(Self::HoldoutVerified),
            "approved_and_activated" => Some(Self::ApprovedAndActivated),
            "rejected" => Some(Self::Rejected),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// 确定性观测预期规格（连续量统一 `10^-6` 定点 `i128`，消除跨平台 `f64` 漂移）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "expectation_kind", rename_all = "snake_case")]
pub enum ObservationExpectation {
    ExactTerm {
        predicate_iri: String,
        expected: JsonTerm,
    },
    NumericBandMicros {
        predicate_iri: String,
        #[serde(with = "i128_wire")]
        target_micros: i128,
        #[serde(with = "i128_wire")]
        tolerance_micros: i128,
        unit_iri: String,
    },
}

impl<'de> Deserialize<'de> for ObservationExpectation {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            expectation_kind: String,
            predicate_iri: String,
            #[serde(default)]
            expected: Option<JsonTerm>,
            #[serde(default, with = "i128_wire::opt")]
            target_micros: Option<i128>,
            #[serde(default, with = "i128_wire::opt")]
            tolerance_micros: Option<i128>,
            #[serde(default)]
            unit_iri: Option<String>,
        }
        let raw = Raw::deserialize(d)?;
        match raw.expectation_kind.as_str() {
            "exact_term" => Ok(Self::ExactTerm {
                predicate_iri: raw.predicate_iri,
                expected: raw
                    .expected
                    .ok_or_else(|| de::Error::missing_field("expected"))?,
            }),
            "numeric_band_micros" => Ok(Self::NumericBandMicros {
                predicate_iri: raw.predicate_iri,
                target_micros: raw
                    .target_micros
                    .ok_or_else(|| de::Error::missing_field("target_micros"))?,
                tolerance_micros: raw
                    .tolerance_micros
                    .ok_or_else(|| de::Error::missing_field("tolerance_micros"))?,
                unit_iri: raw
                    .unit_iri
                    .ok_or_else(|| de::Error::missing_field("unit_iri"))?,
            }),
            other => Err(de::Error::unknown_variant(
                other,
                &["exact_term", "numeric_band_micros"],
            )),
        }
    }
}

impl ObservationExpectation {
    pub fn predicate_iri(&self) -> &str {
        match self {
            Self::ExactTerm { predicate_iri, .. }
            | Self::NumericBandMicros { predicate_iri, .. } => predicate_iri,
        }
    }
}

/// Quine–Duhem 残差前置三路分诊归因类别（禁跳过前两路直接归咎全局机制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidualAttributionKind {
    AuxiliaryAssumptionOrSliceGap,
    ObservationAnomalyOrUnitMismatch,
    CompetingMechanismDivergence,
}

impl ResidualAttributionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuxiliaryAssumptionOrSliceGap => "auxiliary_assumption_or_slice_gap",
            Self::ObservationAnomalyOrUnitMismatch => "observation_anomaly_or_unit_mismatch",
            Self::CompetingMechanismDivergence => "competing_mechanism_divergence",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "auxiliary_assumption_or_slice_gap" => Some(Self::AuxiliaryAssumptionOrSliceGap),
            "observation_anomaly_or_unit_mismatch" => Some(Self::ObservationAnomalyOrUnitMismatch),
            "competing_mechanism_divergence" => Some(Self::CompetingMechanismDivergence),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPredictionReceiptDto {
    pub receipt_id: String,
    pub target_ref: String,
    pub target_subject_iri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism_id: Option<String>,
    pub expectation: ObservationExpectation,
    #[serde(default)]
    pub dependent_assumptions: Vec<String>,
    pub recorded_at_cursor: u64,
    pub due_at_cursor: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closure_complete: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "i128_wire::opt"
    )]
    pub observed_value_micros: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_payload_json: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "i128_wire::opt"
    )]
    pub residual_delta_micros: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedResidualNoteDto {
    pub residual_id: String,
    pub receipt_id: String,
    pub recorded_at_cursor: u64,
    pub attribution_kind: ResidualAttributionKind,
    #[serde(default)]
    pub candidate_mechanism_ids: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "i128_wire::opt"
    )]
    pub observed_value_micros: Option<i128>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "i128_wire::opt"
    )]
    pub residual_delta_micros: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_payload_json: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerQueryResponseDto {
    pub dataset: String,
    pub ref_slug: String,
    pub ledger_generation: u64,
    pub schema_epoch: u64,
    pub cursor: u64,
    pub mechanism_count: usize,
    pub assumption_count: usize,
    pub edge_count: usize,
    pub nogood_count: usize,
    pub verified_fact_count: usize,
    pub receipts: Vec<PersistedPredictionReceiptDto>,
    pub residuals: Vec<PersistedResidualNoteDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptInputDto {
    pub receipt_id: String,
    pub target_subject_iri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism_id: Option<String>,
    pub expectation: ObservationExpectation,
    #[serde(default)]
    pub dependent_assumptions: Vec<String>,
    pub due_at_cursor: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closure_complete: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordReceiptRequestDto {
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    pub receipt: ReceiptInputDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordReceiptResponseDto {
    pub ledger_generation: u64,
    pub receipt_id: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileLedgerRequestDto {
    pub receipt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    pub observed_at_cursor: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "i128_wire::opt"
    )]
    pub observed_value_micros: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_term: Option<JsonTerm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_iri: Option<String>,
    #[serde(default)]
    pub candidate_mechanism_ids: Vec<String>,
    #[serde(default)]
    pub observation_anomaly: bool,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileLedgerResponseDto {
    pub ledger_generation: u64,
    pub receipt_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_kind: Option<ResidualAttributionKind>,
    pub verified_facts_mutated: bool,
    pub active_epoch_mutated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_recorded: Option<PersistedResidualNoteDto>,
}

/// 提案能力需求 DTO（解耦 `rena-lo-spi` 与 `rena-world-kernel`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalCapabilityReqDto {
    pub delta_id: String,
    #[serde(default)]
    pub required_by_verb: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub touched_security_scopes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldoutSampleErrorDto {
    pub receipt_id: String,
    pub recorded_at_cursor: u64,
    #[serde(with = "i128_wire")]
    pub base_abs_error_micros: i128,
    #[serde(with = "i128_wire")]
    pub candidate_abs_error_micros: i128,
    #[serde(with = "i128_wire")]
    pub tolerance_micros: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldoutValidationReportDto {
    pub base_epoch: u64,
    pub patch_sha256: String,
    #[serde(with = "i128_wire")]
    pub base_total_error_micros: i128,
    #[serde(with = "i128_wire")]
    pub candidate_total_error_micros: i128,
    pub post_inference_shacl_violations: usize,
    pub fiber_certified: bool,
    #[serde(default)]
    pub samples: Vec<HoldoutSampleErrorDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochChangeProposalDto {
    pub proposal_id: String,
    pub base_epoch: u64,
    pub status: EpochProposalStatus,
    pub valid_from_cursor: u64,
    #[serde(default)]
    pub train_residual_ids: Vec<String>,
    #[serde(default)]
    pub holdout_receipt_ids: Vec<String>,
    #[serde(default)]
    pub competing_mechanism_iris: Vec<String>,
    pub schema_delta_trig: String,
    pub patch_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_report: Option<HoldoutValidationReportDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_evidence_digest: Option<String>,
    #[serde(default)]
    pub capability_reqs: Vec<ProposalCapabilityReqDto>,
    pub proposed_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
    pub proposed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitEpochProposalRequestDto {
    pub proposal_id: String,
    pub base_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    pub valid_from_cursor: u64,
    #[serde(default)]
    pub train_residual_ids: Vec<String>,
    #[serde(default)]
    pub holdout_receipt_ids: Vec<String>,
    #[serde(default)]
    pub competing_mechanism_iris: Vec<String>,
    pub schema_delta_trig: String,
    #[serde(default)]
    pub capability_reqs: Vec<ProposalCapabilityReqDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateHoldoutRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    #[serde(default)]
    pub require_fiber_certification: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiber_check_json: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveEpochProposalRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_base_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_patch_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveEpochProposalResponseDto {
    pub proposal_id: String,
    pub status: EpochProposalStatus,
    pub previous_epoch: u64,
    pub new_epoch: u64,
    pub activated_at_state_gen: u64,
    pub ledger_generation: u64,
    pub historical_epochs_mutated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectEpochProposalRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_ledger_generation: Option<u64>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEpochProposalsResponseDto {
    pub dataset: String,
    pub ledger_generation: u64,
    pub proposals: Vec<EpochChangeProposalDto>,
}
