//! `POST /lo/awaken` 在线 JSON 契约 DTO 与有界只读缓存 `LoReadCache`。

use crate::op2_rule_eval::SignalFacetDto;
use crate::op5_ppr_awaken::{DormantNodeDto, DualFocusBridgeDto};
pub use rena_lo_ops::{
    AwakenBudget, AwakenFacetsFilter, AwakenMetaDto, AwakenRequest, AwakenTruncations,
    BeliefTruthEntryDto, ConvergenceItemDto, EpistemicPerspectiveViewDto,
};
use rena_lo_spi::{PerspectivalReclassifyHintDto, ScopedShaclViolationDto, SnapshotCacheKey};
use rena_lo_verify::EpistemicReceiptDto;
use rena_world_epistemic::EpistemicGapRecord;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::RwLock;

const READ_CACHE_CAPACITY_PER_DATASET: usize = 8;

/// `POST /lo/awaken` 统一在线 JSON 响应（零 TriG 解析税，无黑箱总分）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AwakenResponse {
    pub meta: AwakenMetaDto,
    pub epistemic_views: Vec<EpistemicPerspectiveViewDto>,
    pub epistemic_gaps: Vec<EpistemicGapRecord>,
    pub signal_facets: Vec<SignalFacetDto>,
    pub dormant_nodes: Vec<DormantNodeDto>,
    pub dual_focus_bridges: Vec<DualFocusBridgeDto>,
    pub convergences: Vec<ConvergenceItemDto>,
    pub open_slots: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shacl_violations: Vec<ScopedShaclViolationDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reclassify_hints: Vec<PerspectivalReclassifyHintDto>,
    pub truncations: AwakenTruncations,
    #[serde(default)]
    pub epistemic_receipt: EpistemicReceiptDto,
}

type ReadCacheEntry = ((SnapshotCacheKey, [u8; 32]), AwakenResponse);

/// 每数据集有界 LRU 只读缓存（每数据集最多保留 8 个 `(SnapshotCacheKey, req_digest)` 条目）
#[derive(Debug, Default)]
pub struct LoReadCache {
    per_dataset: RwLock<BTreeMap<(usize, String), VecDeque<ReadCacheEntry>>>,
}

impl LoReadCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(
        &self,
        dk: &(usize, String),
        ck: &(SnapshotCacheKey, [u8; 32]),
    ) -> Option<AwakenResponse> {
        let guard = self.per_dataset.read().ok()?;
        guard
            .get(dk)?
            .iter()
            .find(|(k, _)| k == ck)
            .map(|(_, v)| v.clone())
    }

    pub fn put(
        &self,
        dk: (usize, String),
        ck: (SnapshotCacheKey, [u8; 32]),
        value: AwakenResponse,
    ) {
        let Ok(mut guard) = self.per_dataset.write() else {
            return;
        };
        let q = guard.entry(dk).or_default();
        if let Some(pos) = q.iter().position(|(k, _)| k == &ck) {
            q.remove(pos);
        }
        if q.len() >= READ_CACHE_CAPACITY_PER_DATASET {
            q.pop_front();
        }
        q.push_back((ck, value));
    }

    /// 清理已删除数据集的全部只读缓存条目
    pub fn evict_dataset(&self, dataset_name: &str) {
        if let Ok(mut guard) = self.per_dataset.write() {
            guard.retain(|(_, name), _| name != dataset_name);
        }
    }
}
