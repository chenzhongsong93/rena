//! Pass-2 四通道反证追捕的数据契约、覆盖轴与结构化回执类型（`T-FINAL-09`）。

use crate::l0_span_index::CallerAuthContext;
use crate::verdict::EpistemicVerdictStatus;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Pass-2 四正交追捕通道
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pass2Channel {
    ChannelAExactKey,
    ChannelBFullLifecycle,
    ChannelCKeylessNeighbor,
    ChannelDUnresolvedExposure,
}

/// 单条证明路径反证判定状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathStatus {
    SurvivedCertified,
    RestoredAfterRevocation,
    RefutedActive,
    ConditionallyOpen,
}

/// 单条析取证明路径描述
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofPath {
    pub path_id: String,
    pub target_entities: BTreeSet<String>,
    #[serde(default)]
    pub time_windows: BTreeSet<String>,
    #[serde(default)]
    pub handlers: BTreeSet<String>,
    #[serde(default)]
    pub descriptors: BTreeSet<String>,
    #[serde(default)]
    pub refutation_event_cues: BTreeSet<String>,
    #[serde(default)]
    pub restoration_event_cues: BTreeSet<String>,
    #[serde(default)]
    pub lexical_anomaly_tokens: BTreeSet<String>,
}

impl ProofPath {
    /// 构造默认通用反证/恢复词法线索的路径描述
    pub fn with_defaults(path_id: impl Into<String>, target_entities: BTreeSet<String>) -> Self {
        Self {
            path_id: path_id.into(),
            target_entities,
            time_windows: BTreeSet::new(),
            handlers: BTreeSet::new(),
            descriptors: BTreeSet::new(),
            refutation_event_cues: BTreeSet::new(),
            restoration_event_cues: BTreeSet::new(),
            lexical_anomaly_tokens: BTreeSet::new(),
        }
    }

    pub(crate) fn effective_refutation_cues(&self) -> BTreeSet<String> {
        let mut cues: BTreeSet<String> =
            ["reverse", "revoke", "void", "cancel", "invalid", "forge"]
                .into_iter()
                .map(str::to_string)
                .collect();
        cues.extend(self.refutation_event_cues.iter().cloned());
        cues
    }

    pub(crate) fn effective_restoration_cues(&self) -> BTreeSet<String> {
        let mut cues: BTreeSet<String> = ["restore", "reinstate", "unvoid", "confirm_restore"]
            .into_iter()
            .map(str::to_string)
            .collect();
        cues.extend(self.restoration_event_cues.iter().cloned());
        cues
    }

    pub(crate) fn effective_lexical_anomalies(&self) -> BTreeSet<String> {
        let mut toks: BTreeSet<String> = [
            "冲正", "撤销", "作废", "撤回", "作罢", "红印", "洗", "篡改", "伪造", "reverse",
            "revoke", "void", "cancel", "invalid", "forge",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        toks.extend(self.lexical_anomaly_tokens.iter().cloned());
        toks
    }
}

/// Pass-2 检索配额控制（强制为非实体键通道 C/D 预留最小配额防挤爆）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pass2Budget {
    pub max_extra_spans: usize,
    pub min_non_key_quota: usize,
    pub max_recursion_depth: usize,
}

impl Default for Pass2Budget {
    fn default() -> Self {
        Self {
            max_extra_spans: 32,
            min_non_key_quota: 8,
            max_recursion_depth: 2,
        }
    }
}

/// 五个相互独立的覆盖观测轴
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageObservationAxes {
    pub in_slice: bool,
    pub authorized_sources_traversed: bool,
    pub index_coverage_complete: bool,
    pub entity_resolution_confirmed: bool,
    pub closure_credential_present: bool,
}

impl CoverageObservationAxes {
    /// 五轴全真凭据
    pub fn complete() -> Self {
        Self {
            in_slice: true,
            authorized_sources_traversed: true,
            index_coverage_complete: true,
            entity_resolution_confirmed: true,
            closure_credential_present: true,
        }
    }

    /// 是否全五轴均满足
    pub fn all_complete(&self) -> bool {
        self.in_slice
            && self.authorized_sources_traversed
            && self.index_coverage_complete
            && self.entity_resolution_confirmed
            && self.closure_credential_present
    }

    pub(crate) fn missing_descriptions(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if !self.in_slice {
            out.push((
                "axis_in_slice".into(),
                "当前结论关键支撑尚未全部落在请求切片内".into(),
            ));
        }
        if !self.authorized_sources_traversed {
            out.push((
                "axis_authorized_sources".into(),
                "尚存未遍历作用域或受限未展开源域".into(),
            ));
        }
        if !self.index_coverage_complete {
            out.push((
                "axis_index_coverage".into(),
                "L0 跨度倒排索引覆盖不完整".into(),
            ));
        }
        if !self.entity_resolution_confirmed {
            out.push((
                "axis_entity_resolution".into(),
                "待查别名或无键指代尚未完成实体消歧".into(),
            ));
        }
        if !self.closure_credential_present {
            out.push((
                "axis_closure_credential".into(),
                "缺少局部封闭性凭据，不可排除切片外反证".into(),
            ));
        }
        out
    }
}

/// Pass-2 反证追捕请求
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pass2VerificationRequest {
    pub claim_id: String,
    pub auth: CallerAuthContext,
    pub disjunctive_paths: Vec<ProofPath>,
    pub budget: Pass2Budget,
    pub coverage_axes: CoverageObservationAxes,
    #[serde(default)]
    pub covered_sources: BTreeSet<String>,
    #[serde(default)]
    pub covered_predicates: BTreeSet<String>,
}

/// 单条证明路径反证评估详情
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRefutationOutcome {
    pub path_id: String,
    pub status: PathStatus,
    pub supporting_evidence_spans: Vec<u64>,
    pub active_refutation_spans: Vec<u64>,
    pub restoration_spans: Vec<u64>,
    pub keyless_cue_spans: Vec<u64>,
}

/// Pass-2 反证追捕结构化回执
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pass2VerificationReceipt {
    pub claim_id: String,
    pub verdict: EpistemicVerdictStatus,
    pub path_outcomes: Vec<PathRefutationOutcome>,
    pub channel_hits: BTreeMap<Pass2Channel, Vec<u64>>,
    pub read_span_count: usize,
    pub key_channel_read_count: usize,
    pub non_key_channel_read_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
    #[serde(default)]
    pub unresolved_zones: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowest_cost_next_check: Option<String>,
    pub recursion_rounds_used: usize,
}
