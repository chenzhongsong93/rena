use crate::error::{PluginError, PluginResult};
use crate::extension::{ApiOp, McpToolSpec, OperationSpec, ResourceScope};
use crate::manifest::is_valid_segment;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Monotonic MCP capability profile ordered monotonically (`Agent < Author < Admin`) for dual-gate clamping.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum McpProfile {
    #[default]
    Agent,
    Author,
    Admin,
}

impl McpProfile {
    /// Parses CLI/header profile string (`agent` | `author` | `admin`, case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agent" => Some(Self::Agent),
            "author" => Some(Self::Author),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    /// Canonical lowercase representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Author => "author",
            Self::Admin => "admin",
        }
    }
}

/// Gateway principal classification driving human exemption, delegation (`on_behalf_of`), and default MCP cap.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum CallerPrincipalKind {
    #[default]
    AutonomousAgent,
    HumanAuthor,
    TrustedPlatformProxy,
    SystemAdmin,
}

impl CallerPrincipalKind {
    /// Parses CLI principal classification (`autonomous_agent` | `human_author` | `trusted_platform_proxy` | `system_admin`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "autonomous_agent" | "agent" => Some(Self::AutonomousAgent),
            "human_author" | "author" | "human" => Some(Self::HumanAuthor),
            "trusted_platform_proxy" | "trusted_proxy" | "proxy" => {
                Some(Self::TrustedPlatformProxy)
            }
            "system_admin" | "admin" => Some(Self::SystemAdmin),
            _ => None,
        }
    }

    /// Default maximum MCP profile granted to this principal when not explicitly overridden in `--auth-file`/`--auth-principal`.
    pub fn default_max_mcp_profile(self) -> McpProfile {
        match self {
            Self::AutonomousAgent => McpProfile::Agent,
            Self::HumanAuthor | Self::TrustedPlatformProxy => McpProfile::Author,
            Self::SystemAdmin => McpProfile::Admin,
        }
    }

    /// Canonical snake_case representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutonomousAgent => "autonomous_agent",
            Self::HumanAuthor => "human_author",
            Self::TrustedPlatformProxy => "trusted_platform_proxy",
            Self::SystemAdmin => "system_admin",
        }
    }
}

/// Authenticated caller identity forwarded from `rena-apiserver` into plugin handlers and `WorldKernel`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PluginCaller {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub authenticated: bool,
    #[serde(default)]
    pub principal_kind: CallerPrincipalKind,
    #[serde(default)]
    pub max_mcp_profile: McpProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    #[serde(default)]
    pub effective_mcp_profile: McpProfile,
    /// Mandatory RLS allow markings granted to this caller (default empty = fail-closed least privilege).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allow_markings: BTreeSet<String>,
    /// Mandatory RLS deny markings (`ExplicitDeny ≻ Allow`, non-transitive).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub deny_markings: BTreeSet<String>,
}

/// Parses `X-Rena-Principal-Markings` header syntax (`allow=M1,M2;deny=D1`).
pub fn parse_marking_header(
    raw: &str,
) -> Result<(Option<BTreeSet<String>>, BTreeSet<String>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("X-Rena-Principal-Markings header must not be empty".into());
    }
    let mut allow: Option<BTreeSet<String>> = None;
    let mut deny: BTreeSet<String> = BTreeSet::new();
    let mut saw_deny = false;
    for seg in trimmed.split(';') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let Some((k, v)) = seg.split_once('=') else {
            return Err(format!(
                "invalid marking header segment '{seg}', expected allow=... or deny=..."
            ));
        };
        let mut vals = BTreeSet::new();
        if !v.trim().is_empty() {
            for tok in v.split(',') {
                let t = tok.trim();
                if t.is_empty()
                    || !t.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.')
                    })
                {
                    return Err(format!("invalid marking token '{t}'"));
                }
                vals.insert(t.to_string());
            }
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "allow" if allow.is_none() => allow = Some(vals),
            "deny" if !saw_deny => {
                saw_deny = true;
                deny = vals;
            }
            "allow" | "deny" => return Err("duplicate clause in X-Rena-Principal-Markings".into()),
            other => {
                return Err(format!(
                    "unknown clause '{other}' in X-Rena-Principal-Markings"
                ))
            }
        }
    }
    if allow.is_none() && !saw_deny {
        return Err("X-Rena-Principal-Markings must specify allow= and/or deny=".into());
    }
    Ok((allow, deny))
}

impl PluginCaller {
    /// Returns `true` iff this authenticated principal qualifies for human author/admin governance exemption.
    ///
    /// Unauthenticated callers and `TrustedPlatformProxy` callers without a gateway-verified `on_behalf_of` never exempt.
    pub fn is_human_exempt(&self) -> bool {
        if !self.authenticated {
            return false;
        }
        match self.principal_kind {
            CallerPrincipalKind::HumanAuthor | CallerPrincipalKind::SystemAdmin => true,
            CallerPrincipalKind::TrustedPlatformProxy => self
                .on_behalf_of
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
            CallerPrincipalKind::AutonomousAgent => false,
        }
    }
}

/// Decoupled MCP tool binding with per-action ACL tiers, profile thresholds, and optional `agent` schema projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolBinding {
    pub operation_id: String,
    pub resource: String,
    pub scope: ResourceScope,
    pub default_op: ApiOp,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub action_ops: BTreeMap<String, ApiOp>,
    #[serde(default)]
    pub min_profile: McpProfile,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub action_min_profiles: BTreeMap<String, McpProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_action: Option<String>,
    pub spec: McpToolSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_spec: Option<McpToolSpec>,
}

impl McpToolBinding {
    /// Builds a legacy 1:1 binding wrapping an `OperationSpec` that carries an inline `McpToolSpec`.
    pub fn simple(op: &OperationSpec, scope: ResourceScope, spec: McpToolSpec) -> Self {
        Self {
            operation_id: op.id.clone(),
            resource: op.resource.clone(),
            scope,
            default_op: op.op,
            action_ops: BTreeMap::new(),
            min_profile: McpProfile::Agent,
            action_min_profiles: BTreeMap::new(),
            default_action: None,
            spec,
            agent_spec: None,
        }
    }

    /// Validates binding metadata, primary MCP spec, and optional `agent` projected spec.
    pub fn validate(&self) -> PluginResult<()> {
        if self.operation_id.trim().is_empty()
            || !self
                .operation_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(PluginError::InvalidOperation(format!(
                "invalid mcp binding operation_id '{}'",
                self.operation_id
            )));
        }
        if !is_valid_segment(&self.resource) {
            return Err(PluginError::InvalidOperation(format!(
                "invalid mcp binding resource '{}'",
                self.resource
            )));
        }
        self.spec.validate()?;
        if let Some(agent_spec) = &self.agent_spec {
            agent_spec.validate()?;
            if agent_spec.name != self.spec.name {
                return Err(PluginError::InvalidOperation(format!(
                    "agent_spec name '{}' must match primary spec name '{}'",
                    agent_spec.name, self.spec.name
                )));
            }
        }
        Ok(())
    }

    /// Resolves ACL tier (`Read` | `Write` | `Admin`) for a specific composite `action` (or `default_op`).
    pub fn effective_acl_op(&self, action: Option<&str>) -> ApiOp {
        let key = action.or(self.default_action.as_deref());
        key.and_then(|k| self.action_ops.get(k).copied())
            .unwrap_or(self.default_op)
    }

    /// Resolves minimum required `McpProfile` for the given `action` (bounded below by `self.min_profile`).
    pub fn required_profile_for_action(&self, action: Option<&str>) -> McpProfile {
        let key = action.or(self.default_action.as_deref());
        let per_action = key
            .and_then(|k| self.action_min_profiles.get(k).copied())
            .unwrap_or(self.min_profile);
        self.min_profile.max(per_action)
    }

    /// Returns the MCP tool specification visible under `profile`.
    pub fn spec_for_profile(&self, profile: McpProfile) -> &McpToolSpec {
        if profile == McpProfile::Agent {
            self.agent_spec.as_ref().unwrap_or(&self.spec)
        } else {
            &self.spec
        }
    }
}
