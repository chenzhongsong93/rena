//! Living Ontology L2 纯同步无网探索器窄协议契约（`rena-explorer/1` · WP-3 `#218`）。
//!
//! 严格红线：零业务硬编码、零 `rena-lo-verify` 依赖（`V` 泛型默认 `serde_json::Value`）、零网络回调。

use crate::clock::HybridTime;
use crate::lo_contract::{JsonTerm, LoRef};
use crate::wave2_contract::RippleQuadJson;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// 核外探索器窄协议版本标识。
pub const EXPLORER_PROTOCOL_V1: &str = "rena-explorer/1";

/// 仅限权威写提交兜底拦截时使用的固定脱敏令牌（只读/干跑事前投影永不产出）。
pub const OPAQUE_MANDATORY_POLICY_TOKEN: &str = "OPAQUE_MANDATORY_POLICY";

/// `BOUNDED_UNSAT` 五路正交根因分支枚举（对齐圆桌 `08` 定理 1 与 `mus-explorer-design.md`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsatDiagnosis5Way {
    CoreConflict,
    InitialStateUncontrollability,
    EnvelopeClipped,
    LatentPremiseGap,
    MechanismOrGoalGap,
}

/// 极小性数学保证等级（严禁混同精确 MUS 与启发式归因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MinimalityGuarantee {
    ExactOneMinimalMus,
    BoundedEnvelopeIrreducible,
    KnownHypergraphDominatorCut,
    UpperBoundConflictCore,
    HeuristicAttributionOnly,
}

/// 核外探索器允许提议的五维变更位点（映射至 `rena_lo_verify::ChangeSlot`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExplorerChangeSlot {
    #[serde(rename = "D0")]
    D0,
    #[serde(rename = "D1")]
    D1,
    #[serde(rename = "D2_evid")]
    D2Evid,
    #[serde(rename = "D2_trans")]
    D2Trans,
    #[serde(rename = "D3")]
    D3,
}

/// 结构化五路诊断汇总（支持多分支共现与已验证归纳不变式 ID）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsatDiagnosisSummaryDto {
    pub primary_branch: UnsatDiagnosis5Way,
    pub active_branches: BTreeSet<UnsatDiagnosis5Way>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_invariant_id: Option<String>,
}

/// 割集诚实作用域与可达边界声明（禁止将有界无解冒充无限步不可达）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutScopeBound {
    pub schema_epoch: u64,
    pub base_cursor: u64,
    pub evaluated_hypergraph_nodes: usize,
    pub evaluated_hypergraph_edges: usize,
    pub horizon_ticks: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_sim_time: Option<String>,
    pub horizon_is_business_deadline: bool,
    pub beam_width_complete: bool,
    pub budget_truncated: bool,
    pub certified_infinite_horizon_unreachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inductive_invariant_digest: Option<String>,
}

/// 线性守恒不变式单项权重（JSON 友好结构化数组，避免元组 Map Key 无法序列化）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WeightedStockTermDto {
    pub entity_iri: String,
    pub property_iri: String,
    pub weight_micros: i64,
}

/// 可机械核验的归纳不变式候选证书（零外部 SMT 依赖、`i128` 定点/符号闭合校验）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "invariant_kind", rename_all = "snake_case")]
pub enum InvariantCertificateSpec {
    LinearConservationUpperTrap {
        certificate_id: String,
        weighted_stocks: Vec<WeightedStockTermDto>,
        upper_bound_micros: i64,
    },
    MonotonePredicateTrap {
        certificate_id: String,
        forbidden_predicates: BTreeSet<(Option<String>, String)>,
        locked_predicates: BTreeSet<(Option<String>, String)>,
    },
    FiniteQuotientClosureTrap {
        certificate_id: String,
        projected_properties: Vec<(String, String)>,
        closed_abstract_states: BTreeSet<Vec<String>>,
    },
}

/// 瓶颈割集原子 DTO（只读/干跑经 RLS 事前投影，永不产出 `OpaquePolicyGuard`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "atom_kind", rename_all = "snake_case")]
pub enum MinimalCutAtomDto {
    HardShaclConstraint {
        shape_iri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path_iri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus_node: Option<JsonTerm>,
    },
    ActionPrecondition {
        action_schema_id: String,
        guard_label: String,
    },
    ResourceOrFlowBound {
        entity_iri: String,
        property_iri: String,
        bound_expr: String,
    },
    SrlRulePremise {
        rule_iri: String,
        stratum: usize,
        negated: bool,
    },
    OpaquePolicyGuard {
        redacted_guard_token: String,
    },
}

/// 出站（内核 -> 核外探索器）瓶颈诊断包。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplorerOutboundPacket {
    pub protocol: String,
    pub packet_id: String,
    pub dataset: String,
    #[serde(rename = "ref")]
    pub target_ref: LoRef,
    pub cursor: u64,
    pub schema_epoch: u64,
    pub clock: HybridTime,
    pub diagnosis_5way: UnsatDiagnosisSummaryDto,
    pub scope_bound: CutScopeBound,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimality_guarantee: Option<MinimalityGuarantee>,
    #[serde(default)]
    pub is_verified_one_minimal: bool,
    pub minimal_cut_atoms: Vec<MinimalCutAtomDto>,
    #[serde(default)]
    pub leave_one_out_witness_digests: Vec<String>,
    pub dominator_cut_atoms: Vec<String>,
    pub allowed_change_slots: Vec<ExplorerChangeSlot>,
}

/// 入站（核外探索器 -> 内核沙盒）提案包（Zero Direct Commit）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerInboundProposal<V = serde_json::Value> {
    pub protocol: String,
    pub proposal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_packet_id: Option<String>,
    #[serde(alias = "ref")]
    pub target_ref: LoRef,
    pub base_cursor: u64,
    pub base_epoch: u64,
    pub change_slot: ExplorerChangeSlot,
    #[serde(default)]
    pub adds: Vec<RippleQuadJson>,
    #[serde(default)]
    pub deletes: Vec<RippleQuadJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_schema_patch_trig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reencoded_goal_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inductive_invariant: Option<InvariantCertificateSpec>,
    #[serde(default)]
    pub distinguishing_expectations: Vec<String>,
    #[serde(default)]
    pub competing_explanations: Vec<String>,
    #[serde(default)]
    pub pending_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_spec: Option<V>,
    pub effective_cursor: u64,
}

/// 沙盒评估通过后指引的下一步受控晋升门。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextPromotionGate {
    Blocked,
    RequiresAuthorizedLoCommitCas,
    RequiresHoldoutAndEpochChangeProposal,
    RequiresPrincipalGoalRatification,
}

/// 瓶颈提取请求可选预算覆盖。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutBudgetRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hypergraph_nodes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dominator_iterations: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mus_oracle_calls: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_alloc_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_elapsed_ms: Option<u64>,
}

/// `POST /lo/bottleneck` 请求中可选声明的业务/机制候选约束原子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckCandidateConstraintDto {
    pub constraint_id: String,
    pub entity_iri: String,
    pub property_iri: String,
    pub bound_expr: String,
    #[serde(default)]
    pub rigidity: String,
}

/// `POST /lo/bottleneck` 与 MCP `lo_bottleneck` 统一请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckRequestDto {
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<LoRef>,
    pub goal_expr: String,
    #[serde(default)]
    pub candidate_constraints: Vec<BottleneckCandidateConstraintDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<CutBudgetRequestDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_is_business_deadline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inductive_invariant: Option<InvariantCertificateSpec>,
}
