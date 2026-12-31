use crate::auth::{AuthPrincipalKind, VerifiedUser};
use crate::state::AppState;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_oag::tools::OagTool;
use rena_storage::{Dataset, Graph};
use rmcp::model::{ErrorCode, ErrorData};
use serde_json::json;
use std::sync::Arc;

pub(crate) const MCP_FORBIDDEN_CODE: i32 = -32003;

/// Detects whether dataset `ds` hosts Living Ontology causal branches without depending on `rena-world-*`.
pub fn is_live_branch_dataset<D: Dataset>(st: &AppState<D>, ds: &str) -> bool {
    if let Ok(datasets) = st.datasets.read() {
        if let Some(dataset) = datasets.get(ds) {
            if let Ok(g) = dataset.default_graph() {
                if g.named_graphs().any(|ng| {
                    ng.0.starts_with("urn:rena:world:") || ng.0.starts_with("urn:rena:lo:")
                }) {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `true` when authentication is active and caller resolves to `AutonomousAgent` (fail-closed if missing identity).
pub(crate) fn caller_is_autonomous_agent<D: Dataset>(
    st: &AppState<D>,
    vu: Option<&VerifiedUser>,
) -> bool {
    let Some(auth) = &st.auth else {
        return false;
    };
    let Some(user) = vu else {
        return true;
    };
    let (kind, _) = auth.caller_profile(&user.tenant, &user.user);
    kind == AuthPrincipalKind::AutonomousAgent
}

/// Enforces `DEC-016` fail-closed access rules for legacy dataset OAG/MCP endpoints.
pub(crate) fn check_oag_access<D: Dataset>(
    st: &AppState<D>,
    ds: &str,
    vu: Option<&VerifiedUser>,
    tool: Option<&OagTool>,
) -> Result<(), String> {
    if !caller_is_autonomous_agent(st, vu) {
        return Ok(());
    }
    if is_live_branch_dataset(st, ds) {
        return Err(format!(
            "403 FORBIDDEN: AutonomousAgent cannot access legacy /dataset/{ds}/mcp or /oag/tools on a live causal branch dataset; use unified /mcp with explicit perspective"
        ));
    }
    if let Some(t) = tool {
        if !t.perspective_safe {
            return Err(format!(
                "403 FORBIDDEN: OAG tool '{}' is not declared oag:perspectiveSafe true for AutonomousAgent",
                t.name
            ));
        }
    }
    Ok(())
}

/// Filters static-dataset OAG tools visible to `AutonomousAgent`, rejecting when only unsafe tools exist.
pub(crate) fn filter_tools_for_caller<D: Dataset>(
    st: &AppState<D>,
    ds: &str,
    vu: Option<&VerifiedUser>,
    tools: Vec<Arc<OagTool>>,
) -> Result<Vec<Arc<OagTool>>, String> {
    if !caller_is_autonomous_agent(st, vu) {
        return Ok(tools);
    }
    check_oag_access(st, ds, vu, None)?;
    if tools.is_empty() {
        return Ok(tools);
    }
    let safe: Vec<Arc<OagTool>> = tools.into_iter().filter(|t| t.perspective_safe).collect();
    if safe.is_empty() {
        return Err(format!(
            "403 FORBIDDEN: no OAG tools on dataset '{ds}' are marked oag:perspectiveSafe true for AutonomousAgent"
        ));
    }
    Ok(safe)
}

pub(crate) fn forbidden_http_response(msg: String) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "FORBIDDEN", "message": msg })),
    )
        .into_response()
}

pub(crate) fn forbidden_mcp_error(msg: String) -> ErrorData {
    ErrorData::new(
        ErrorCode(MCP_FORBIDDEN_CODE),
        msg,
        Some(json!({ "http_status": 403, "code": "FORBIDDEN" })),
    )
}
