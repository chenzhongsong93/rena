use crate::state::ApiServerState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_plugin_spi::{
    parse_marking_header, ApiOp, CallerPrincipalKind, HttpVerb, McpProfile, PluginResponse,
};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const HEADER_ON_BEHALF_OF: &str = "x-rena-on-behalf-of";
pub const HEADER_PRINCIPAL_MARKINGS: &str = "x-rena-principal-markings";
pub const HEADER_MCP_PROFILE: &str = "x-rena-mcp-profile";

const MAX_CREATE_ACL_BYTES: usize = 64 * 1024;

/// Verified caller identity attached to request extensions by `auth_middleware`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApiCallerIdentity {
    pub tenant: String,
    pub user: String,
    pub principal_kind: CallerPrincipalKind,
    pub max_mcp_profile: McpProfile,
    pub allow_markings: BTreeSet<String>,
    pub deny_markings: BTreeSet<String>,
}

impl ApiCallerIdentity {
    /// Fail-closed constructor defaulting to `AutonomousAgent` / `McpProfile::Agent`.
    pub fn agent(tenant: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            user: user.into(),
            principal_kind: CallerPrincipalKind::AutonomousAgent,
            max_mcp_profile: McpProfile::Agent,
            allow_markings: BTreeSet::new(),
            deny_markings: BTreeSet::new(),
        }
    }
}

/// Resolves effective Mandatory RLS markings: only `TrustedPlatformProxy` may send `X-Rena-Principal-Markings`,
/// which may only shrink `allow` (intersection) and add to `deny` (union).
pub fn resolve_verified_markings(
    identity: Option<&ApiCallerIdentity>,
    header_value: Option<&str>,
) -> Result<(BTreeSet<String>, BTreeSet<String>), PluginResponse> {
    let base_allow = identity
        .map(|id| id.allow_markings.clone())
        .unwrap_or_default();
    let mut eff_deny = identity
        .map(|id| id.deny_markings.clone())
        .unwrap_or_default();
    let Some(raw) = header_value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((base_allow, eff_deny));
    };
    let is_proxy = identity.is_some_and(|id| {
        id.principal_kind == CallerPrincipalKind::TrustedPlatformProxy && !id.user.is_empty()
    });
    if !is_proxy {
        return Err(PluginResponse::error(
            403,
            "untrusted_marking_delegation",
            "X-Rena-Principal-Markings requires an authenticated TrustedPlatformProxy principal",
            None,
        ));
    }
    let (hdr_allow, hdr_deny) = parse_marking_header(raw)
        .map_err(|msg| PluginResponse::error(400, "invalid_request_field", msg, None))?;
    let eff_allow = match hdr_allow {
        Some(req_allow) => base_allow.intersection(&req_allow).cloned().collect(),
        None => base_allow,
    };
    eff_deny.extend(hdr_deny);
    Ok((eff_allow, eff_deny))
}

/// Validates and extracts delegated `on_behalf_of` identity, rejecting any non-`TrustedPlatformProxy` impersonation (`403`).
pub fn resolve_verified_on_behalf_of(
    identity: Option<&ApiCallerIdentity>,
    header_value: Option<&str>,
    arg_value: Option<&str>,
) -> Result<Option<String>, PluginResponse> {
    let hdr = header_value.map(str::trim).filter(|s| !s.is_empty());
    let arg = arg_value.map(str::trim).filter(|s| !s.is_empty());
    let chosen = match (hdr, arg) {
        (Some(h), Some(a)) if h != a => {
            return Err(PluginResponse::error(
                400,
                "BAD_REQUEST",
                "conflicting on_behalf_of header and argument",
                None,
            ));
        }
        (Some(h), _) => h,
        (None, Some(a)) => a,
        (None, None) => return Ok(None),
    };
    let is_proxy = identity.is_some_and(|id| {
        id.principal_kind == CallerPrincipalKind::TrustedPlatformProxy && !id.user.is_empty()
    });
    if !is_proxy {
        return Err(PluginResponse::error(
            403,
            "FORBIDDEN",
            "on_behalf_of requires an authenticated TrustedPlatformProxy principal",
            None,
        ));
    }
    Ok(Some(chosen.to_string()))
}

/// Parses optional requested MCP profile from `X-Rena-Mcp-Profile` header or `?profile=` query parameter.
pub fn parse_requested_mcp_profile(headers: &HeaderMap, query: Option<&str>) -> Option<McpProfile> {
    if let Some(raw) = headers
        .get(HEADER_MCP_PROFILE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(McpProfile::parse(raw).unwrap_or(McpProfile::Agent));
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k == "profile" && !v.trim().is_empty() {
                return Some(McpProfile::parse(v).unwrap_or(McpProfile::Agent));
            }
        }
    }
    None
}

/// Computes effective `/mcp` profile: authenticated routes clamp monotonically `min(cred_max, requested)`.
pub fn resolve_effective_mcp_profile(
    has_authenticator: bool,
    identity: Option<&ApiCallerIdentity>,
    requested: Option<McpProfile>,
) -> McpProfile {
    let cred_max = if has_authenticator {
        identity
            .map(|id| id.max_mcp_profile)
            .unwrap_or(McpProfile::Agent)
    } else {
        McpProfile::Admin
    };
    match requested {
        Some(req) => cred_max.min(req),
        None => cred_max,
    }
}

/// RAII cancellation guard flipping `token` to `true` if dropped before [`CancelOnDrop::disarm`].
pub struct CancelOnDrop {
    token: Arc<AtomicBool>,
    armed: bool,
}

impl CancelOnDrop {
    pub fn new() -> Self {
        Self {
            token: Arc::new(AtomicBool::new(false)),
            armed: true,
        }
    }

    pub fn token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.token)
    }

    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Default for CancelOnDrop {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.store(true, Ordering::SeqCst);
        }
    }
}

/// Pluggable authentication policy consumed by `rena-apiserver`.
pub trait ApiAuthenticator: Send + Sync {
    fn authenticate(&self, headers: &HeaderMap) -> Result<ApiCallerIdentity, String>;
}

/// Pluggable scope-aware authorization policy consumed by `rena-apiserver`.
pub trait ApiAuthorizer: Send + Sync {
    fn authorize(&self, tenant: &str, user: &str, scope: &str, op: ApiOp) -> bool;

    /// Checks whether the caller holds sufficient authorization to list gateway discovery/MCP metadata.
    fn authorize_discovery(&self, tenant: &str, user: &str) -> bool {
        self.authorize(tenant, user, "*", ApiOp::Read)
            || self.authorize(tenant, user, "default", ApiOp::Read)
    }
}

pub(crate) fn is_health_path(path: &str) -> bool {
    path == "/v1/health"
}

fn json_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = PluginResponse::error(status.as_u16(), code, message, None).body;
    (status, Json(body)).into_response()
}

/// Enforces authentication on all non-health gateway endpoints (`401` on failure).
pub(crate) async fn auth_middleware(
    State(state): State<ApiServerState>,
    mut req: Request,
    next: Next,
) -> Response {
    if is_health_path(req.uri().path()) {
        return next.run(req).await;
    }
    let Some(auth) = state.authenticator() else {
        return next.run(req).await;
    };
    match auth.authenticate(req.headers()) {
        Ok(identity) => {
            if !identity.user.is_empty() {
                req.extensions_mut().insert(identity);
            }
            next.run(req).await
        }
        Err(reason) => {
            tracing::warn!(
                method = %req.method(),
                path = %req.uri().path(),
                reason = %reason,
                "apiserver auth rejected (401)"
            );
            let body = PluginResponse::error(
                StatusCode::UNAUTHORIZED.as_u16(),
                "UNAUTHORIZED",
                "authentication required",
                None,
            )
            .body;
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, r#"Basic realm="rena""#)],
                Json(body),
            )
                .into_response()
        }
    }
}

/// Enforces fail-closed scope/operation ACL checks across gateway HTTP routes (`403` on denial).
pub(crate) async fn acl_middleware(
    State(state): State<ApiServerState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if is_health_path(path) {
        return next.run(req).await;
    }
    let Some(acl) = state.authorizer() else {
        return next.run(req).await;
    };
    let Some(identity) = req.extensions().get::<ApiCallerIdentity>().cloned() else {
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "authenticated caller identity is required by active ACL policy",
        );
    };

    if is_discovery_or_mcp_path(path, req.method()) {
        if acl.authorize_discovery(&identity.tenant, &identity.user) {
            return next.run(req).await;
        }
        tracing::warn!(
            tenant = %identity.tenant,
            user = %identity.user,
            path = %path,
            "apiserver discovery/mcp ACL denied (403)"
        );
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "caller is not permitted to access this resource",
        );
    }

    if let Some(ds_acl) = classify_datasets_acl(path, req.method()) {
        match ds_acl {
            DatasetAclKind::List => {
                if acl.authorize_discovery(&identity.tenant, &identity.user) {
                    return next.run(req).await;
                }
            }
            DatasetAclKind::Create => {
                let (parts, body) = req.into_parts();
                let bytes = match axum::body::to_bytes(body, MAX_CREATE_ACL_BYTES).await {
                    Ok(b) => b,
                    Err(_) => {
                        return json_error_response(
                            StatusCode::FORBIDDEN,
                            "FORBIDDEN",
                            "unable to inspect dataset creation ACL payload",
                        );
                    }
                };
                let target = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "*".to_string());
                if acl.authorize(&identity.tenant, &identity.user, &target, ApiOp::Admin) {
                    let rebuilt = Request::from_parts(parts, Body::from(bytes));
                    return next.run(rebuilt).await;
                }
            }
            DatasetAclKind::Target(ds, op) => {
                if acl.authorize(&identity.tenant, &identity.user, &ds, op) {
                    return next.run(req).await;
                }
            }
        }
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "caller lacks required dataset permission",
        );
    }

    let Some(parsed) = parse_gvr_http_path(path, &state) else {
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "unrecognized gateway path denied by ACL policy",
        );
    };
    let Ok(verb) = HttpVerb::try_from(req.method().as_str()) else {
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "unsupported HTTP method denied by ACL policy",
        );
    };
    let Some(op) = state.classify_http_op(
        &parsed.group,
        &parsed.version,
        verb,
        &parsed.relative_path,
        parsed.dataset.is_some(),
    ) else {
        return json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "unregistered extension route denied by ACL policy",
        );
    };

    let target_dataset = parsed
        .dataset
        .as_deref()
        .unwrap_or_else(|| state.default_dataset_name());
    if acl.authorize(&identity.tenant, &identity.user, target_dataset, op) {
        next.run(req).await
    } else {
        tracing::warn!(
            tenant = %identity.tenant,
            user = %identity.user,
            dataset = %target_dataset,
            op = ?op,
            path = %path,
            "apiserver ACL denied (403)"
        );
        json_error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "caller lacks required dataset permission",
        )
    }
}

enum DatasetAclKind {
    List,
    Create,
    Target(String, ApiOp),
}

fn classify_datasets_acl(path: &str, method: &Method) -> Option<DatasetAclKind> {
    if path == "/v1/datasets" {
        return match *method {
            Method::GET => Some(DatasetAclKind::List),
            Method::POST => Some(DatasetAclKind::Create),
            _ => None,
        };
    }
    let rest = path.strip_prefix("/v1/datasets/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    match segs.as_slice() {
        [ds] if !ds.is_empty() && *ds != "." && *ds != ".." => match *method {
            Method::GET => Some(DatasetAclKind::Target((*ds).to_string(), ApiOp::Read)),
            Method::DELETE => Some(DatasetAclKind::Target((*ds).to_string(), ApiOp::Admin)),
            _ => None,
        },
        [ds, "compact"] | [ds, "backup"]
            if !ds.is_empty() && *ds != "." && *ds != ".." && *method == Method::POST =>
        {
            Some(DatasetAclKind::Target((*ds).to_string(), ApiOp::Admin))
        }
        _ => None,
    }
}

fn is_discovery_or_mcp_path(path: &str, method: &Method) -> bool {
    if path == "/mcp" {
        return true;
    }
    if *method != Method::GET {
        return false;
    }
    if path == "/v1/plugins" || path == "/v1/api" || path == "/v1/openapi.json" {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/v1/api/") {
        let segs: Vec<&str> = rest.split('/').collect();
        return segs.len() == 2 && !segs[0].is_empty() && !segs[1].is_empty();
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedGvrPath {
    pub(crate) group: String,
    pub(crate) version: String,
    pub(crate) dataset: Option<String>,
    pub(crate) relative_path: String,
}

/// Parses `/v1/api/{group}/{version}[/datasets/{dataset}]/{relative...}` or
/// `/v1/datasets/{dataset}/{group}/{relative...}` (resolving `preferred_version`) into GVR components.
pub(crate) fn parse_gvr_http_path(path: &str, state: &ApiServerState) -> Option<ParsedGvrPath> {
    parse_gvr_http_path_with(path, |group| state.preferred_version(group))
}

pub(crate) fn parse_gvr_http_path_with<F>(path: &str, resolve_version: F) -> Option<ParsedGvrPath>
where
    F: FnOnce(&str) -> Option<String>,
{
    if let Some(rest) = path.strip_prefix("/v1/datasets/") {
        let mut parts = rest.split('/');
        let dataset = parts.next()?.trim();
        let group = parts.next()?;
        if !is_valid_dataset_name(dataset)
            || group.is_empty()
            || matches!(group, "." | ".." | "compact" | "backup")
        {
            return None;
        }
        let tail_segments: Vec<&str> = parts.collect();
        if tail_segments.is_empty()
            || tail_segments
                .iter()
                .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            return None;
        }
        let version = resolve_version(group)?;
        return Some(ParsedGvrPath {
            group: group.to_string(),
            version,
            dataset: Some(dataset.to_string()),
            relative_path: format!("/{}", tail_segments.join("/")),
        });
    }
    let rest = path.strip_prefix("/v1/api/")?;
    let mut parts = rest.split('/');
    let group = parts.next()?.trim();
    let version = parts.next()?.trim();
    if group.is_empty() || version.is_empty() {
        return None;
    }
    let tail_segments: Vec<&str> = parts.collect();
    if tail_segments.is_empty() {
        return None;
    }
    parse_gvr_tail(group, version, &tail_segments)
}

pub(crate) fn parse_gvr_tail(
    group: &str,
    version: &str,
    tail_segments: &[&str],
) -> Option<ParsedGvrPath> {
    if tail_segments.is_empty() {
        return None;
    }
    if tail_segments[0] == "datasets" {
        if tail_segments.len() < 3 {
            return None;
        }
        let dataset = tail_segments[1];
        if !is_valid_dataset_name(dataset) {
            return None;
        }
        let rel = &tail_segments[2..];
        if rel.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
            return None;
        }
        return Some(ParsedGvrPath {
            group: group.to_string(),
            version: version.to_string(),
            dataset: Some(dataset.to_string()),
            relative_path: format!("/{}", rel.join("/")),
        });
    }
    if tail_segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return None;
    }
    Some(ParsedGvrPath {
        group: group.to_string(),
        version: version.to_string(),
        dataset: None,
        relative_path: format!("/{}", tail_segments.join("/")),
    })
}

pub(crate) fn is_valid_dataset_name(name: &str) -> bool {
    if matches!(name, "$" | "admin" | "." | "..") {
        return false;
    }
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}
