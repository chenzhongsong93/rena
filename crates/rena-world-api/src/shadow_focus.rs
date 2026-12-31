//! `FocusPolicy` Shadow probe backed by `analyze_backward_slice`, keyed per caller (`DEC-013`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::RwLock;

/// Per-caller Shadow telemetry recorded without hard blocking in P1 (`DEC-013`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusPolicyCounter {
    pub caller_key: String,
    pub checks: u64,
    pub orphan_stock_warnings: u64,
    pub would_block: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_orphan_stocks: Vec<String>,
    pub shadow_only: bool,
}

/// Deterministic `BTreeMap` tracker keyed by `tenant:user` (`PluginCaller` / `ApiCallerIdentity`).
#[derive(Debug, Default)]
pub struct FocusPolicyTracker {
    counters: RwLock<BTreeMap<String, FocusPolicyCounter>>,
}

impl FocusPolicyTracker {
    pub fn record(&self, caller_key: &str, orphan_stocks: &[String]) -> FocusPolicyCounter {
        let mut guard = self
            .counters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard
            .entry(caller_key.to_string())
            .or_insert_with(|| FocusPolicyCounter {
                caller_key: caller_key.to_string(),
                shadow_only: true,
                ..Default::default()
            });
        entry.checks = entry.checks.saturating_add(1);
        entry.orphan_stock_warnings = entry
            .orphan_stock_warnings
            .saturating_add(orphan_stocks.len() as u64);
        if !orphan_stocks.is_empty() {
            entry.would_block = entry.would_block.saturating_add(1);
        }
        entry.last_orphan_stocks = orphan_stocks.to_vec();
        entry.shadow_only = true;
        entry.clone()
    }

    pub fn get(&self, caller_key: &str) -> FocusPolicyCounter {
        let guard = self
            .counters
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(caller_key)
            .cloned()
            .unwrap_or_else(|| FocusPolicyCounter {
                caller_key: caller_key.to_string(),
                shadow_only: true,
                ..Default::default()
            })
    }

    pub fn all(&self) -> BTreeMap<String, FocusPolicyCounter> {
        let guard = self
            .counters
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    }
}

/// Canonicalize `PluginCaller` / `ApiCallerIdentity` fields into deterministic `tenant:user`.
pub fn normalize_caller_key(tenant: Option<&str>, user: Option<&str>) -> String {
    let t = tenant
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let u = user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("anonymous");
    format!("{t}:{u}")
}
