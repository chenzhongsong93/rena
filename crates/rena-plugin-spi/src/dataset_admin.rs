//! Transport-agnostic synchronous admin port bridging `rena-apiserver` (`/v1/datasets`) to `DatasetRegistry`.

use crate::error::PluginResult;
use serde::{Deserialize, Serialize};

/// Dataset metadata summary exposed by `/v1/datasets` and `world_dataset` MCP primitive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetRecord {
    pub name: String,
    pub db_type: String,
    pub union_default_graph: bool,
    #[serde(default)]
    pub active_branches: Vec<String>,
    #[serde(default)]
    pub created_at: u64,
}

/// Request payload for `POST /v1/datasets` and `world_dataset` (`action: "create"`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CreateDatasetRequest {
    pub name: String,
    #[serde(default, alias = "storage", alias = "dbType")]
    pub db_type: Option<String>,
    #[serde(default, alias = "unionDefaultGraph")]
    pub union_default_graph: Option<bool>,
}

/// Optional payload for `POST /v1/datasets/{dataset}/backup` and `world_dataset` (`action: "backup"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct BackupDatasetRequest {
    #[serde(default, alias = "to")]
    pub filename: Option<String>,
}

/// Operation receipt returned by `delete`, `compact`, and `backup`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetOpReceipt {
    pub dataset: String,
    pub operation: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub details: serde_json::Value,
}

/// Synchronous platform dataset control port consumed by `rena-apiserver` without async runtime coupling.
pub trait DatasetAdminPort: Send + Sync {
    fn default_dataset(&self) -> &str;
    fn exists(&self, dataset: &str) -> bool;
    fn list(&self) -> PluginResult<Vec<DatasetRecord>>;
    fn get(&self, dataset: &str) -> PluginResult<DatasetRecord>;
    fn create(&self, req: CreateDatasetRequest) -> PluginResult<DatasetRecord>;
    fn delete(&self, dataset: &str) -> PluginResult<DatasetOpReceipt>;
    fn compact(&self, dataset: &str) -> PluginResult<DatasetOpReceipt>;
    fn backup(&self, dataset: &str, req: BackupDatasetRequest) -> PluginResult<DatasetOpReceipt>;

    fn get_quota(&self, _dataset: &str) -> PluginResult<DatasetQuotaView> {
        Err(crate::PluginError::ServiceUnavailable(
            "dataset causal quota control is not configured".into(),
        ))
    }

    fn set_quota(
        &self,
        _dataset: &str,
        _patch: DatasetQuotaPatch,
    ) -> PluginResult<DatasetQuotaView> {
        Err(crate::PluginError::ServiceUnavailable(
            "dataset causal quota control is not configured".into(),
        ))
    }

    fn run_gc(&self, _dataset: &str, _req: DatasetGcRequest) -> PluginResult<DatasetGcReport> {
        Err(crate::PluginError::ServiceUnavailable(
            "dataset proposal GC is not configured".into(),
        ))
    }
}

/// Active causal quota policy view exposed over HTTP/MCP dataset administration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetQuotaView {
    pub max_branches_per_dataset: usize,
    pub max_active_proposals_per_branch: usize,
    pub max_payload_bytes: usize,
}

/// Partial update request for per-dataset causal quota limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetQuotaPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_branches_per_dataset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_proposals_per_branch: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_payload_bytes: Option<usize>,
}

impl DatasetQuotaPatch {
    /// Returns `true` when no quota field is specified in this patch.
    pub fn is_empty(&self) -> bool {
        self.max_branches_per_dataset.is_none()
            && self.max_active_proposals_per_branch.is_none()
            && self.max_payload_bytes.is_none()
    }
}

/// Request payload for deterministic `anchored_at` branch proposal GC.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetGcRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub purge_expired: bool,
    #[serde(default)]
    pub purge_rejected: bool,
}

/// Per-branch proposal GC summary returned by `DatasetAdminPort::run_gc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchGcEntry {
    pub dataset: String,
    pub branch: String,
    pub anchored_at: String,
    pub dry_run: bool,
    pub transitioned_expired: usize,
    pub purged_expired: usize,
    pub purged_rejected: usize,
    pub preserved_committed: usize,
    pub remaining_active: usize,
    pub total_before: usize,
    pub total_after: usize,
}

/// Dataset-wide proposal GC summary returned by HTTP `/branches/gc` and MCP `world_dataset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetGcReport {
    pub dataset: String,
    pub anchored_at: String,
    pub dry_run: bool,
    pub branches_scanned: usize,
    pub transitioned_expired: usize,
    pub purged_expired: usize,
    pub purged_rejected: usize,
    pub preserved_committed: usize,
    pub remaining_active: usize,
    pub entries: Vec<BranchGcEntry>,
}
