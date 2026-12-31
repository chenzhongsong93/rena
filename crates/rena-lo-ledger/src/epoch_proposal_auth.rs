//! `EpochChangeProposal` 权限半格需求合成、主体能力解析与判定辅助（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、`ExplicitDeny ≻ Allow`、服务端基线能力不可削减。

use rena_lo_spi::{AuthorityMode, LoError, LoResult, ProposalCapabilityReqDto};
use rena_storage::{PrincipalMarkings, RlsPrincipalTier};
use rena_world_kernel::auth_lattice::{
    evaluate_auth_semilattice, AuthLatticeDecision, AuthLatticeVerb, DeltaCapabilityRequirement,
    PrincipalAuthCapabilities,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

fn parse_verb(raw: &str) -> Option<AuthLatticeVerb> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "observe" => Some(AuthLatticeVerb::Observe),
        "propose" => Some(AuthLatticeVerb::Propose),
        "simulate" => Some(AuthLatticeVerb::Simulate),
        "commit" => Some(AuthLatticeVerb::Commit),
        _ => None,
    }
}

/// 构造权限半格需求：服务端基线能力始终强制并入，客户端 `capability_reqs` 仅允许单调追加。
pub(crate) fn to_kernel_delta_reqs(
    reqs: &[ProposalCapabilityReqDto],
    authority_mode: AuthorityMode,
) -> Vec<DeltaCapabilityRequirement> {
    let mut commit_caps = BTreeSet::from(["epoch:approve".to_string()]);
    if authority_mode == AuthorityMode::Upstream {
        commit_caps.insert("epoch:approve_upstream".to_string());
    }
    let mut baseline_by_verb = BTreeMap::new();
    baseline_by_verb.insert(AuthLatticeVerb::Commit, commit_caps);
    baseline_by_verb.insert(
        AuthLatticeVerb::Propose,
        BTreeSet::from(["epoch:propose".to_string()]),
    );
    baseline_by_verb.insert(
        AuthLatticeVerb::Simulate,
        BTreeSet::from(["epoch:simulate".to_string()]),
    );
    let mut out = vec![DeltaCapabilityRequirement {
        delta_id: "server_baseline_epoch_delta".into(),
        required_by_verb: baseline_by_verb,
        touched_security_scopes: BTreeSet::new(),
    }];
    for r in reqs {
        let required_by_verb: BTreeMap<AuthLatticeVerb, BTreeSet<String>> = r
            .required_by_verb
            .iter()
            .filter_map(|(k, vs)| parse_verb(k).map(|v| (v, vs.iter().cloned().collect())))
            .collect();
        out.push(DeltaCapabilityRequirement {
            delta_id: r.delta_id.clone(),
            required_by_verb,
            touched_security_scopes: r.touched_security_scopes.iter().cloned().collect(),
        });
    }
    out
}

pub(crate) fn resolve_principal_caps(
    caps_map: &RwLock<BTreeMap<(String, String), PrincipalAuthCapabilities>>,
    ds_name: &str,
    caller: &PrincipalMarkings,
    is_human_exempt: bool,
) -> LoResult<PrincipalAuthCapabilities> {
    let guard = caps_map
        .read()
        .map_err(|_| LoError::Storage("principal_caps lock poisoned".into()))?;
    let mut caps = guard
        .get(&(ds_name.to_string(), caller.principal_id.clone()))
        .cloned()
        .unwrap_or_else(|| {
            let mut allowed = BTreeMap::new();
            let mut base = caller.allow_markings.clone();
            if is_human_exempt || caller.tier == RlsPrincipalTier::SystemAdmin {
                let mut prop_set = base.clone();
                prop_set.insert("epoch:propose".into());
                let mut sim_set = base.clone();
                sim_set.insert("epoch:simulate".into());
                allowed.insert(AuthLatticeVerb::Propose, prop_set);
                allowed.insert(AuthLatticeVerb::Simulate, sim_set);
                allowed.insert(AuthLatticeVerb::Observe, base.clone());
            }
            if caller.tier == RlsPrincipalTier::SystemAdmin {
                base.insert("epoch:approve".into());
                base.insert("epoch:approve_upstream".into());
                allowed.insert(AuthLatticeVerb::Commit, base);
            }
            PrincipalAuthCapabilities {
                principal_id: caller.principal_id.clone(),
                allowed,
                explicit_denied: BTreeMap::new(),
                allow_all_scopes: caller.tier == RlsPrincipalTier::SystemAdmin,
            }
        });
    drop(guard);
    for verb in [
        AuthLatticeVerb::Observe,
        AuthLatticeVerb::Propose,
        AuthLatticeVerb::Simulate,
        AuthLatticeVerb::Commit,
    ] {
        if !caller.deny_markings.is_empty() {
            caps.explicit_denied
                .entry(verb)
                .or_default()
                .extend(caller.deny_markings.iter().cloned());
        }
    }
    Ok(caps)
}

pub(crate) fn check_verb_auth(
    verb: AuthLatticeVerb,
    caps: &PrincipalAuthCapabilities,
    deltas: &[DeltaCapabilityRequirement],
    pointer: &str,
) -> LoResult<()> {
    match evaluate_auth_semilattice(verb, caps, deltas) {
        AuthLatticeDecision::Authorized => Ok(()),
        AuthLatticeDecision::DeniedByExplicitRule {
            denied_capabilities,
            ..
        } => Err(LoError::Structured {
            status: 403,
            code: "explicit_deny_override".into(),
            message: format!("explicit deny overrides allow for {verb:?}: {denied_capabilities:?}"),
            details: serde_json::json!({ "pointer": pointer, "denied": denied_capabilities }),
        }),
        AuthLatticeDecision::DeniedMissingCapabilities {
            missing_capabilities,
            ..
        } => Err(LoError::Structured {
            status: 403,
            code: "insufficient_auth_lattice".into(),
            message: format!("missing capabilities for {verb:?}: {missing_capabilities:?}"),
            details: serde_json::json!({ "pointer": pointer, "missing": missing_capabilities }),
        }),
    }
}
