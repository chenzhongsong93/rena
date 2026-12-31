//! 统一混合演化 `POST /lo/evolve` DTO 契约（WP-2 `#217`, `#59`, `#61`）。

use crate::clock::{HybridHorizonSpec, HybridTime, UnifiedScheduledEvent};
use crate::lo_contract::LoRef;
use crate::wave2_contract::{CasTarget, RippleQuadJson};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `POST /lo/evolve` 请求契约。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolveRequestDto {
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<LoRef>,
    #[serde(default)]
    pub initial_adds: Vec<RippleQuadJson>,
    #[serde(default)]
    pub initial_deletes: Vec<RippleQuadJson>,
    #[serde(default)]
    pub schedule_events: Vec<UnifiedScheduledEvent>,
    pub horizon: HybridHorizonSpec,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas: Option<CasTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub emit_prediction_receipts_for: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// 单个混合积分/离散跳变段摘要。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridHopSegmentDto {
    pub hop_index: usize,
    pub start_clock: HybridTime,
    pub end_clock: HybridTime,
    pub solver_id: String,
    pub substeps_taken: usize,
    pub triggered_thresholds: Vec<String>,
    pub executed_event_ids: Vec<String>,
    pub cancelled_event_ids: Vec<String>,
}

/// `POST /lo/evolve` 统一响应契约。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolveResponseDto {
    pub dataset: String,
    pub resolved_ref: LoRef,
    pub schema_epoch: u64,
    pub dry_run: bool,
    pub committed: bool,
    pub feasible: bool,
    pub initial_clock: HybridTime,
    pub final_clock: HybridTime,
    pub state_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    pub segments: Vec<HybridHopSegmentDto>,
    pub tracked_stocks_final: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prediction_receipt_ids: Vec<String>,
    #[serde(default)]
    pub ambiguous_simultaneous_detected: bool,
}
