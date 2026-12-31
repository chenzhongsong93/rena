//! Living Ontology v2 Wave 3 公共契约 DTO 与 `OpenQuotaConfig`。
//!
//! 架构护栏：
//! - 严禁包含任何上层导演曝光编排标识或业务词硬编码；
//! - 严格落实 Carbon B4 (`max_archived_open_slots = 8_192`)。

use crate::lo_contract::{JsonTerm, JsonTripleTerm};
use crate::wave2_contract::RippleQuadJson;
use rena_rdf::term::Quad;
use serde::{Deserialize, Serialize};

/// 开放槽位与 `:open_facts` 配额策略（Carbon B4：`max_archived_open_slots = 8_192`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenQuotaConfig {
    pub max_active_open_slots: usize,
    pub max_archived_open_slots: usize,
    pub max_open_facts_entries: usize,
    pub schema_growth_threshold: u64,
}

impl Default for OpenQuotaConfig {
    fn default() -> Self {
        Self {
            max_active_open_slots: 1_024,
            max_archived_open_slots: 8_192,
            max_open_facts_entries: 16_384,
            schema_growth_threshold: 3,
        }
    }
}

impl OpenQuotaConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_active_open_slots == 0 || self.max_active_open_slots > 65_536 {
            return Err("max_active_open_slots must be in 1..=65536".into());
        }
        if self.max_archived_open_slots == 0 || self.max_archived_open_slots > 131_072 {
            return Err("max_archived_open_slots must be in 1..=131072".into());
        }
        if self.max_open_facts_entries == 0 || self.max_open_facts_entries > 262_144 {
            return Err("max_open_facts_entries must be in 1..=262144".into());
        }
        if self.schema_growth_threshold == 0 || self.schema_growth_threshold > 1_000 {
            return Err("schema_growth_threshold must be in 1..=1000".into());
        }
        Ok(())
    }
}

/// 开放槽位完整生命周期状态（Carbon B4：`Active / Collapsed / Contradicted / Forced` 全态受 `:reconcile` 管理）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenLifecycleStatus {
    Active,
    Collapsed,
    Contradicted,
    Forced,
    Archived,
}

impl OpenLifecycleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Collapsed => "collapsed",
            Self::Contradicted => "contradicted",
            Self::Forced => "forced",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "collapsed" => Some(Self::Collapsed),
            "contradicted" => Some(Self::Contradicted),
            "forced" => Some(Self::Forced),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }

    pub fn is_reconcilable(self) -> bool {
        matches!(
            self,
            Self::Active | Self::Collapsed | Self::Contradicted | Self::Forced
        )
    }
}

/// 受管开放槽位内部持久记录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSlotRecord {
    pub slot_iri: String,
    pub about: JsonTerm,
    pub on_property: String,
    pub candidates: Vec<JsonTerm>,
    pub keep_open: usize,
    pub collapse_guard: Option<String>,
    pub entangled_with: Vec<String>,
    pub status: OpenLifecycleStatus,
    pub created_cursor: u64,
    pub collapsed_value: Option<JsonTerm>,
    pub collapsed_cursor: Option<u64>,
    pub archived_cursor: Option<u64>,
}

/// `OP4` 单个被剔除候选及其精确可解释证据链
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EliminatedCandidateDto {
    pub candidate: JsonTerm,
    pub tier: String,
    pub reason_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_triple: Option<JsonTripleTerm>,
}

/// `POST /lo/awaken` -> `open_slots` 结构化坍缩菜单 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollapseMenuDto {
    pub slot_iri: String,
    pub about: JsonTerm,
    pub on_property: String,
    pub status: OpenLifecycleStatus,
    pub keep_open: usize,
    pub remaining_candidates: Vec<JsonTerm>,
    pub eliminated_candidates: Vec<EliminatedCandidateDto>,
    /// 纯结构候选剔除比值（整数基点 `0..=10000`：`eliminated * 10000 / total`）
    pub elimination_ratio_bp: u32,
    pub forced: bool,
    pub exhausted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entangled_with: Vec<String>,
}

/// `OP3` 作用域化 SHACL 增量校验违例 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedShaclViolationDto {
    pub shape_iri: String,
    pub focus_node: JsonTerm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
    pub severity: String,
    pub perspectival: bool,
}

/// `POST /lo/commit` 通用原子事务规格：将旧客观断言降级为带 `validUntil` 的历史主观信念并写入可选新断言。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeliefReclassifySpec {
    pub retract_triple: JsonTripleTerm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_triple: Option<JsonTripleTerm>,
    pub cursor: u64,
    #[serde(default)]
    pub belief_holders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from_cursor: Option<u64>,
}

/// 整数基点 `0..=10000` 确定性格式化为固定 4 位小数字符串（如 `7500 -> "0.7500"`）
pub fn format_bp_decimal(bp: u32) -> String {
    let clamped = bp.min(10_000);
    format!("{}.{:04}", clamped / 10_000, clamped % 10_000)
}

/// 解析非负字面量小数为基点 `0..=10000`
pub fn parse_bp_literal(raw: &str) -> Option<u32> {
    let val = raw.trim().parse::<f64>().ok()?;
    if !val.is_finite() {
        return None;
    }
    Some((val.clamp(0.0, 1.0) * 10_000.0).round() as u32)
}

/// `Quad` 转为 `RippleQuadJson`（复用 `JsonTerm`，零重复转换代码）
pub fn quad_to_ripple_json(q: &Quad) -> RippleQuadJson {
    RippleQuadJson {
        s: JsonTerm::from_rdf_term(&q.s),
        p: q.p.0.clone(),
        o: JsonTerm::from_rdf_term(&q.o),
        g: q.g.as_ref().map(|g| g.0.clone()),
    }
}
