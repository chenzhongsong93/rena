//! Fuseki 兼容面 Mandatory Marking / RLS Default-Deny 守卫中间件（Issue #216）。
use crate::auth::{AuthPrincipalKind, VerifiedUser};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_storage::rls::{parse_marking_header_value, PrincipalMarkings, RlsPrincipalTier};
use rena_storage::Dataset;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

pub const HEADER_PRINCIPAL_MARKINGS: &str = "x-rena-principal-markings";

fn rls_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message.into() } })),
    )
        .into_response()
}

/// 解析请求的有效 `PrincipalMarkings`；非受信任代理携带委派头一律 403，非法语法 400。
pub fn resolve_fuseki_principal<D: Dataset>(
    st: &AppState<D>,
    headers: &HeaderMap,
    vu: Option<&VerifiedUser>,
) -> Result<PrincipalMarkings, Box<Response>> {
    let hdr_raw = headers
        .get(HEADER_PRINCIPAL_MARKINGS)
        .map(|v| {
            v.to_str().map_err(|_| {
                Box::new(rls_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_field",
                    "X-Rena-Principal-Markings header must be valid UTF-8",
                ))
            })
        })
        .transpose()?
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(auth) = &st.auth else {
        if hdr_raw.is_some() {
            return Err(Box::new(rls_error(
                StatusCode::FORBIDDEN,
                "untrusted_marking_delegation",
                "X-Rena-Principal-Markings requires an authenticated TrustedPlatformProxy principal",
            )));
        }
        return Ok(PrincipalMarkings {
            tenant: "default".into(),
            principal_id: String::new(),
            tier: RlsPrincipalTier::SystemAdmin,
            allow_markings: BTreeSet::new(),
            deny_markings: BTreeSet::new(),
        });
    };

    let Some(user) = vu else {
        if hdr_raw.is_some() {
            return Err(Box::new(rls_error(
                StatusCode::FORBIDDEN,
                "untrusted_marking_delegation",
                "X-Rena-Principal-Markings requires an authenticated TrustedPlatformProxy principal",
            )));
        }
        return Ok(PrincipalMarkings {
            tenant: "default".into(),
            principal_id: String::new(),
            tier: RlsPrincipalTier::RestrictedCaller,
            allow_markings: BTreeSet::new(),
            deny_markings: BTreeSet::new(),
        });
    };

    let (kind, _profile) = auth.caller_profile(&user.tenant, &user.user);
    let (base_allow, mut eff_deny) = auth.caller_markings(&user.tenant, &user.user);
    let tier = match kind {
        AuthPrincipalKind::AutonomousAgent => RlsPrincipalTier::RestrictedCaller,
        AuthPrincipalKind::HumanAuthor => RlsPrincipalTier::HumanAuthor,
        AuthPrincipalKind::TrustedPlatformProxy => RlsPrincipalTier::TrustedPlatformProxy,
        AuthPrincipalKind::SystemAdmin => RlsPrincipalTier::SystemAdmin,
    };

    let eff_allow = if let Some(raw) = hdr_raw {
        if kind != AuthPrincipalKind::TrustedPlatformProxy || user.user.is_empty() {
            return Err(Box::new(rls_error(
                StatusCode::FORBIDDEN,
                "untrusted_marking_delegation",
                "X-Rena-Principal-Markings requires an authenticated TrustedPlatformProxy principal",
            )));
        }
        let (hdr_allow, hdr_deny) = parse_marking_header_value(raw).map_err(|msg| {
            Box::new(rls_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_field",
                msg,
            ))
        })?;
        eff_deny.extend(hdr_deny);
        match hdr_allow {
            Some(req_allow) => base_allow.intersection(&req_allow).cloned().collect(),
            None => base_allow,
        }
    } else {
        base_allow
    };

    Ok(PrincipalMarkings {
        tenant: user.tenant.clone(),
        principal_id: user.user.clone(),
        tier,
        allow_markings: eff_allow,
        deny_markings: eff_deny,
    })
}

/// 从路径提取 `(dataset_name, sub_path)`，识别 `/dataset/{ds}[/...]` 与 `/$/datasets/{ds}/rulesets...`。
fn extract_dataset_target(path: &str) -> Option<(&str, &str)> {
    if let Some(rest) = path.strip_prefix("/dataset/") {
        if rest.starts_with("$/") || rest == "$" {
            return None;
        }
        return match rest.split_once('/') {
            Some((ds, tail)) if !ds.is_empty() => Some((ds, tail)),
            None if !rest.is_empty() => Some((rest, "")),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix("/$/datasets/") {
        if let Some((ds, tail)) = rest.split_once('/') {
            if !ds.is_empty() && (tail == "rulesets" || tail.starts_with("rulesets/")) {
                return Some((ds, tail));
            }
        }
    }
    None
}

fn is_whitelisted_read(tail: &str, method: &Method, raw_query: Option<&str>) -> bool {
    match tail {
        "sparql" | "query" => match *method {
            Method::GET | Method::HEAD => crate::protocol_dataset::has_query_param(raw_query),
            Method::POST => true,
            _ => false,
        },
        "data" => matches!(*method, Method::GET | Method::HEAD),
        _ => false,
    }
}

/// Fuseki 兼容层 Default-Deny 中间件：启用 marking 策略时仅放行受滤读面；`/export` 恒拒。
pub async fn fuseki_rls_guard_middleware<D>(
    State(st): State<AppState<D>>,
    mut req: Request<Body>,
    next: Next,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let path = req.uri().path();
    if crate::auth::is_exempt(path) || path == "/$/ready" {
        return next.run(req).await;
    }

    let vu = req.extensions().get::<VerifiedUser>().cloned();
    let pm = match resolve_fuseki_principal(&st, req.headers(), vu.as_ref()) {
        Ok(pm) => pm,
        Err(resp) => return *resp,
    };

    if let (Some(port), Some((ds, tail))) = (
        st.rls_port.as_ref(),
        extract_dataset_target(req.uri().path()),
    ) {
        if let Ok(Some(dataset)) = st.dataset_arc(ds) {
            let inc = Arc::as_ptr(&dataset) as usize;
            let active = match dataset.default_graph() {
                Ok(g) => match port.is_marking_policy_active(&g, inc, ds) {
                    Ok(v) => v,
                    Err(e) => {
                        return rls_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "rls_policy_error",
                            e.to_string(),
                        );
                    }
                },
                Err(e) => {
                    return rls_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "rls_storage_error",
                        e.to_string(),
                    );
                }
            };
            if active {
                if tail == "export" {
                    return rls_error(
                        StatusCode::FORBIDDEN,
                        "direct_unmediated_endpoint_forbidden",
                        format!("direct /dataset/{ds}/export is forbidden while marking policy is active"),
                    );
                }
                let is_admin_unrestricted =
                    pm.tier == RlsPrincipalTier::SystemAdmin && pm.deny_markings.is_empty();
                if !is_admin_unrestricted
                    && !is_whitelisted_read(tail, req.method(), req.uri().query())
                {
                    return rls_error(
                        StatusCode::FORBIDDEN,
                        "direct_unmediated_endpoint_forbidden",
                        format!("direct endpoint '/dataset/{ds}/{tail}' is forbidden while marking policy is active"),
                    );
                }
            }
        }
    }

    req.extensions_mut().insert(pm);
    next.run(req).await
}
