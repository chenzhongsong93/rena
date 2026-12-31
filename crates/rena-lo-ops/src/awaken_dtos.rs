//! Living Ontology v2 `/lo/awaken` 与 `OP2`/`OP5` 纯线缆序列化 DTO。

use rena_lo_spi::{
    lo_bad_req, AblateParam, AuthorityMode, ExposureFanoutCapEntry, JsonTerm, JsonTripleTerm,
    LoError, LoRef, ParetoEvaluationMode, ParetoPreferenceSpec, RippleCandidateInput,
    RippleClusterDto, RippleMetaDto, ScopedShaclViolationDto, Truth4,
};
use rena_lo_verify::epistemic_receipt::{EpistemicReceiptDto, FactoredHypothesisQuery};
use rena_lo_verify::online_verify_types::{
    OnlineRippleVerificationSpec, RippleCandidateVerificationReceipt,
};
use rena_lo_verify::verdict::VerifyError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_MAX_SIGNALS: usize = 32;
pub const DEFAULT_MAX_DORMANT_NODES: usize = 16;
pub const DEFAULT_MAX_BRIDGES: usize = 8;

pub const fn default_max_signals() -> usize {
    DEFAULT_MAX_SIGNALS
}

pub const fn default_max_dormant() -> usize {
    DEFAULT_MAX_DORMANT_NODES
}

pub const fn default_max_bridges() -> usize {
    DEFAULT_MAX_BRIDGES
}

/// 在线 JSON 化的负向守卫摘要
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegativeGuardDto {
    pub ground_only: bool,
    pub description: String,
}

/// 在线 JSON 化的 FILTER / 时态 / GROUP 守卫摘要
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterGuardDto {
    pub kind: String,
    pub expression: String,
    pub satisfied: bool,
}

/// 在线 JSON 化的递归证明链节点（零 TriG 解析税）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SrlProofNodeDto {
    Asserted {
        triple: JsonTripleTerm,
    },
    DataBlock {
        triple: JsonTripleTerm,
    },
    Derived {
        triple: JsonTripleTerm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_id: Option<String>,
        stratum: usize,
        round: u32,
        bindings: BTreeMap<String, JsonTerm>,
        premises: Vec<SrlProofNodeDto>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        negative_guards: Vec<NegativeGuardDto>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filter_guards: Vec<FilterGuardDto>,
    },
    CycleRef {
        triple: JsonTripleTerm,
    },
    DepthTruncated {
        triple: JsonTripleTerm,
    },
    RecordMissing {
        triple: JsonTripleTerm,
    },
}

/// 单条信号推导项（含显著度、规则溯源与完整证明树）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalItemDto {
    pub signal_predicate: String,
    pub top_dimension: String,
    pub triple: JsonTripleTerm,
    pub salience: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub proof_path: SrlProofNodeDto,
}

/// 按顶层 `rmeta:signal` 子维度分面聚合的结果（绝不合并为黑箱总分）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalFacetDto {
    pub dimension: String,
    pub salience_sum: f64,
    pub signals: Vec<SignalItemDto>,
}

/// `OP2` 诚实截断与熔断记录（物理区分算法硬上限与展示预算裁剪）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Op2Truncations {
    pub proof_truncated: bool,
    pub signals_capped: bool,
    #[serde(default)]
    pub srl_compute_capped: bool,
    pub not_rules_suspended_by_fanout_cap: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspended_rule_iris: Vec<String>,
}

/// 桥梁路径中的单条连接边
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgeEdgeDto {
    pub from: String,
    pub predicate: String,
    pub to: String,
    pub weight: f64,
}

/// `focus ↔ target_anchors` 2–4 跳双向 Meet-in-the-Middle 暗线桥梁
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DualFocusBridgeDto {
    pub focus_seed: String,
    pub target_anchor: String,
    pub hop_count: usize,
    pub score: f64,
    pub nodes: Vec<String>,
    pub edges: Vec<BridgeEdgeDto>,
}

/// 长期静默召回实体条目（结合 PPR 权重与游标陈旧度增益）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DormantNodeDto {
    pub iri: String,
    pub score: f64,
    pub ppr_focus: f64,
    pub ppr_target: f64,
    pub staleness_gain: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cursor: Option<u64>,
}

/// `OP5` 截断标志（物理区分算法 Beam 剪枝与展示预算裁剪）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Op5Truncations {
    pub ppr_bridges_capped: bool,
    pub dormant_nodes_capped: bool,
    #[serde(default)]
    pub ppr_beam_pruned: bool,
}

/// 信号分面过滤参数
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwakenFacetsFilter {
    #[serde(default)]
    pub include: BTreeSet<String>,
    #[serde(default)]
    pub exclude: BTreeSet<String>,
}

/// 唤醒输出条数预算（仅约束最终展示条数，绝不修改语义计算）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwakenBudget {
    #[serde(default = "default_max_signals")]
    pub max_signals: usize,
    #[serde(default = "default_max_dormant")]
    pub max_dormant_nodes: usize,
    #[serde(default = "default_max_bridges")]
    pub max_bridges: usize,
}

impl Default for AwakenBudget {
    fn default() -> Self {
        Self {
            max_signals: DEFAULT_MAX_SIGNALS,
            max_dormant_nodes: DEFAULT_MAX_DORMANT_NODES,
            max_bridges: DEFAULT_MAX_BRIDGES,
        }
    }
}

/// `POST /lo/awaken` 统一在线 JSON 请求
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AwakenRequest {
    #[serde(default)]
    pub focus: Vec<String>,
    #[serde(default)]
    pub target_anchors: Vec<String>,
    #[serde(default)]
    pub perspectives: Vec<String>,
    #[serde(default)]
    pub cursor: u64,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_target: Option<LoRef>,
    #[serde(default)]
    pub facets: AwakenFacetsFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_by: Option<String>,
    #[serde(default)]
    pub budget: AwakenBudget,
    #[serde(default)]
    pub include_open_facts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ablate: Option<AblateParam>,
    /// 单角色隔离调用者视角 IRI（若由网关注入或请求显式限定，严禁泄露客观真值与其他角色势差）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_scope_actor: Option<String>,
    /// 可选请求级因式假设依赖查询（严格受预乘积配额保护并生成 `UNLESS` / 截断回执）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factored_hypotheses: Option<FactoredHypothesisQuery>,
    /// 可选请求级游标陈旧度加权系数（有限值 `[0.0, 4.0]`，缺省 `1.0`，作用于 `OP5` Top-K 截断前）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness_weight: Option<f64>,
    /// 可选请求级兜底陈旧度窗口（游标跨度；实例或类级 `rmeta:stalenessWindow` 优先）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness_window_cursors: Option<u64>,
}

/// 单条信念四值真值项
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeliefTruthEntryDto {
    pub triple: JsonTripleTerm,
    pub truth_value: Truth4,
}

/// 单个认知视角的蒙眼投影摘要
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpistemicPerspectiveViewDto {
    pub perspective_iri: String,
    pub exposed_peers: Vec<String>,
    pub visible_triple_count: usize,
    pub beliefs: Vec<BeliefTruthEntryDto>,
}

/// 多算子交叉收敛实体项（命中 `>= 2` 个独立算子）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvergenceItemDto {
    pub entity_iri: String,
    pub operators: Vec<String>,
}

/// 融合唤醒元数据回执
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwakenMetaDto {
    pub dataset: String,
    pub dataset_generation: u64,
    pub effective_state_generation: u64,
    pub schema_epoch: u64,
    pub cursor: u64,
    pub authority_mode: AuthorityMode,
    pub graph_generations: BTreeMap<String, u64>,
    pub cache_hit: bool,
    pub ablation_active: bool,
    pub ablation_mask_bits: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_actor: Option<String>,
}

/// 融合唤醒诚实截断与熔断标志（严格分离算法计算剪枝与展示预算裁剪）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwakenTruncations {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposure_fanout_capped: Vec<ExposureFanoutCapEntry>,
    pub not_rules_suspended_by_fanout_cap: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspended_rule_iris: Vec<String>,
    pub proof_truncated: bool,
    pub signals_capped: bool,
    pub ppr_bridges_capped: bool,
    pub dormant_nodes_capped: bool,
    #[serde(default)]
    pub srl_compute_capped: bool,
    #[serde(default)]
    pub ppr_beam_pruned: bool,
    #[serde(default)]
    pub display_budget_truncated: bool,
    #[serde(default)]
    pub unscoped_naked_triples_skipped: usize,
}

pub const MAX_RIPPLE_CANDIDATES: usize = 8;

/// `/lo/verify` 错误转译为稳定 `LoError`
pub fn verify_err_to_lo_error(err: VerifyError) -> LoError {
    let code = match err {
        VerifyError::TamperedChallengeFamily(_) => "TAMPERED_CHALLENGE_FAMILY",
        VerifyError::DuplicateId { .. } => "VERIFY_DUPLICATE_ID",
        VerifyError::UnknownReference { .. } => "VERIFY_UNKNOWN_REFERENCE",
        VerifyError::InvalidInput { .. } => "VERIFY_INVALID_INPUT",
    };
    lo_bad_req(
        "/verify",
        code,
        err.to_string(),
        "valid online verify payload",
    )
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RippleRequest {
    #[serde(rename = "ref", default)]
    pub ref_target: Option<LoRef>,
    #[serde(default)]
    pub focus: Vec<String>,
    #[serde(default)]
    pub target_anchors: Vec<String>,
    #[serde(default)]
    pub perspectives: Vec<String>,
    #[serde(default)]
    pub cursor: u64,
    #[serde(default)]
    pub include_open_facts: bool,
    #[serde(default)]
    pub facets: AwakenFacetsFilter,
    #[serde(default)]
    pub ablate: Option<AblateParam>,
    #[serde(default)]
    pub caller_scope_actor: Option<String>,
    #[serde(default)]
    pub rank_by: Option<String>,
    #[serde(default)]
    pub budget: AwakenBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factored_hypotheses: Option<FactoredHypothesisQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferences: Option<ParetoPreferenceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<OnlineRippleVerificationSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness_window_cursors: Option<u64>,
    #[serde(default)]
    pub candidates: Vec<RippleCandidateInput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RippleCandidateOutcomeDto {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub cluster_id: String,
    pub conforms: bool,
    pub hard_violation_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shacl_violations: Vec<ScopedShaclViolationDto>,
    pub added_signal_count: usize,
    pub withdrawn_signal_count: usize,
    pub epistemic_gap_delta: isize,
    pub convergence_delta: isize,
    pub facet_deltas: BTreeMap<String, f64>,
    pub facet_totals: BTreeMap<String, f64>,
    pub convergences: Vec<ConvergenceItemDto>,
    pub signal_facets: Vec<SignalFacetDto>,
    pub dual_focus_bridge_count: usize,
    pub dormant_node_count: usize,
    #[serde(default)]
    pub epistemic_receipt: EpistemicReceiptDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_receipt: Option<RippleCandidateVerificationReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RippleResponse {
    pub meta: RippleMetaDto,
    pub base_conforms: bool,
    pub base_signal_count: usize,
    pub base_epistemic_gap_count: usize,
    pub base_convergence_count: usize,
    #[serde(default)]
    pub base_epistemic_receipt: EpistemicReceiptDto,
    pub pareto_mode: ParetoEvaluationMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_infeasible_ids: Vec<String>,
    pub candidates: Vec<RippleCandidateOutcomeDto>,
    pub clusters: Vec<RippleClusterDto>,
    pub pareto_frontier: Vec<String>,
}
