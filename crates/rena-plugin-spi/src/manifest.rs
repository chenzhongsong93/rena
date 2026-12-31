use crate::error::{PluginError, PluginResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Canonical plugin manifest contract identifier (`rena-plugin/1`).
pub const PLUGIN_CONTRACT_V1: &str = "rena-plugin/1";

/// Classification of a plugin registered with Rena's unified platform registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// Internal kernel/platform capability plugin (storage, dynamics, epistemic, planner, policy, compiler).
    Capability,
    /// Dynamic HTTP/MCP resource group extension hosted through `rena-apiserver`.
    Extension,
    /// Legacy/external protocol compatibility adapter (e.g., Apache Jena Fuseki compat).
    Compat,
}

/// Structured runtime health state reported by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PluginHealthStatus {
    Ready,
    Degraded { reason: String },
    Unavailable { reason: String },
}

/// Health report returned by [`crate::RenaPlugin::health`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginHealth {
    #[serde(flatten)]
    pub status: PluginHealthStatus,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, serde_json::Value>,
}

impl PluginHealth {
    /// Builds a `ready` health status with no extra metadata.
    pub fn ready() -> Self {
        Self {
            status: PluginHealthStatus::Ready,
            details: BTreeMap::new(),
        }
    }

    /// Builds a `degraded` health status explaining partial impairment.
    pub fn degraded(reason: impl Into<String>) -> Self {
        Self {
            status: PluginHealthStatus::Degraded {
                reason: reason.into(),
            },
            details: BTreeMap::new(),
        }
    }

    /// Builds an `unavailable` health status explaining why the plugin cannot serve.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: PluginHealthStatus::Unavailable {
                reason: reason.into(),
            },
            details: BTreeMap::new(),
        }
    }

    /// Attaches a structured diagnostic key-value pair to this health report.
    pub fn with_detail(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.details.insert(key.into(), value);
        self
    }

    /// Returns `true` when the plugin is fully ready to serve requests.
    pub fn is_ready(&self) -> bool {
        matches!(self.status, PluginHealthStatus::Ready)
    }
}

/// Self-describing metadata manifest declared by every Rena plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub contract: String,
    pub id: String,
    pub group: String,
    pub version: String,
    pub kind: PluginKind,
    pub summary: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

impl PluginManifest {
    /// Validates all fields of the plugin manifest against `rena-plugin/1` naming rules.
    pub fn validate(&self) -> PluginResult<()> {
        if self.contract != PLUGIN_CONTRACT_V1 {
            return Err(PluginError::InvalidManifest(format!(
                "unsupported plugin contract '{}', expected '{}'",
                self.contract, PLUGIN_CONTRACT_V1
            )));
        }
        if !is_valid_plugin_id(&self.id) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid plugin id '{}': expected lowercase alphanumeric segments joined by '.' or '-'",
                self.id
            )));
        }
        if !is_valid_segment(&self.group) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid group '{}': expected '^[a-z][a-z0-9-]*$'",
                self.group
            )));
        }
        if !is_valid_version(&self.version) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid version '{}': expected '^v[0-9]+(?:(?:alpha|beta)[0-9]+)?$'",
                self.version
            )));
        }
        if self.summary.trim().is_empty() {
            return Err(PluginError::InvalidManifest(format!(
                "plugin '{}' summary must be non-empty",
                self.id
            )));
        }
        for cap in &self.capabilities {
            if cap.trim().is_empty() {
                return Err(PluginError::InvalidManifest(format!(
                    "plugin '{}' contains an empty capability entry",
                    self.id
                )));
            }
        }
        for dep in &self.dependencies {
            if dep.trim().is_empty() {
                return Err(PluginError::InvalidManifest(format!(
                    "plugin '{}' contains an empty dependency entry",
                    self.id
                )));
            }
        }
        Ok(())
    }
}

/// Validates plugin IDs matching `^[a-z][a-z0-9]*(?:[.-][a-z0-9]+)*$`.
pub fn is_valid_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    let mut prev_sep = false;
    for &b in &bytes[1..] {
        if b == b'.' || b == b'-' {
            if prev_sep {
                return false;
            }
            prev_sep = true;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_sep = false;
        } else {
            return false;
        }
    }
    !prev_sep
}

/// Validates URL group/resource segments matching `^[a-z][a-z0-9-]*$`.
pub fn is_valid_segment(segment: &str) -> bool {
    if segment.is_empty() || segment.len() > 64 {
        return false;
    }
    let bytes = segment.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validates API/plugin versions matching `^v[0-9]+(?:(?:alpha|beta)[0-9]+)?$`.
pub fn is_valid_version(version: &str) -> bool {
    let Some(rest) = version.strip_prefix('v') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let major_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if major_len == 0 {
        return false;
    }
    let suffix = &rest[major_len..];
    if suffix.is_empty() {
        return true;
    }
    let stage_rest = suffix
        .strip_prefix("alpha")
        .or_else(|| suffix.strip_prefix("beta"));
    match stage_rest {
        Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}
