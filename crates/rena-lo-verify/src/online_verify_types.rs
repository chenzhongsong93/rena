//! 在线确定性核验与风洞核验契约 DTO（由 `online_verify.rs` 统一导出）。

use crate::anti_self_licensing::{
    BackwardConeResult, DependencyGraphModel, FirewallDecision, ProposalMutation,
    ProtectedCorePredicates,
};
use crate::discrete_step::{TransitionEvalReport, TransitionEvalRequest};
use crate::fiber_certifier::{
    ChallengeWorld, FiberCertificationReport, FrozenChallengeFamily, HostObserverSpec,
};
use crate::l0_span_index::{L0SpanIndex, L0SpanRecord};
use crate::opponent_witness::{
    FrozenChallengeHistorySet, OpponentStrategySpec, OpponentWitnessReport, StrategyAssumptionTag,
};
use crate::pass2_types::{Pass2VerificationReceipt, Pass2VerificationRequest};
use crate::verdict::ScopeCoverageCredential;
use rena_rdf::term::Quad;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 可反序列化的逐点纤维核验输入 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineFiberCertInput {
    pub family: FrozenChallengeFamily,
    pub observer: HostObserverSpec,
    pub observed_record: BTreeMap<String, serde_json::Value>,
    pub coverage: ScopeCoverageCredential,
    #[serde(default)]
    pub depends_on_unverified_assumption: bool,
    #[serde(default)]
    pub candidate_injected_fields: BTreeSet<String>,
    #[serde(default)]
    pub candidate_submitted_world_ids: Option<BTreeSet<String>>,
    #[serde(default)]
    pub candidate_extra_worlds: Vec<ChallengeWorld>,
}

/// 在线 `POST /lo/verify` 与 MCP `lo_verify` 统一请求体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OnlineVerifyRequest {
    AntiSelfLicensing {
        proposal: Box<ProposalMutation>,
        protected: ProtectedCorePredicates,
        #[serde(default)]
        dependency_graph: DependencyGraphModel,
        #[serde(default)]
        fiber_certification: Option<Box<OnlineFiberCertInput>>,
    },
    Pass2Refutation {
        #[serde(default)]
        spans: Vec<L0SpanRecord>,
        request: Pass2VerificationRequest,
    },
    DiscreteTransition {
        request: TransitionEvalRequest,
    },
    OpponentWitness {
        frozen_set: FrozenChallengeHistorySet,
        strategy: OpponentStrategySpec,
        #[serde(default)]
        assumption_tags: Vec<StrategyAssumptionTag>,
    },
}

/// 在线 `POST /lo/verify` 与 MCP `lo_verify` 统一响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OnlineVerifyResponse {
    AntiSelfLicensing {
        decision: FirewallDecision,
        backward_cone: BackwardConeResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fiber_report: Option<FiberCertificationReport>,
        passed: bool,
    },
    Pass2Refutation {
        receipt: Pass2VerificationReceipt,
        passed: bool,
    },
    DiscreteTransition {
        report: TransitionEvalReport,
    },
    OpponentWitness {
        report: OpponentWitnessReport,
        passed: bool,
    },
}

/// `/lo/ripple` 可选反自证与逐点纤维门禁配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineRippleAntiSelfLicensingSpec {
    pub protected: ProtectedCorePredicates,
    #[serde(default)]
    pub dependency_graph: DependencyGraphModel,
    #[serde(default)]
    pub candidate_proposals: BTreeMap<String, ProposalMutation>,
    #[serde(default)]
    pub candidate_fiber_certifications: BTreeMap<String, OnlineFiberCertInput>,
}

/// `/lo/ripple` 可选 Pass-2 四通道反证追捕配置（支持 `pass2_enabled` 成对开关）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineRipplePass2Spec {
    #[serde(default)]
    pub pass2_enabled: bool,
    #[serde(default)]
    pub spans: Vec<L0SpanRecord>,
    #[serde(default)]
    pub default_request: Option<Pass2VerificationRequest>,
    #[serde(default)]
    pub per_candidate_requests: BTreeMap<String, Pass2VerificationRequest>,
}

/// `/lo/ripple` 可选多主体对手信息集可测性核验配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineRippleOpponentSpec {
    pub frozen_set: FrozenChallengeHistorySet,
    #[serde(default)]
    pub default_strategy: Option<OpponentStrategySpec>,
    #[serde(default)]
    pub per_candidate_strategies: BTreeMap<String, OpponentStrategySpec>,
    #[serde(default)]
    pub assumption_tags: Vec<StrategyAssumptionTag>,
}

/// `/lo/ripple` 请求级可选核验组合配置（缺省为零开销）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineRippleVerificationSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_self_licensing: Option<OnlineRippleAntiSelfLicensingSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass2_refutation: Option<OnlineRipplePass2Spec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opponent_witness: Option<OnlineRippleOpponentSpec>,
}

/// `/lo/ripple` 单个候选附带的在线核验回执
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RippleCandidateVerificationReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_self_licensing: Option<FirewallDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiber_report: Option<FiberCertificationReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass2_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass2_receipt: Option<Pass2VerificationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opponent_report: Option<OpponentWitnessReport>,
    pub vetoed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub veto_reasons: Vec<String>,
}

/// 预编译的风洞在线核验上下文（只建一次 `L0SpanIndex` 与纪元依赖图）
pub struct PreparedRippleVerification {
    pub spec: OnlineRippleVerificationSpec,
    pub merged_dependency_graph: DependencyGraphModel,
    pub epoch_prologues: Vec<Quad>,
    pub pass2_index: Option<L0SpanIndex>,
}
