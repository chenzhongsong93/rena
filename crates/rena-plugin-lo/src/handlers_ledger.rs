//! `urn:rena:lo:ledger` HTTP / MCP 薄适配器与账本/提案共享校验辅助（WP-4 `#219`）。
//!
//! 严格红线：
//! - 所有写与管理动作一律拒收 `ablate`；
//! - `If-Match` 按域严格校验 `"ledger:<u64>"`，禁 `*` 通配与跨域名误用；
//! - 正典写遵守 `H-5`（`require_exempt_for_canonical`）；
//! - MCP 分派内二次校验 `effective_mcp_profile`。

use crate::handlers::{
    caller_rls_principal, lo_error_to_response, parse_if_match_for_domain,
    reject_ablate_on_mutation, require_exempt_for_canonical, with_etag,
};
use crate::runtime::DatasetLoRuntime;
use rena_lo_engine::RowSecurityEngine;
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::{
    lo_bad_req, LoError, LoResult, ReconcileLedgerRequestDto, RecordReceiptRequestDto,
};
use rena_plugin_spi::{McpProfile, PluginError, PluginRequest, PluginResponse, PluginResult};
use rena_storage::Dataset;
use serde_json::Value;
use std::sync::atomic::AtomicBool;

pub(crate) fn extract_cas_gen(req: &PluginRequest) -> LoResult<Option<u64>> {
    if let Some(g) = req
        .body
        .get("cas_ledger_generation")
        .and_then(Value::as_u64)
    {
        return Ok(Some(g));
    }
    if let Some(raw) = req.query_params.get("cas_ledger_generation") {
        let g = raw.trim().parse::<u64>().map_err(|_| {
            lo_bad_req(
                "/query/cas_ledger_generation",
                "invalid_cas_ledger_generation",
                format!("invalid cas_ledger_generation query value '{raw}'"),
                "non-negative integer",
            )
        })?;
        return Ok(Some(g));
    }
    if let Some(g) = parse_if_match_for_domain(&req.headers, "ledger:").map_err(|e| {
        lo_bad_req(
            "/headers/if-match",
            "invalid_if_match",
            e.to_string(),
            "\"ledger:<u64>\"",
        )
    })? {
        return Ok(Some(g));
    }
    Ok(None)
}

pub(crate) fn require_mcp_profile(req: &PluginRequest, min: McpProfile) -> LoResult<()> {
    if req.caller.authenticated && req.caller.effective_mcp_profile < min {
        return Err(LoError::Forbidden(format!(
            "MCP action requires profile '{}' (caller effective profile '{}')",
            min.as_str(),
            req.caller.effective_mcp_profile.as_str()
        )));
    }
    Ok(())
}

pub(crate) fn json_ok(
    val: impl serde::Serialize,
    status: u16,
    etag: Option<String>,
) -> PluginResult<PluginResponse> {
    let body = serde_json::to_value(val)
        .map_err(|e| PluginError::Internal(format!("serialize ledger/proposal response: {e}")))?;
    let resp = PluginResponse {
        status,
        body,
        headers: Default::default(),
    };
    Ok(with_etag(resp, etag.as_deref()))
}

pub(crate) fn ledger_etag(gen: u64) -> String {
    format!("\"ledger:{gen}\"")
}

pub fn handle_ledger_get<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    rls_engine: &RowSecurityEngine,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let ref_slug = req
        .query_params
        .get("ref")
        .map(String::as_str)
        .or_else(|| req.body.get("ref").and_then(Value::as_str))
        .unwrap_or("canonical");
    let include_receipts = req
        .query_params
        .get("include_receipts")
        .map(|s| s != "false")
        .or_else(|| req.body.get("include_receipts").and_then(Value::as_bool))
        .unwrap_or(true);
    let include_residuals = req
        .query_params
        .get("include_residuals")
        .map(|s| s != "false")
        .or_else(|| req.body.get("include_residuals").and_then(Value::as_bool))
        .unwrap_or(true);
    let caller = caller_rls_principal(&req.caller);
    match evolve_svc.ledger_store.query_ledger(
        ds,
        inc,
        dn,
        rls_engine,
        &caller,
        ref_slug,
        include_receipts,
        include_residuals,
    ) {
        Ok(dto) => {
            let tag = ledger_etag(dto.ledger_generation);
            json_ok(dto, 200, Some(tag))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_ledger_receipt_post<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    rls_engine: &RowSecurityEngine,
    rt: &DatasetLoRuntime,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    if let Err(err) = reject_ablate_on_mutation(req) {
        return Ok(lo_error_to_response(err));
    }
    let mut dto: RecordReceiptRequestDto = serde_json::from_value(req.body.clone())
        .map_err(|e| PluginError::BadRequest(format!("invalid /lo/ledger/receipts JSON: {e}")))?;
    let is_canonical = dto.target_ref.as_deref().unwrap_or("canonical") == "canonical";
    if let Err(err) = require_exempt_for_canonical(&req.caller, is_canonical) {
        return Ok(lo_error_to_response(err));
    }
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    match evolve_svc.ledger_store.record_receipt(
        ds,
        &rt.write_gate,
        inc,
        dn,
        rls_engine,
        &caller,
        &dto,
        cancel,
    ) {
        Ok(resp) => {
            let tag = ledger_etag(resp.ledger_generation);
            json_ok(resp, 201, Some(tag))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_ledger_reconcile<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    rls_engine: &RowSecurityEngine,
    rt: &DatasetLoRuntime,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    if let Err(err) = reject_ablate_on_mutation(req) {
        return Ok(lo_error_to_response(err));
    }
    let mut body = req.body.clone();
    if let Some(path_id) = req.path_params.get("id") {
        if let Some(body_id) = body.get("receipt_id").and_then(Value::as_str) {
            if body_id != path_id {
                return Ok(lo_error_to_response(lo_bad_req(
                    "/receipt_id",
                    "receipt_id_mismatch",
                    format!("path id '{path_id}' does not match body receipt_id '{body_id}'"),
                    path_id,
                )));
            }
        } else if let Some(obj) = body.as_object_mut() {
            obj.insert("receipt_id".into(), Value::String(path_id.clone()));
        }
    }
    let mut dto: ReconcileLedgerRequestDto = serde_json::from_value(body)
        .map_err(|e| PluginError::BadRequest(format!("invalid /lo/ledger:reconcile JSON: {e}")))?;
    let ref_slug = req
        .query_params
        .get("ref")
        .map(String::as_str)
        .or_else(|| req.body.get("ref").and_then(Value::as_str))
        .unwrap_or("canonical");
    if let Err(err) = require_exempt_for_canonical(&req.caller, ref_slug == "canonical") {
        return Ok(lo_error_to_response(err));
    }
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    match evolve_svc.ledger_store.reconcile_observation(
        ds,
        &rt.write_gate,
        inc,
        dn,
        rls_engine,
        &caller,
        ref_slug,
        &dto,
        cancel,
    ) {
        Ok(resp) => {
            let tag = ledger_etag(resp.ledger_generation);
            json_ok(resp, 200, Some(tag))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_mcp_ledger<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    rls_engine: &RowSecurityEngine,
    rt: &DatasetLoRuntime,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    match req
        .body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("query")
    {
        "query" => handle_ledger_get(evolve_svc, rls_engine, ds, inc, dn, req),
        "record_receipt" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Author) {
                return Ok(lo_error_to_response(err));
            }
            handle_ledger_receipt_post(evolve_svc, rls_engine, rt, ds, inc, dn, req, cancel)
        }
        "reconcile" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Author) {
                return Ok(lo_error_to_response(err));
            }
            handle_ledger_reconcile(evolve_svc, rls_engine, rt, ds, inc, dn, req, cancel)
        }
        other => Err(PluginError::BadRequest(format!(
            "unsupported lo_ledger action '{other}'"
        ))),
    }
}
