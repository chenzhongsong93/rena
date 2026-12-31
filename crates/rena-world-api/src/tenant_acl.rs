use hmac::{Hmac, Mac};
use rena_world_spi::{AdmissionHook, SpiError, SpiResult, StepContext, WorldDelta};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::RwLock;

type HmacSha256 = Hmac<Sha256>;

/// HMAC-authenticated tenant-to-actor binding distilled from `crates/rena-causal/src/trusted_tenants.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantBinding {
    pub tenant_id: String,
    pub actor_id: String,
    pub hmac_hex: String,
}

/// Fail-closed HMAC-SHA256 registry binding logical tenants to engine actor IRIs.
pub struct TrustedTenantRegistry {
    secret_key: [u8; 32],
    registered: BTreeMap<(String, String), String>,
}

impl fmt::Debug for TrustedTenantRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedTenantRegistry")
            .field("secret_key", &"[REDACTED]")
            .field("registered_count", &self.registered.len())
            .finish()
    }
}

impl TrustedTenantRegistry {
    pub fn new_random() -> SpiResult<Self> {
        let mut secret_key = [0u8; 32];
        getrandom::fill(&mut secret_key)
            .map_err(|e| SpiError::AdmissionDenied(format!("CSPRNG entropy error: {e}")))?;
        Ok(Self::from_secret_key(secret_key))
    }

    pub fn from_secret_key(secret_key: [u8; 32]) -> Self {
        Self {
            secret_key,
            registered: BTreeMap::new(),
        }
    }

    pub fn compute_hmac_hex(&self, tenant_id: &str, actor_id: &str) -> SpiResult<String> {
        validate_segment("tenant_id", tenant_id)?;
        validate_segment("actor_id", actor_id)?;
        let mut mac = HmacSha256::new_from_slice(&self.secret_key)
            .map_err(|e| SpiError::AdmissionDenied(format!("HMAC key init failed: {e}")))?;
        mac.update(b"rena-world-tenant/1\0");
        mac.update(tenant_id.as_bytes());
        mac.update(b"\0");
        mac.update(actor_id.as_bytes());
        Ok(hex_lower(&mac.finalize().into_bytes()))
    }

    pub fn issue_binding(&mut self, tenant_id: &str, actor_id: &str) -> SpiResult<TenantBinding> {
        let hmac_hex = self.compute_hmac_hex(tenant_id, actor_id)?;
        self.registered.insert(
            (tenant_id.to_string(), actor_id.to_string()),
            hmac_hex.clone(),
        );
        Ok(TenantBinding {
            tenant_id: tenant_id.to_string(),
            actor_id: actor_id.to_string(),
            hmac_hex,
        })
    }

    pub fn verify_binding(&self, binding: &TenantBinding) -> SpiResult<()> {
        let expected = self.compute_hmac_hex(&binding.tenant_id, &binding.actor_id)?;
        if !constant_time_eq_ascii(expected.as_bytes(), binding.hmac_hex.as_bytes()) {
            return Err(SpiError::AdmissionDenied(format!(
                "invalid HMAC on tenant binding ({}, {})",
                binding.tenant_id, binding.actor_id
            )));
        }
        let Some(stored) = self
            .registered
            .get(&(binding.tenant_id.clone(), binding.actor_id.clone()))
        else {
            return Err(SpiError::AdmissionDenied(format!(
                "unregistered tenant binding ({}, {})",
                binding.tenant_id, binding.actor_id
            )));
        };
        if !constant_time_eq_ascii(stored.as_bytes(), binding.hmac_hex.as_bytes()) {
            return Err(SpiError::AdmissionDenied(
                "tenant binding digest mismatch against registry".into(),
            ));
        }
        Ok(())
    }
}

/// Content-addressed branch/graph write grant distilled from `crates/rena-causal/src/source_acl.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAclGrant {
    pub grant_id: String,
    pub tenant_id: String,
    pub world_id: String,
    pub allowed_branch_prefix: String,
    pub allowed_graph_prefix: String,
    pub grant_digest: String,
}

/// Authority issuing and verifying monotonic non-resurrectable ACL grants.
#[derive(Debug, Default)]
pub struct SourceAclAuthority {
    grants: BTreeMap<String, SourceAclGrant>,
    revoked_grant_ids: BTreeSet<String>,
}

impl SourceAclAuthority {
    pub fn compute_grant_digest(
        grant_id: &str,
        tenant_id: &str,
        world_id: &str,
        allowed_branch_prefix: &str,
        allowed_graph_prefix: &str,
    ) -> String {
        let mut h = Sha256::new();
        for field in [
            "rena-world-acl/1",
            grant_id,
            tenant_id,
            world_id,
            allowed_branch_prefix,
            allowed_graph_prefix,
        ] {
            h.update(field.len().to_be_bytes());
            h.update(field.as_bytes());
        }
        hex_lower(&h.finalize())
    }

    pub fn issue_grant(
        &mut self,
        grant_id: &str,
        tenant_id: &str,
        world_id: &str,
        allowed_branch_prefix: &str,
        allowed_graph_prefix: &str,
    ) -> SpiResult<SourceAclGrant> {
        validate_segment("grant_id", grant_id)?;
        validate_segment("tenant_id", tenant_id)?;
        validate_segment("world_id", world_id)?;
        if self.revoked_grant_ids.contains(grant_id) {
            return Err(SpiError::AdmissionDenied(format!(
                "grant '{grant_id}' was permanently revoked; resurrection forbidden"
            )));
        }
        let digest = Self::compute_grant_digest(
            grant_id,
            tenant_id,
            world_id,
            allowed_branch_prefix,
            allowed_graph_prefix,
        );
        let grant = SourceAclGrant {
            grant_id: grant_id.to_string(),
            tenant_id: tenant_id.to_string(),
            world_id: world_id.to_string(),
            allowed_branch_prefix: allowed_branch_prefix.to_string(),
            allowed_graph_prefix: allowed_graph_prefix.to_string(),
            grant_digest: digest,
        };
        if let Some(existing) = self.grants.get(grant_id) {
            if existing != &grant {
                return Err(SpiError::AdmissionDenied(format!(
                    "conflicting re-issuance for existing grant_id '{grant_id}'"
                )));
            }
            return Ok(existing.clone());
        }
        self.grants.insert(grant_id.to_string(), grant.clone());
        Ok(grant)
    }

    pub fn revoke_grant(&mut self, grant_id: &str) -> bool {
        self.revoked_grant_ids.insert(grant_id.to_string());
        self.grants.remove(grant_id).is_some()
    }

    pub fn is_revoked(&self, grant_id: &str) -> bool {
        self.revoked_grant_ids.contains(grant_id)
    }

    pub fn verify_grant(
        &self,
        grant: &SourceAclGrant,
        tenant_id: &str,
        world_id: &str,
        branch_id: &str,
    ) -> SpiResult<()> {
        if self.revoked_grant_ids.contains(&grant.grant_id) {
            return Err(SpiError::AdmissionDenied(format!(
                "source ACL grant '{}' is revoked",
                grant.grant_id
            )));
        }
        let Some(stored) = self.grants.get(&grant.grant_id) else {
            return Err(SpiError::AdmissionDenied(format!(
                "unknown source ACL grant '{}'",
                grant.grant_id
            )));
        };
        let expected_digest = Self::compute_grant_digest(
            &grant.grant_id,
            &grant.tenant_id,
            &grant.world_id,
            &grant.allowed_branch_prefix,
            &grant.allowed_graph_prefix,
        );
        if !constant_time_eq_ascii(expected_digest.as_bytes(), grant.grant_digest.as_bytes())
            || stored != grant
        {
            return Err(SpiError::AdmissionDenied(format!(
                "source ACL grant '{}' digest/body mismatch",
                grant.grant_id
            )));
        }
        if grant.tenant_id != tenant_id {
            return Err(SpiError::AdmissionDenied(format!(
                "grant '{}' tenant mismatch: '{}' vs '{}'",
                grant.grant_id, grant.tenant_id, tenant_id
            )));
        }
        if grant.world_id != world_id {
            return Err(SpiError::AdmissionDenied(format!(
                "grant '{}' world '{}' denies '{world_id}'",
                grant.grant_id, grant.world_id
            )));
        }
        if !branch_id.starts_with(&grant.allowed_branch_prefix) {
            return Err(SpiError::AdmissionDenied(format!(
                "grant '{}' branch prefix '{}' denies '{branch_id}'",
                grant.grant_id, grant.allowed_branch_prefix
            )));
        }
        Ok(())
    }
}

/// Authenticated execution credential bound onto a `TenantSourceAclHook` actor/session slot.
#[derive(Debug, Clone)]
pub struct RequestPrincipal {
    pub tenant_id: String,
    pub binding: TenantBinding,
    pub grant: SourceAclGrant,
}

#[derive(Debug)]
struct TenantAclState {
    registry: TrustedTenantRegistry,
    authority: SourceAclAuthority,
    active_principals: BTreeMap<Option<String>, RequestPrincipal>,
}

/// Fail-closed `AdmissionHook` enforcing HMAC tenant identity & monotonic source ACL grants.
#[derive(Debug)]
pub struct TenantSourceAclHook {
    state: RwLock<TenantAclState>,
}

impl TenantSourceAclHook {
    pub fn new_random() -> SpiResult<Self> {
        Ok(Self {
            state: RwLock::new(TenantAclState {
                registry: TrustedTenantRegistry::new_random()?,
                authority: SourceAclAuthority::default(),
                active_principals: BTreeMap::new(),
            }),
        })
    }

    pub fn from_secret_key(secret_key: [u8; 32]) -> Self {
        Self {
            state: RwLock::new(TenantAclState {
                registry: TrustedTenantRegistry::from_secret_key(secret_key),
                authority: SourceAclAuthority::default(),
                active_principals: BTreeMap::new(),
            }),
        }
    }

    pub fn issue_binding(&self, tenant_id: &str, actor_id: &str) -> SpiResult<TenantBinding> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        guard.registry.issue_binding(tenant_id, actor_id)
    }

    pub fn issue_grant(
        &self,
        grant_id: &str,
        tenant_id: &str,
        world_id: &str,
        allowed_branch_prefix: &str,
        allowed_graph_prefix: &str,
    ) -> SpiResult<SourceAclGrant> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        guard.authority.issue_grant(
            grant_id,
            tenant_id,
            world_id,
            allowed_branch_prefix,
            allowed_graph_prefix,
        )
    }

    pub fn revoke_grant(&self, grant_id: &str) -> SpiResult<bool> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        Ok(guard.authority.revoke_grant(grant_id))
    }

    pub fn set_principal(
        &self,
        actor_scope: Option<String>,
        principal: RequestPrincipal,
    ) -> SpiResult<()> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        guard.active_principals.insert(actor_scope, principal);
        Ok(())
    }

    pub fn clear_principal(&self, actor_scope: &Option<String>) -> SpiResult<()> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        guard.active_principals.remove(actor_scope);
        Ok(())
    }

    fn verify_context(state: &TenantAclState, ctx: &StepContext) -> SpiResult<SourceAclGrant> {
        let Some(principal) = state.active_principals.get(&ctx.actor) else {
            return Err(SpiError::AdmissionDenied(format!(
                "missing active RequestPrincipal for actor scope {:?}",
                ctx.actor
            )));
        };
        if principal.binding.tenant_id != principal.tenant_id {
            return Err(SpiError::AdmissionDenied(
                "principal tenant_id disagrees with binding".into(),
            ));
        }
        if let Some(ref actor) = ctx.actor {
            if &principal.binding.actor_id != actor {
                return Err(SpiError::AdmissionDenied(format!(
                    "actor scope mismatch: expected '{}', bound '{}'",
                    actor, principal.binding.actor_id
                )));
            }
        }
        state.registry.verify_binding(&principal.binding)?;
        state.authority.verify_grant(
            &principal.grant,
            &principal.tenant_id,
            &ctx.world_id,
            &ctx.branch_id,
        )?;
        Ok(principal.grant.clone())
    }
}

impl AdmissionHook for TenantSourceAclHook {
    fn before_step(&self, ctx: &StepContext) -> SpiResult<()> {
        let guard = self
            .state
            .read()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        Self::verify_context(&guard, ctx)?;
        Ok(())
    }

    fn after_step(&self, ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()> {
        let guard = self
            .state
            .read()
            .map_err(|_| SpiError::AdmissionDenied("ACL state lock poisoned".into()))?;
        let grant = Self::verify_context(&guard, ctx)?;
        if !grant.allowed_graph_prefix.is_empty() {
            for quad in proposed
                .quad_inserts
                .iter()
                .chain(proposed.quad_deletes.iter())
            {
                let g_iri = quad.g.as_ref().map(|n| n.0.as_str()).unwrap_or("");
                if !g_iri.starts_with(&grant.allowed_graph_prefix) {
                    return Err(SpiError::AdmissionDenied(format!(
                        "ACL graph write denied on '{g_iri}' (allowed prefix '{}')",
                        grant.allowed_graph_prefix
                    )));
                }
            }
        }
        Ok(())
    }
}

fn validate_segment(label: &str, s: &str) -> SpiResult<()> {
    if s.is_empty() || s.bytes().any(|b| b == 0) {
        return Err(SpiError::AdmissionDenied(format!(
            "invalid {label}: must be non-empty without NUL bytes"
        )));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn constant_time_eq_ascii(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
