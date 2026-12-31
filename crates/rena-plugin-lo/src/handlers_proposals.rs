//! `urn:rena:lo:proposals` HTTP / MCP 薄适配器（WP-4 `#219`）。
//!
//! 严格红线：`ablate` 拒单、正典写 `H-5`、`approve`/`reject` 严锁 `SystemAdmin`、MCP 档案二次校验。

use crate::handlers::{
    caller_rls_principal, lo_error_to_response, reject_ablate_on_mutation,
    require_exempt_for_canonical,
};
use crate::handlers_ledger::{extract_cas_gen, json_ok, ledger_etag, require_mcp_profile};
use crate::runtime::DatasetLoRuntime;
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::{
    lo_bad_req, ApproveEpochProposalRequestDto, EpochProposalStatus, LoError, LoResult,
    RejectEpochProposalRequestDto, SubmitEpochProposalRequestDto, ValidateHoldoutRequestDto,
};
use rena_plugin_spi::{
    CallerPrincipalKind, McpProfile, PluginError, PluginRequest, PluginResponse, PluginResult,
};
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;

fn require_admin_for_proposal_decision(req: &PluginRequest) -> LoResult<()> {
    if req.caller.authenticated && req.caller.principal_kind != CallerPrincipalKind::SystemAdmin {
        return Err(LoError::Structured {
            status: 403,
            code: "insufficient_auth_lattice".into(),
            message: "epoch proposal approve/reject requires SystemAdmin".into(),
            details: json!({ "pointer": "/approver" }),
        });
    }
    Ok(())
}

pub fn handle_proposals_list<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let raw_status = req
        .query_params
        .get("status")
        .map(String::as_str)
        .or_else(|| req.body.get("status").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let status_filter = match raw_status {
        None => None,
        Some(raw) => match EpochProposalStatus::parse_str(raw) {
            Some(s) => Some(s),
            None => {
                return Ok(lo_error_to_response(lo_bad_req(
                    "/status",
                    "invalid_proposal_status",
                    format!("unknown epoch proposal status filter '{raw}'"),
                    "proposed | holdout_verified | approved_and_activated | rejected | superseded",
                )));
            }
        },
    };
    let caller = caller_rls_principal(&req.caller);
    match evolve_svc
        .proposal_service
        .list_proposals(ds, inc, dn, &caller, status_filter)
    {
        Ok(resp) => {
            let tag = ledger_etag(resp.ledger_generation);
            json_ok(resp, 200, Some(tag))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_proposals_get<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let id = req
        .path_params
        .get("id")
        .map(String::as_str)
        .or_else(|| req.body.get("proposal_id").and_then(Value::as_str))
        .unwrap_or("");
    let caller = caller_rls_principal(&req.caller);
    match evolve_svc
        .proposal_service
        .get_proposal(ds, inc, dn, &caller, id)
    {
        Ok(resp) => json_ok(resp, 200, None),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_proposals_submit<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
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
    if let Err(err) = require_exempt_for_canonical(&req.caller, true) {
        return Ok(lo_error_to_response(err));
    }
    let mut dto: SubmitEpochProposalRequestDto = serde_json::from_value(req.body.clone())
        .map_err(|e| PluginError::BadRequest(format!("invalid /lo/proposals/epoch JSON: {e}")))?;
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    let exempt = !req.caller.authenticated || req.caller.is_human_exempt();
    match evolve_svc.proposal_service.submit_proposal(
        ds,
        &rt.write_gate,
        inc,
        dn,
        &caller,
        exempt,
        &dto,
        cancel,
    ) {
        Ok((prop, next_gen)) => json_ok(
            json!({
                "proposal_id": prop.proposal_id,
                "status": prop.status,
                "patch_sha256": prop.patch_sha256,
                "ledger_generation": next_gen,
                "proposal": prop,
            }),
            201,
            Some(ledger_etag(next_gen)),
        ),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_proposals_validate_holdout<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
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
    if let Err(err) = require_exempt_for_canonical(&req.caller, true) {
        return Ok(lo_error_to_response(err));
    }
    let id = req
        .path_params
        .get("id")
        .map(String::as_str)
        .or_else(|| req.body.get("proposal_id").and_then(Value::as_str))
        .unwrap_or("");
    let mut dto: ValidateHoldoutRequestDto = if req.body.is_null() {
        ValidateHoldoutRequestDto::default()
    } else {
        serde_json::from_value(req.body.clone())
            .map_err(|e| PluginError::BadRequest(format!("invalid :validate-holdout JSON: {e}")))?
    };
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    let exempt = !req.caller.authenticated || req.caller.is_human_exempt();
    match evolve_svc.proposal_service.validate_holdout(
        ds,
        &rt.write_gate,
        inc,
        dn,
        &caller,
        exempt,
        id,
        &dto,
        cancel,
    ) {
        Ok((prop, next_gen)) => json_ok(
            json!({
                "proposal_id": prop.proposal_id,
                "status": prop.status,
                "holdout_report": prop.holdout_report,
                "holdout_evidence_digest": prop.holdout_evidence_digest,
                "ledger_generation": next_gen,
            }),
            200,
            Some(ledger_etag(next_gen)),
        ),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_proposals_approve<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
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
    if let Err(err) = require_admin_for_proposal_decision(req) {
        return Ok(lo_error_to_response(err));
    }
    let id = req
        .path_params
        .get("id")
        .map(String::as_str)
        .or_else(|| req.body.get("proposal_id").and_then(Value::as_str))
        .unwrap_or("");
    let mut dto: ApproveEpochProposalRequestDto = serde_json::from_value(req.body.clone())
        .map_err(|e| PluginError::BadRequest(format!("invalid :approve JSON: {e}")))?;
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    let exempt = !req.caller.authenticated || req.caller.is_human_exempt();
    match evolve_svc.proposal_service.approve_proposal(
        ds,
        &rt.write_gate,
        rt.feed_high_water(),
        inc,
        dn,
        &caller,
        exempt,
        id,
        &dto,
        cancel,
    ) {
        Ok((resp, last_fg)) => {
            if let Some(fg) = last_fg {
                rt.advance_feed_high_water(fg);
            }
            let tag = format!("\"epoch:{}\"", resp.new_epoch);
            json_ok(resp, 200, Some(tag))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_proposals_reject<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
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
    if let Err(err) = require_admin_for_proposal_decision(req) {
        return Ok(lo_error_to_response(err));
    }
    let id = req
        .path_params
        .get("id")
        .map(String::as_str)
        .or_else(|| req.body.get("proposal_id").and_then(Value::as_str))
        .unwrap_or("");
    let mut dto: RejectEpochProposalRequestDto = if req.body.is_null() {
        RejectEpochProposalRequestDto::default()
    } else {
        serde_json::from_value(req.body.clone())
            .map_err(|e| PluginError::BadRequest(format!("invalid :reject JSON: {e}")))?
    };
    if dto.cas_ledger_generation.is_none() {
        dto.cas_ledger_generation = match extract_cas_gen(req) {
            Ok(v) => v,
            Err(err) => return Ok(lo_error_to_response(err)),
        };
    }
    let caller = caller_rls_principal(&req.caller);
    let exempt = !req.caller.authenticated || req.caller.is_human_exempt();
    match evolve_svc.proposal_service.reject_proposal(
        ds,
        &rt.write_gate,
        inc,
        dn,
        &caller,
        exempt,
        id,
        &dto,
        cancel,
    ) {
        Ok((prop, next_gen)) => json_ok(
            json!({
                "proposal_id": prop.proposal_id,
                "status": prop.status,
                "rejection_reason": prop.rejection_reason,
                "ledger_generation": next_gen,
            }),
            200,
            Some(ledger_etag(next_gen)),
        ),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_mcp_epoch_proposal<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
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
        .unwrap_or("list")
    {
        "list" => handle_proposals_list(evolve_svc, ds, inc, dn, req),
        "get" => handle_proposals_get(evolve_svc, ds, inc, dn, req),
        "submit" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Author) {
                return Ok(lo_error_to_response(err));
            }
            handle_proposals_submit(evolve_svc, rt, ds, inc, dn, req, cancel)
        }
        "validate_holdout" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Author) {
                return Ok(lo_error_to_response(err));
            }
            handle_proposals_validate_holdout(evolve_svc, rt, ds, inc, dn, req, cancel)
        }
        "approve" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Admin) {
                return Ok(lo_error_to_response(err));
            }
            handle_proposals_approve(evolve_svc, rt, ds, inc, dn, req, cancel)
        }
        "reject" => {
            if let Err(err) = require_mcp_profile(req, McpProfile::Admin) {
                return Ok(lo_error_to_response(err));
            }
            handle_proposals_reject(evolve_svc, rt, ds, inc, dn, req, cancel)
        }
        other => Err(PluginError::BadRequest(format!(
            "unsupported lo_epoch_proposal action '{other}'"
        ))),
    }
}
