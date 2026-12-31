//! Wave 2 `OP6` 风洞推演（`/ripple`）、变更流（`/feed`）、配额/GC（`/admin/*`）与解耦 MCP 分派处理器。

use crate::branch_store::list_branch_metas;
use crate::handlers::{
    caller_rls_principal, extract_cas_target, lo_error_to_response, parse_if_match_for_domain,
    parse_ref_value, reject_ablate_on_mutation, require_actor_scope_or_exempt, with_etag,
};
use crate::handlers_evolve::dispatch_mcp_evolve;
use crate::handlers_explorer::{dispatch_mcp_bottleneck, dispatch_mcp_explorer_simulate};
use crate::handlers_refs::{
    handle_commit_post, handle_refs_delete, handle_refs_fork, handle_refs_get, handle_refs_list,
    handle_refs_merge_or_promote, handle_refs_reconcile, handle_refs_revert, handle_refs_sparql,
    handle_refs_sparql_get,
};
use crate::handlers_schema::{handle_awaken_post, handle_schema_get, handle_schema_publish};
use crate::refs_ops::sweep_expired_for_dataset;
use crate::runtime::{DatasetLoRuntime, DatasetRefResolver, RlsDatasetRefResolver};
use crate::spec::{
    OP_MCP_ADMIN_MARKINGS, OP_MCP_AWAKEN, OP_MCP_BOTTLENECK, OP_MCP_COMMIT, OP_MCP_EVOLVE,
    OP_MCP_EXPLORER_SIMULATE, OP_MCP_FEED, OP_MCP_RECONCILE, OP_MCP_REFS, OP_MCP_RIPPLE,
    OP_MCP_SCHEMA, OP_MCP_VERIFY,
};
use rena_lo_engine::{
    execute_lo_verify_for_dataset, execute_ripple, parse_markings_patch_value,
    parse_markings_put_value, query_feed_snapshot, LoAwakenService, OnlineVerifyRequest,
    RippleRequest, RowSecurityEngine,
};
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::{now_epoch_ms, LoError, LoQuotaPolicy};
use rena_plugin_spi::{
    CallerPrincipalKind, PluginError, PluginRequest, PluginResponse, PluginResult,
};
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
pub fn handle_ripple_post<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let mut normalized_body = req.body.clone();
    if let Some(ref_val) = req.body.get("ref") {
        if ref_val.is_string() {
            let parsed_ref = match parse_ref_value(ref_val, runtime, dataset) {
                Ok(r) => r,
                Err(err) => return Ok(lo_error_to_response(err)),
            };
            if let Some(obj) = normalized_body.as_object_mut() {
                obj.insert(
                    "ref".into(),
                    serde_json::to_value(parsed_ref)
                        .map_err(|e| PluginError::Internal(format!("serialize ref: {e}")))?,
                );
            }
        }
    }

    let ripple_req: RippleRequest = if normalized_body.is_null() {
        RippleRequest::default()
    } else {
        serde_json::from_value(normalized_body).map_err(|e| {
            PluginError::BadRequest(format!("invalid /lo/ripple JSON request body: {e}"))
        })?
    };

    if let Err(err) =
        require_actor_scope_or_exempt(&req.caller, ripple_req.caller_scope_actor.as_deref())
    {
        return Ok(lo_error_to_response(err));
    }

    let caller_is_exempt = req.caller.is_human_exempt()
        || (!req.caller.authenticated && ripple_req.caller_scope_actor.is_none());

    let quota = match runtime.quota_snapshot() {
        Ok(q) => q,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let epoch_entry = match service
        .epoch_service()
        .active_epoch(dataset, incarnation, dataset_name)
    {
        Ok(ep) => ep,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let pm = caller_rls_principal(&req.caller);
    let filter = match rls.build_filter_for_dataset(dataset, incarnation, dataset_name, &pm) {
        Ok(f) => f,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let resolver = RlsDatasetRefResolver {
        inner: DatasetRefResolver {
            dataset,
            runtime,
            dataset_incarnation: incarnation,
            default_cursor: ripple_req.cursor,
        },
        filter,
    };

    match execute_ripple(
        &resolver,
        service,
        epoch_entry.as_deref(),
        dataset_name,
        &ripple_req,
        &quota,
        caller_is_exempt,
        cancel,
    ) {
        Ok(resp) => {
            let val = serde_json::to_value(resp)
                .map_err(|e| PluginError::Internal(format!("serialize ripple response: {e}")))?;
            Ok(PluginResponse::ok(val))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_feed_get<D: Dataset>(
    service: &LoAwakenService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let since = match req.query_params.get("since") {
        Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| {
            PluginError::BadRequest(format!("invalid 'since' query parameter '{raw}'"))
        })?),
        None => None,
    };
    let limit = match req.query_params.get("limit") {
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| PluginError::BadRequest(format!("invalid 'limit' query '{raw}'")))?
            .clamp(1, 512),
        None => 128,
    };
    let cursor = req.query_params.get("cursor").map(String::as_str);

    let (_, canonical_graphs, _) = match service.epoch_service().control_metadata(dataset) {
        Ok(meta) => meta,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let epoch_entry = match service
        .epoch_service()
        .active_epoch(dataset, incarnation, dataset_name)
    {
        Ok(ep) => ep,
        Err(err) => return Ok(lo_error_to_response(err)),
    };

    match query_feed_snapshot(
        dataset,
        incarnation,
        since,
        limit,
        cursor,
        &canonical_graphs,
        epoch_entry.as_deref(),
        &runtime.feed_memo,
        now_epoch_ms(),
    ) {
        Ok(page) => {
            let etag = format!("\"feed:{}\"", page.latest_generation);
            Ok(with_etag(
                PluginResponse::ok(json!({
                    "dataset": dataset_name,
                    "since": page.effective_since,
                    "latest_generation": page.latest_generation,
                    "page_last_generation": page.page_last_generation,
                    "next_since": page.next_since,
                    "has_more": page.has_more,
                    "truncated_by_bytes": page.truncated_by_bytes,
                    "gap_compacted": page.gap_compacted,
                    "resync_required": page.resync_required,
                    "resync_reason": page.resync_reason,
                    "next_cursor": page.next_cursor,
                    "events": page.events,
                })),
                Some(&etag),
            ))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_quota_get(
    runtime: &DatasetLoRuntime,
    dataset_name: &str,
) -> PluginResult<PluginResponse> {
    match runtime.quota_snapshot() {
        Ok(quota) => Ok(PluginResponse::ok(json!({
            "dataset": dataset_name,
            "quota": quota,
        }))),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_quota_put(
    runtime: &DatasetLoRuntime,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let candidate = req.body.get("quota").unwrap_or(&req.body).clone();
    let policy: LoQuotaPolicy = serde_json::from_value(candidate)
        .map_err(|e| PluginError::BadRequest(format!("invalid LoQuotaPolicy JSON: {e}")))?;
    match runtime.set_quota(policy.clone()) {
        Ok(()) => Ok(PluginResponse::ok(json!({
            "dataset": dataset_name,
            "quota": policy,
        }))),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_gc_post<D: Dataset>(
    runtime: &DatasetLoRuntime,
    dataset: &D,
    dataset_name: &str,
) -> PluginResult<PluginResponse> {
    let swept = match sweep_expired_for_dataset(dataset, runtime, now_epoch_ms()) {
        Ok(n) => n,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let remaining_overlays = runtime.overlays.read().map(|g| g.len()).unwrap_or(0);
    let remaining_branches = dataset
        .default_graph()
        .ok()
        .and_then(|s| list_branch_metas(&s).ok())
        .map_or(0, |v| v.len());
    Ok(PluginResponse::ok(json!({
        "dataset": dataset_name,
        "swept": swept,
        "remaining_overlays": remaining_overlays,
        "remaining_branches": remaining_branches,
    })))
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_mcp_op<D: Dataset + Send + Sync + 'static>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &Arc<D>,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let (svc, rt, ds, inc, dn) = (
        service,
        runtime,
        dataset.as_ref(),
        incarnation,
        dataset_name,
    );
    match req.operation_id.as_str() {
        OP_MCP_SCHEMA => {
            let action = req
                .body
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("get");
            match action {
                "get" => {
                    let mut mapped = req.clone();
                    if let Some(fmt) = req.body.get("format").and_then(Value::as_str) {
                        mapped.query_params.insert("format".into(), fmt.to_string());
                    }
                    if let Some(ep) = req.body.get("epoch").and_then(Value::as_u64) {
                        mapped.query_params.insert("epoch".into(), ep.to_string());
                    }
                    handle_schema_get(svc, ds, inc, dn, &mapped)
                }
                "put" | "patch" => {
                    if let Err(err) = reject_ablate_on_mutation(req) {
                        return Ok(lo_error_to_response(err));
                    }
                    handle_schema_publish(svc, rt, ds, inc, dn, req, action == "patch", cancel)
                }
                other => Err(PluginError::BadRequest(format!(
                    "unsupported lo_schema action '{other}'"
                ))),
            }
        }
        OP_MCP_AWAKEN => handle_awaken_post(svc, rls, rt, ds, inc, dn, req, cancel),
        OP_MCP_RIPPLE => handle_ripple_post(svc, rls, rt, ds, inc, dn, req, cancel),
        OP_MCP_EVOLVE => dispatch_mcp_evolve(evolve_svc, rt, ds, inc, dn, req, cancel),
        OP_MCP_VERIFY => handle_verify_post(svc, ds, inc, dn, req),
        OP_MCP_ADMIN_MARKINGS => {
            let act = req
                .body
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("get");
            handle_admin_markings(rls, rt, ds, inc, dn, req, act, cancel)
        }
        OP_MCP_REFS => {
            let action = req
                .body
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("list");
            let mut mapped = req.clone();
            if let Some(r) = req
                .body
                .get("ref")
                .or_else(|| req.body.get("id"))
                .and_then(Value::as_str)
            {
                mapped.path_params.insert("ref".into(), r.to_string());
            } else if matches!(action, "fork") {
                mapped.path_params.insert("ref".into(), "canonical".into());
            }
            match action {
                "list" => handle_refs_list(svc, rls, rt, ds, inc, dn, req),
                "get" => handle_refs_get(svc, rls, rt, ds, inc, dn, &mapped),
                "query" => handle_refs_sparql_get(svc, rls, rt, ds, inc, dn, &mapped),
                _ => {
                    if let Err(err) = reject_ablate_on_mutation(req) {
                        return Ok(lo_error_to_response(err));
                    }
                    match action {
                        "fork" => handle_refs_fork(svc, rls, rt, dataset, inc, dn, &mapped, cancel),
                        "delete" => handle_refs_delete(rls, rt, ds, inc, dn, &mapped),
                        "merge" | "promote" => handle_refs_merge_or_promote(
                            svc,
                            rls,
                            rt,
                            ds,
                            inc,
                            dn,
                            &mapped,
                            action == "promote",
                            cancel,
                        ),
                        "revert" => handle_refs_revert(rls, rt, ds, inc, dn, &mapped, cancel),
                        "sparql" => handle_refs_sparql(svc, rls, rt, ds, inc, dn, &mapped, cancel),
                        other => Err(PluginError::BadRequest(format!(
                            "unsupported lo_refs action '{other}'"
                        ))),
                    }
                }
            }
        }
        OP_MCP_COMMIT | OP_MCP_RECONCILE => {
            if let Err(err) = reject_ablate_on_mutation(req) {
                return Ok(lo_error_to_response(err));
            }
            match req.operation_id.as_str() {
                OP_MCP_COMMIT => handle_commit_post(svc, rt, ds, inc, dn, req, cancel),
                _ => handle_refs_reconcile(svc, rt, ds, inc, dn, req, cancel),
            }
        }
        OP_MCP_FEED => {
            let mut mapped = req.clone();
            if let Some(since) = req.body.get("since").and_then(Value::as_u64) {
                mapped
                    .query_params
                    .insert("since".into(), since.to_string());
            }
            if let Some(limit) = req.body.get("limit").and_then(Value::as_u64) {
                mapped
                    .query_params
                    .insert("limit".into(), limit.to_string());
            }
            if let Some(cv) = req.body.get("cursor").filter(|v| !v.is_null()) {
                let s = cv.as_str().ok_or_else(|| {
                    PluginError::BadRequest("invalid 'cursor' parameter: expected string".into())
                })?;
                mapped.query_params.insert("cursor".into(), s.to_string());
            }
            handle_feed_get(svc, rt, ds, inc, dn, &mapped)
        }
        OP_MCP_BOTTLENECK => dispatch_mcp_bottleneck(evolve_svc, rt, ds, inc, dn, req),
        OP_MCP_EXPLORER_SIMULATE => {
            dispatch_mcp_explorer_simulate(evolve_svc, rt, ds, inc, dn, req)
        }
        crate::spec::OP_MCP_LEDGER => crate::handlers_ledger::dispatch_mcp_ledger(
            evolve_svc, rls, rt, ds, inc, dn, req, cancel,
        ),
        crate::spec::OP_MCP_EPOCH_PROPOSAL => {
            crate::handlers_proposals::dispatch_mcp_epoch_proposal(
                evolve_svc, rt, ds, inc, dn, req, cancel,
            )
        }
        other => Err(PluginError::NotFound(format!(
            "unknown lo/v1 MCP operation '{other}'"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_admin_markings<D: Dataset>(
    rls: &RowSecurityEngine,
    rt: &DatasetLoRuntime,
    ds: &D,
    inc: usize,
    dn: &str,
    req: &PluginRequest,
    act: &str,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    if req.caller.authenticated && req.caller.principal_kind != CallerPrincipalKind::SystemAdmin {
        return Ok(lo_error_to_response(LoError::Forbidden(
            "admin markings requires SystemAdmin".into(),
        )));
    }
    let mut cas = extract_cas_target(req)?;
    if matches!(act, "put" | "patch") && req.headers.contains_key("if-match") {
        let parsed = parse_if_match_for_domain(&req.headers, "markings:")?;
        if cas.generation.is_none() {
            cas.generation = parsed;
        }
    }
    let _gate = if matches!(act, "put" | "patch") {
        match rt.write_gate.acquire_wait(Duration::from_secs(5), cancel) {
            Ok(g) => Some(g),
            Err(err) => return Ok(lo_error_to_response(err)),
        }
    } else {
        None
    };
    let res = match act {
        "get" => rls.get_markings_policy(ds, inc, dn),
        "put" => parse_markings_put_value(&req.body)
            .and_then(|d| rls.put_markings_policy(ds, inc, dn, &d, &cas, cancel)),
        "patch" => parse_markings_patch_value(&req.body)
            .and_then(|d| rls.patch_markings_policy(ds, inc, dn, &d, &cas, cancel)),
        other => {
            return Err(PluginError::BadRequest(format!(
                "unsupported markings action '{other}'"
            )))
        }
    };
    match res {
        Ok(dto) => Ok(with_etag(
            PluginResponse::ok(
                serde_json::to_value(&dto).map_err(|e| PluginError::Internal(e.to_string()))?,
            ),
            Some(&dto.etag),
        )),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_verify_post<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    if let Err(err) = reject_ablate_on_mutation(req) {
        return Ok(lo_error_to_response(err));
    }
    let verify_req: OnlineVerifyRequest =
        serde_json::from_value(req.body.clone()).map_err(|e| {
            PluginError::BadRequest(format!("invalid /lo/verify JSON request body: {e}"))
        })?;
    match execute_lo_verify_for_dataset(service, dataset, incarnation, dataset_name, &verify_req) {
        Ok(resp) => serde_json::to_value(resp)
            .map(PluginResponse::ok)
            .map_err(|e| PluginError::Internal(format!("serialize verify response: {e}"))),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}
