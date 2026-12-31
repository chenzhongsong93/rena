use crate::dataset::{Dataset, Graph};
use std::any::Any;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;

pub type RegistryDatasetFactory<D> =
    Arc<dyn Fn(&str, &str) -> Result<Arc<D>, String> + Send + Sync>;
pub type DatasetCleanupHook = Arc<dyn Fn(&str) + Send + Sync>;
pub type DatasetDeleteGuardHook =
    Arc<dyn Fn(&str) -> Result<Box<dyn Any + Send>, String> + Send + Sync>;
pub type DatasetBackupHook<D> =
    Arc<dyn Fn(&str, &Arc<D>, &Path) -> Result<u64, String> + Send + Sync>;
pub type DatasetCompactHook<D> = Arc<dyn Fn(&str, &Arc<D>) -> Result<(), String> + Send + Sync>;

/// Returns `true` when `name` is a safe single-segment dataset identifier (`[A-Za-z0-9_-]`, 1..=64, excluding reserved names).
pub fn is_valid_dataset_name(name: &str) -> bool {
    if matches!(name, "$" | "admin" | "." | "..") {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// Returns `true` when `name` is a single-segment safe backup filename (`1..=128`, `[A-Za-z0-9._-]`, not all dots).
pub fn is_valid_backup_filename(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || bytes.iter().all(|b| *b == b'.') {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

/// Scans `urn:rena:world:{ds_name}:branch:{branch}:meta` named graphs to discover active branches in `ds`.
pub fn discover_branches_in_dataset<D: Dataset>(ds: &D, ds_name: &str) -> Vec<String> {
    let Ok(graph) = ds.default_graph() else {
        return Vec::new();
    };
    let prefix = format!("urn:rena:world:{ds_name}:branch:");
    let mut branches = BTreeSet::new();
    for ng in graph.named_graphs() {
        if let Some(branch) =
            ng.0.as_str()
                .strip_prefix(&prefix)
                .and_then(|r| r.strip_suffix(":meta"))
        {
            if !branch.is_empty() && !branch.contains(':') {
                branches.insert(branch.to_string());
            }
        }
    }
    branches.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetInfo {
    pub name: String,
    pub db_type: String,
    pub union_default_graph: bool,
    pub active_branches: Vec<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactOutcome {
    pub dataset: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupOutcome {
    pub dataset: String,
    pub file: String,
    pub max_txid: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DatasetRegistryError {
    #[error("invalid dataset name: {0}")]
    InvalidName(String),
    #[error("invalid or mismatched dataset engine: {0}")]
    InvalidEngine(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("dataset already exists: {0}")]
    AlreadyExists(String),
    #[error("dataset is retiring while in-flight requests drain: {0}")]
    Retiring(String),
    #[error("dataset quota exceeded: max {max}, current {current}")]
    QuotaExceeded { max: usize, current: usize },
    #[error("dataset not found: {0}")]
    NotFound(String),
    #[error("dynamic dataset factory is not configured: {0}")]
    NoFactory(String),
    #[error("backup directory is not configured: {0}")]
    BackupNotConfigured(String),
    #[error("cluster backup requires leader role: {0}")]
    NotLeader(String),
    #[error("operation unsupported by dataset engine: {0}")]
    Unsupported(String),
    #[error("dataset instance changed concurrently: {0}")]
    Conflict(String),
    #[error("internal dataset registry error: {0}")]
    Internal(String),
}
