use crate::error::{SpiError, SpiResult};
use serde::{Deserialize, Serialize};

/// Default maximum Living Ontology branches per dataset (runaway protection).
pub const DEFAULT_MAX_BRANCHES_PER_DATASET: usize = 64;
/// Default maximum active (`draft | verified | rehearsed | approved`) proposals per branch.
pub const DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH: usize = 256;
/// Default maximum causal Turtle / proposal payload size in bytes (`2 MiB`).
pub const DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Configurable per-dataset safety quota policy enforced on ON-HDS branch & proposal writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchQuotaPolicy {
    pub max_branches_per_dataset: usize,
    pub max_active_proposals_per_branch: usize,
    pub max_payload_bytes: usize,
}

impl Default for BranchQuotaPolicy {
    fn default() -> Self {
        Self {
            max_branches_per_dataset: DEFAULT_MAX_BRANCHES_PER_DATASET,
            max_active_proposals_per_branch: DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH,
            max_payload_bytes: DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES,
        }
    }
}

impl BranchQuotaPolicy {
    /// Rejects zero quota bounds fail-closed (`400 Bad Request`).
    pub fn validate(&self) -> SpiResult<()> {
        if self.max_branches_per_dataset == 0 {
            return Err(SpiError::PolicyError(
                "max_branches_per_dataset must be >= 1".into(),
            ));
        }
        if self.max_active_proposals_per_branch == 0 {
            return Err(SpiError::PolicyError(
                "max_active_proposals_per_branch must be >= 1".into(),
            ));
        }
        if self.max_payload_bytes == 0 {
            return Err(SpiError::PolicyError(
                "max_payload_bytes must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

/// Deterministic `anchored_at` GC parameters targeting a causal branch `:proposals` ledger.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BranchGcRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub purge_expired: bool,
    #[serde(default)]
    pub purge_rejected: bool,
}

/// Deterministic summary emitted after scanning or compacting a branch `:proposals` ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchGcReport {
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
