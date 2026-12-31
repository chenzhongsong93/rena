use crate::auth::{acl_middleware, auth_middleware, parse_gvr_http_path, ApiCallerIdentity};
use crate::mcp::{build_mcp_service, UnifiedMcpService};
use crate::state::ApiServerState;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use rena_plugin_spi::{
    HttpVerb, PluginCaller, PluginError, PluginHealthStatus, PluginRequest, PluginResponse,
    RequestTransport, API_PROTOCOL_V1, PLUGIN_CONTRACT_V1,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};

#[derive(Clone)]
pub(crate) struct GatewayRouterState {
    pub(crate) api: ApiServerState,
    pub(crate) mcp: Arc<UnifiedMcpService>,
}

/// Builds the complete `rena-apiserver` HTTP + Streamable HTTP MCP router.
pub fn router(state: ApiServerState) -> Router {
    let mcp = build_mcp_service(state.clone());
    let ctx = GatewayRouterState {
        api: state.clone(),
        mcp,
    };

    let base = Router::new()
        .route("/v1/health", get(health_handler))
        .route("/v1/plugins", get(plugins_handler))
        .route("/v1/openapi.json", get(openapi_handler))
        .route("/v1/api", get(api_groups_handler))
        .route("/v1/api/{group}/{version}", get(api_version_handler))
        .route(
            "/v1/datasets",
            get(crate::datasets_http::list_datasets).post(crate::datasets_http::create_dataset),
        )
        .route(
            "/v1/datasets/{dataset}",
            get(crate::datasets_http::get_dataset).delete(crate::datasets_http::delete_dataset),
        )
        .route(
            "/v1/datasets/{dataset}/compact",
            post(crate::datasets_http::compact_dataset),
        )
        .route(
            "/v1/datasets/{dataset}/backup",
            post(crate::datasets_http::backup_dataset),
        )
        .route(
            "/v1/datasets/{dataset}/{group}/{*tail}",
            any(dynamic_gvr_handler),
        )
        .route(
            "/v1/api/{group}/{version}/{*tail}",
            any(dynamic_gvr_handler),
        )
        .route("/mcp", any(mcp_handler))
        .fallback(fallback_not_found)
        .with_state(ctx)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            acl_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    if state.config().allow_cors {
        base.layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
    } else {
        base
    }
}

/// Translates any `PluginError` into a standard `rena-api/1` JSON error response.
pub fn plugin_error_response(err: &PluginError) -> PluginResponse {
    match err {
        PluginError::NotFound(msg) => PluginResponse::error(404, "NOT_FOUND", msg.clone(), None),
        PluginError::BadRequest(msg)
        | PluginError::InvalidOperation(msg)
        | PluginError::InvalidManifest(msg) => {
            PluginResponse::error(400, "BAD_REQUEST", msg.clone(), None)
        }
        PluginError::UnprocessableEntity(msg) => {
            let code = if msg.contains("FOCUS_BUDGET_EXCEEDED") {
                "FOCUS_BUDGET_EXCEEDED"
            } else {
                "UNPROCESSABLE_ENTITY"
            };
            PluginResponse::error(422, code, msg.clone(), None)
        }
        PluginError::Conflict(msg) => PluginResponse::error(409, "CONFLICT", msg.clone(), None),
        PluginError::Forbidden(msg) => PluginResponse::error(403, "FORBIDDEN", msg.clone(), None),
        PluginError::TooManyRequests(msg) => {
            PluginResponse::error(429, "RESOURCE_EXHAUSTED", msg.clone(), None)
        }
        PluginError::PayloadTooLarge(msg) => {
            PluginResponse::error(413, "PAYLOAD_TOO_LARGE", msg.clone(), None)
        }
        PluginError::NotAcceptable(msg) => {
            PluginResponse::error(406, "NOT_ACCEPTABLE", msg.clone(), None)
        }
        PluginError::PreconditionRequired(msg) => {
            PluginResponse::error(428, "PRECONDITION_REQUIRED", msg.clone(), None)
        }
        PluginError::Structured {
            status,
            code,
            message,
            details,
        } => PluginResponse::error(
            *status,
            code.clone(),
            message.clone(),
            Some(details.clone()),
        ),
        PluginError::ServiceUnavailable(msg) => {
            PluginResponse::error(503, "SERVICE_UNAVAILABLE", msg.clone(), None)
        }
        PluginError::DuplicatePluginId(msg)
        | PluginError::DuplicateRoute(msg)
        | PluginError::DuplicateMcpTool(msg) => {
            PluginResponse::error(409, "CONFLICT", msg.clone(), None)
        }
        PluginError::DuplicateApiGroupVersion { group, version } => PluginResponse::error(
            409,
            "CONFLICT",
            format!("duplicate api group/version '{group}/{version}'"),
            None,
        ),
        PluginError::MissingDependency {
            plugin_id,
            dependency,
        } => PluginResponse::error(
            500,
            "MISSING_DEPENDENCY",
            format!("plugin '{plugin_id}' requires missing dependency '{dependency}'"),
            None,
        ),
        PluginError::Internal(msg) => {
            PluginResponse::error(500, "INTERNAL_ERROR", msg.clone(), None)
        }
    }
}

async fn health_handler(State(ctx): State<GatewayRouterState>) -> Json<Value> {
    let entries = ctx.api.list_plugins();
    let total = entries.len();
    let ready = entries.iter().filter(|e| e.health.is_ready()).count();
    let degraded: Vec<Value> = entries
        .iter()
        .filter(|e| !e.health.is_ready())
        .map(|e| {
            let reason = match &e.health.status {
                PluginHealthStatus::Ready => "",
                PluginHealthStatus::Degraded { reason } => reason.as_str(),
                PluginHealthStatus::Unavailable { reason } => reason.as_str(),
            };
            json!({
                "id": e.manifest.id,
                "status": e.health.status,
                "reason": reason,
            })
        })
        .collect();
    let overall = if degraded.is_empty() {
        "ok"
    } else {
        "degraded"
    };
    Json(json!({
        "status": overall,
        "protocol": API_PROTOCOL_V1,
        "contract": PLUGIN_CONTRACT_V1,
        "plugins_total": total,
        "plugins_ready": ready,
        "degraded": degraded,
    }))
}

async fn plugins_handler(State(ctx): State<GatewayRouterState>) -> Json<Value> {
    let plugins = ctx.api.list_plugins();
    Json(json!({
        "contract": PLUGIN_CONTRACT_V1,
        "plugins": plugins,
    }))
}

async fn openapi_handler(State(ctx): State<GatewayRouterState>) -> Json<Value> {
    Json(crate::openapi::build_openapi_document(&ctx.api))
}

async fn api_groups_handler(State(ctx): State<GatewayRouterState>) -> Json<Value> {
    let groups = ctx.api.list_api_groups();
    Json(json!({
        "protocol": API_PROTOCOL_V1,
        "groups": groups,
    }))
}

async fn api_version_handler(
    Path((group, version)): Path<(String, String)>,
    State(ctx): State<GatewayRouterState>,
) -> Response {
    match ctx.api.discover_api_version(&group, &version) {
        Some(discovery) => (StatusCode::OK, Json(discovery)).into_response(),
        None => error_into_response(PluginResponse::error(
            404,
            "NOT_FOUND",
            format!("API group/version '{group}/{version}' not registered"),
            None,
        )),
    }
}

async fn mcp_handler(State(ctx): State<GatewayRouterState>, req: Request) -> Response {
    let resp = ctx.mcp.handle(req).await;
    resp.map(axum::body::Body::new)
}

async fn dynamic_gvr_handler(State(ctx): State<GatewayRouterState>, req: Request) -> Response {
    let method_str = req.method().as_str().to_string();
    let Ok(verb) = HttpVerb::try_from(method_str.as_str()) else {
        return error_into_response(PluginResponse::error(
            405,
            "METHOD_NOT_ALLOWED",
            format!("HTTP method '{method_str}' is not supported by GVR gateway"),
            None,
        ));
    };

    let uri = req.uri().clone();
    let Some(parsed) = parse_gvr_http_path(uri.path(), &ctx.api) else {
        return error_into_response(PluginResponse::error(
            404,
            "NOT_FOUND",
            format!("invalid or incomplete GVR path '{}'", uri.path()),
            None,
        ));
    };

    let Some(route) = ctx.api.resolve_http(
        &parsed.group,
        &parsed.version,
        verb,
        &parsed.relative_path,
        parsed.dataset.is_some(),
    ) else {
        return error_into_response(PluginResponse::error(
            404,
            "NOT_FOUND",
            format!(
                "no registered operation matches {} {}",
                verb.as_str(),
                uri.path()
            ),
            None,
        ));
    };

    let bound_dataset = if route.scope.binds_dataset() {
        let target = parsed
            .dataset
            .unwrap_or_else(|| ctx.api.default_dataset_name().to_string());
        if let Some(admin) = ctx.api.dataset_admin() {
            if !admin.exists(&target) {
                return error_into_response(PluginResponse::error(
                    404,
                    "NOT_FOUND",
                    format!("dataset '{target}' does not exist or has been deleted"),
                    None,
                ));
            }
        }
        Some(target)
    } else {
        None
    };

    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut forward_headers = BTreeMap::new();
    for key in ["if-match", "if-none-match", "accept", "x-request-id"] {
        if let Some(val) = req.headers().get(key).and_then(|v| v.to_str().ok()) {
            forward_headers.insert(key.to_string(), val.to_string());
        }
    }
    let header_obo = req
        .headers()
        .get(crate::auth::HEADER_ON_BEHALF_OF)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let header_markings = req
        .headers()
        .get(crate::auth::HEADER_PRINCIPAL_MARKINGS)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase());
    let caller_identity = req.extensions().get::<ApiCallerIdentity>().cloned();
    let query_params = parse_query_params(uri.query());
    let full_path = uri.path().to_string();

    let bytes = match axum::body::to_bytes(req.into_body(), ctx.api.config().max_body_bytes).await {
        Ok(b) => b,
        Err(err) => {
            return error_into_response(PluginResponse::error(
                413,
                "PAYLOAD_TOO_LARGE",
                format!("failed to read request body: {err}"),
                None,
            ));
        }
    };

    let body = match parse_body_value(&bytes, content_type.as_deref()) {
        Ok(val) => val,
        Err(msg) => {
            return error_into_response(PluginResponse::error(400, "INVALID_JSON", msg, None));
        }
    };

    let body_obo = body.get("on_behalf_of").and_then(Value::as_str);
    let verified_obo = match crate::auth::resolve_verified_on_behalf_of(
        caller_identity.as_ref(),
        header_obo.as_deref(),
        body_obo,
    ) {
        Ok(obo) => obo,
        Err(denied) => return error_into_response(denied),
    };
    let (allow_markings, deny_markings) = match crate::auth::resolve_verified_markings(
        caller_identity.as_ref(),
        header_markings.as_deref(),
    ) {
        Ok(m) => m,
        Err(denied) => return error_into_response(denied),
    };
    let caller = match caller_identity {
        Some(id) => PluginCaller {
            tenant: Some(id.tenant),
            user: Some(id.user),
            authenticated: true,
            principal_kind: id.principal_kind,
            max_mcp_profile: id.max_mcp_profile,
            on_behalf_of: verified_obo,
            effective_mcp_profile: id.max_mcp_profile,
            allow_markings,
            deny_markings,
        },
        None => PluginCaller::default(),
    };

    let plugin_req = PluginRequest {
        operation_id: route.operation.id,
        group: route.group,
        version: route.version,
        resource: route.operation.resource,
        dataset: bound_dataset,
        http_method: verb,
        path: full_path,
        path_params: route.path_params,
        query_params,
        body,
        caller,
        transport: RequestTransport::Http,
        request_id,
        headers: forward_headers,
    };

    let plugin = route.plugin;
    let cancel_guard = crate::auth::CancelOnDrop::new();
    let cancel_token = cancel_guard.token();
    let outcome =
        tokio::task::spawn_blocking(move || plugin.handle_with_cancel(plugin_req, cancel_token))
            .await;
    cancel_guard.disarm();
    let resp = match outcome {
        Ok(Ok(ok_resp)) => ok_resp,
        Ok(Err(plugin_err)) => plugin_error_response(&plugin_err),
        Err(join_err) => PluginResponse::error(
            500,
            "INTERNAL_ERROR",
            format!("plugin dispatch task aborted: {join_err}"),
            None,
        ),
    };
    error_into_response(resp)
}

async fn fallback_not_found(req: Request) -> Response {
    error_into_response(PluginResponse::error(
        404,
        "NOT_FOUND",
        format!(
            "endpoint '{}' not found on rena-apiserver",
            req.uri().path()
        ),
        None,
    ))
}

pub(crate) fn error_into_response(plugin_resp: PluginResponse) -> Response {
    let status =
        StatusCode::from_u16(plugin_resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(plugin_resp.body)).into_response();
    for (k, v) in plugin_resp.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            response.headers_mut().insert(name, val);
        }
    }
    response
}

fn parse_body_value(bytes: &[u8], content_type: Option<&str>) -> Result<Value, String> {
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => Ok(v),
        Err(err) => {
            let is_json_ct = content_type.is_none_or(|ct| ct.contains("json"));
            if is_json_ct {
                Err(format!("invalid JSON payload: {err}"))
            } else {
                let raw = std::str::from_utf8(bytes)
                    .map_err(|_| "request body is not valid UTF-8".to_string())?;
                Ok(json!({
                    "raw": raw,
                    "content_type": content_type.unwrap_or("text/plain"),
                }))
            }
        }
    }
}

fn parse_query_params(query: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(q) = query else {
        return map;
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode_query_component(raw_k);
        let v = decode_query_component(raw_v);
        if !k.is_empty() {
            map.insert(k, v);
        }
    }
    map
}

fn decode_query_component(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
