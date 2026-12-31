//! 四动词权限合取半格（`Observe / Propose / Simulate / Commit`，`ExplicitDeny ≻ Allow`，非传递）。
//!
//! 确定性内核约束：仅使用 `BTreeMap` / `BTreeSet`（`0 HashMap / 0 HashSet`）。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 通用因果与活态本体四类正交授权动词。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthLatticeVerb {
    Observe,
    Propose,
    Simulate,
    Commit,
}

/// 单个主体在指定作用域上的动词授权与显式否决集合。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthLatticeGrant {
    #[serde(default)]
    pub allow_verbs: BTreeSet<AuthLatticeVerb>,
    #[serde(default)]
    pub deny_verbs: BTreeSet<AuthLatticeVerb>,
    #[serde(default)]
    pub allow_markings: BTreeSet<String>,
    #[serde(default)]
    pub deny_markings: BTreeSet<String>,
}

impl AuthLatticeGrant {
    /// 合取交叠两条授权项：显式否决单调累加（并集），绝不可被后续授权抹除。
    pub fn meet(&self, other: &Self) -> Self {
        Self {
            allow_verbs: self
                .allow_verbs
                .intersection(&other.allow_verbs)
                .copied()
                .collect(),
            deny_verbs: self.deny_verbs.union(&other.deny_verbs).copied().collect(),
            allow_markings: self
                .allow_markings
                .intersection(&other.allow_markings)
                .cloned()
                .collect(),
            deny_markings: self
                .deny_markings
                .union(&other.deny_markings)
                .cloned()
                .collect(),
        }
    }
}

/// 确定性权限半格策略表（`ExplicitDeny ≻ Allow`，严格非传递）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthLatticePolicy {
    pub grants: BTreeMap<String, AuthLatticeGrant>,
}

impl AuthLatticePolicy {
    /// 判定主体在目标资源 `(required_markings, denied_markings)` 上是否获授 `verb`。
    pub fn permits(
        &self,
        principal_id: &str,
        verb: AuthLatticeVerb,
        required_markings: &BTreeSet<String>,
        denied_markings: &BTreeSet<String>,
    ) -> bool {
        let Some(grant) = self.grants.get(principal_id) else {
            return false;
        };
        if grant.deny_verbs.contains(&verb) || !grant.allow_verbs.contains(&verb) {
            return false;
        }
        if !grant.deny_markings.is_disjoint(required_markings)
            || !grant.allow_markings.is_disjoint(denied_markings)
        {
            return false;
        }
        required_markings.is_subset(&grant.allow_markings)
    }
}

/// 主体在四动词上的细粒度能力授权与显式拒绝凭证（`ExplicitDeny ≻ Allow`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalAuthCapabilities {
    pub principal_id: String,
    #[serde(default)]
    pub allowed: BTreeMap<AuthLatticeVerb, BTreeSet<String>>,
    #[serde(default)]
    pub explicit_denied: BTreeMap<AuthLatticeVerb, BTreeSet<String>>,
    #[serde(default)]
    pub allow_all_scopes: bool,
}

/// 复合提案中单个原子变更对各动词的能力需求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaCapabilityRequirement {
    pub delta_id: String,
    #[serde(default)]
    pub required_by_verb: BTreeMap<AuthLatticeVerb, BTreeSet<String>>,
    #[serde(default)]
    pub touched_security_scopes: BTreeSet<String>,
}

/// 偏序能力合取半格判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthLatticeDecision {
    Authorized,
    DeniedByExplicitRule {
        verb: AuthLatticeVerb,
        denied_capabilities: BTreeSet<String>,
    },
    DeniedMissingCapabilities {
        verb: AuthLatticeVerb,
        missing_capabilities: BTreeSet<String>,
    },
}

/// 偏序能力合取半格核验器（严格满足 `ExplicitDeny ≻ Allow`，覆盖需求能力与触及安全域）。
pub fn evaluate_auth_semilattice(
    verb: AuthLatticeVerb,
    principal: &PrincipalAuthCapabilities,
    deltas: &[DeltaCapabilityRequirement],
) -> AuthLatticeDecision {
    let mut union_required = BTreeSet::new();
    let mut union_scopes = BTreeSet::new();
    for delta in deltas {
        if let Some(reqs) = delta.required_by_verb.get(&verb) {
            union_required.extend(reqs.iter().cloned());
        }
        union_scopes.extend(delta.touched_security_scopes.iter().cloned());
    }

    if let Some(denied_set) = principal.explicit_denied.get(&verb) {
        let mut hit_denies: BTreeSet<String> =
            union_required.intersection(denied_set).cloned().collect();
        hit_denies.extend(union_scopes.intersection(denied_set).cloned());
        if !hit_denies.is_empty() {
            return AuthLatticeDecision::DeniedByExplicitRule {
                verb,
                denied_capabilities: hit_denies,
            };
        }
    }

    let empty = BTreeSet::new();
    let allowed_set = principal.allowed.get(&verb).unwrap_or(&empty);
    let mut missing: BTreeSet<String> = union_required.difference(allowed_set).cloned().collect();
    if !principal.allow_all_scopes {
        missing.extend(union_scopes.difference(allowed_set).cloned());
    }
    if !missing.is_empty() {
        return AuthLatticeDecision::DeniedMissingCapabilities {
            verb,
            missing_capabilities: missing,
        };
    }
    AuthLatticeDecision::Authorized
}
