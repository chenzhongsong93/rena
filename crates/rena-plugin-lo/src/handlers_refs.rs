//! Wave 2 `Ref`、提交（`/commit`）、SPARQL Update（`/refs/{ref}/sparql`）与回滚对账（`:reconcile`）HTTP 处理器。

use crate::handlers::{
    caller_rls_principal, extract_cas_target, lo_error_to_response, parse_ref_value,
    require_exempt_for_canonical, with_etag,
};
use crate::refs_commit::{
    commit_ref, delete_ref, get_ref, list_refs, merge_or_promote_ref, revert_ref,
    sparql_update_on_ref,
};
use crate::refs_ops::{fork_ref, parse_ref_spec};
use crate::runtime::{DatasetLoRuntime, DatasetRefResolver};
use rena_lo_engine::{
    execute_reconcile_with_floor, is_branch_err_404, EpochOpenLifecycleReconciler, LoAwakenService,
    RowSecurityEngine,
};
use rena_lo_ops::{parse_delta_from_body, parse_fork_body_params};
use rena_lo_spi::{lo_bad_req, BeliefReclassifySpec, ForkRequest, LoRef, ReconcileRequestDto};
use rena_plugin_spi::{PluginError, PluginRequest, PluginResponse, PluginResult};
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub fn handle_refs_list<D: Dataset>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let pm = caller_rls_principal(&req.caller);
    match list_refs(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
    ) {
        Ok(mut refs) => {
            refs.retain(|r| match &r.reference {
                LoRef::Branch { name, .. } => rls
                    .is_branch_visible(dataset, incarnation, dataset_name, name, &pm)
                    .unwrap_or(false),
                _ => true,
            });
            Ok(PluginResponse::ok(
                json!({ "dataset": dataset_name, "refs": refs }),
            ))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

fn parse_path_ref<D: Dataset>(
    req: &PluginRequest,
    runtime: &DatasetLoRuntime,
    dataset: &D,
) -> PluginResult<Result<LoRef, PluginResponse>> {
    let raw = req
        .path_params
        .get("ref")
        .map(String::as_str)
        .ok_or_else(|| PluginError::BadRequest("missing path param 'ref'".into()))?;
    Ok(parse_ref_spec(raw, runtime, dataset).map_err(lo_error_to_response))
}

pub fn handle_refs_get<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let target = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let pm = caller_rls_principal(&req.caller);
    if let Err(err) = is_branch_err_404(rls, dataset, incarnation, dataset_name, &target, &pm) {
        return Ok(lo_error_to_response(err));
    }
    match get_ref(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
        &target,
    ) {
        Ok(summary) => {
            let etag = summary.etag.clone();
            let val = serde_json::to_value(summary)
                .map_err(|e| PluginError::Internal(format!("serialize ref summary: {e}")))?;
            Ok(with_etag(PluginResponse::ok(val), etag.as_deref()))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_refs_delete<D: Dataset>(
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    inc: usize,
    ds_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let target = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    if let Err(e) = is_branch_err_404(
        rls,
        dataset,
        inc,
        ds_name,
        &target,
        &caller_rls_principal(&req.caller),
    ) {
        return Ok(lo_error_to_response(e));
    }
    match delete_ref(dataset, runtime, &target) {
        Ok(val) => Ok(PluginResponse::ok(val)),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_refs_fork<D: Dataset + Send + Sync + 'static>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &Arc<D>,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let raw_base = req
        .path_params
        .get("ref")
        .map(String::as_str)
        .unwrap_or("canonical");
    let base_ref = match parse_ref_spec(raw_base, runtime, dataset.as_ref()) {
        Ok(r) => r,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    if let Err(e) = is_branch_err_404(
        rls,
        dataset.as_ref(),
        incarnation,
        dataset_name,
        &base_ref,
        &caller_rls_principal(&req.caller),
    ) {
        return Ok(lo_error_to_response(e));
    }

    let parsed = match parse_fork_body_params(&req.body) {
        Ok(p) => p,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    let fork_req = ForkRequest {
        kind: parsed.kind,
        name: parsed.name,
        base_ref,
        ttl_ms: parsed.ttl_ms,
        persistent: parsed.persistent,
        initial_adds: parsed.adds,
        initial_deletes: parsed.deletes,
    };

    match fork_ref(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
        fork_req,
        cancel,
    ) {
        Ok(summary) => {
            let etag = summary.etag.clone();
            let val = serde_json::to_value(summary)
                .map_err(|e| PluginError::Internal(format!("serialize fork summary: {e}")))?;
            Ok(with_etag(PluginResponse::ok(val), etag.as_deref()))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_refs_merge_or_promote<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    is_promote: bool,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let source = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let target = if is_promote {
        LoRef::Canonical { generations: None }
    } else if let Some(val) = req
        .body
        .get("target_ref")
        .or_else(|| req.body.get("target"))
    {
        match parse_ref_value(val, runtime, dataset) {
            Ok(r) => r,
            Err(err) => return Ok(lo_error_to_response(err)),
        }
    } else {
        LoRef::Canonical { generations: None }
    };
    let pm = caller_rls_principal(&req.caller);
    if let Err(e) = is_branch_err_404(rls, dataset, incarnation, dataset_name, &source, &pm)
        .and_then(|()| is_branch_err_404(rls, dataset, incarnation, dataset_name, &target, &pm))
    {
        return Ok(lo_error_to_response(e));
    }
    if let Err(err) =
        require_exempt_for_canonical(&req.caller, matches!(target, LoRef::Canonical { .. }))
    {
        return Ok(lo_error_to_response(err));
    }
    let cas = extract_cas_target(req)?;
    let delete_source = req
        .body
        .get("delete_source")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    ok_with_body_etag(merge_or_promote_ref(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
        &source,
        &target,
        &cas,
        delete_source,
        cancel,
    ))
}

pub fn handle_refs_revert<D: Dataset>(
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    inc: usize,
    ds_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let target = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    if let Err(e) = is_branch_err_404(
        rls,
        dataset,
        inc,
        ds_name,
        &target,
        &caller_rls_principal(&req.caller),
    ) {
        return Ok(lo_error_to_response(e));
    }
    match revert_ref(dataset, runtime, &target, cancel) {
        Ok(val) => Ok(PluginResponse::ok(val)),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_refs_reconcile<D: Dataset>(
    service: &LoAwakenService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    if let Err(err) = require_exempt_for_canonical(&req.caller, true) {
        return Ok(lo_error_to_response(err));
    }
    let dto: ReconcileRequestDto = serde_json::from_value(req.body.clone()).map_err(|e| {
        PluginError::BadRequest(format!("invalid canonical:reconcile JSON body: {e}"))
    })?;
    match execute_reconcile_with_floor(
        dataset,
        &runtime.write_gate,
        service.epoch_service().as_ref(),
        &EpochOpenLifecycleReconciler {
            epoch_service: Arc::clone(service.epoch_service()),
        },
        incarnation,
        dataset_name,
        &dto,
        cancel,
        runtime.feed_high_water(),
    ) {
        Ok(resp) => {
            runtime.advance_feed_high_water(resp.reconciled_generation);
            let etag = format!("\"canonical:{}\"", resp.state_generation);
            let val = serde_json::to_value(resp)
                .map_err(|e| PluginError::Internal(format!("serialize reconcile response: {e}")))?;
            Ok(with_etag(PluginResponse::ok(val), Some(&etag)))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_refs_sparql_get<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let q = req
        .query_params
        .get("query")
        .map(String::as_str)
        .or_else(|| req.body.get("query").and_then(Value::as_str))
        .or_else(|| req.body.get("sparql_query").and_then(Value::as_str));
    let Some(sparql) = q else {
        return Ok(lo_error_to_response(lo_bad_req(
            "/query",
            "missing_sparql_query",
            "missing 'query' parameter",
            "SPARQL query",
        )));
    };
    let target = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let pm = caller_rls_principal(&req.caller);
    if let Err(err) = is_branch_err_404(rls, dataset, incarnation, dataset_name, &target, &pm) {
        return Ok(lo_error_to_response(err));
    }
    let _ = service;
    let merged = if matches!(target, LoRef::Canonical { .. }) {
        None
    } else {
        let flt = match rls.build_filter_for_dataset(dataset, incarnation, dataset_name, &pm) {
            Ok(f) => f,
            Err(e) => return Ok(lo_error_to_response(e)),
        };
        let resolver = DatasetRefResolver {
            dataset,
            runtime,
            dataset_incarnation: incarnation,
            default_cursor: 0,
        };
        match resolver.resolve_read_with_filter(
            dataset_name,
            &target,
            None,
            None,
            None,
            flt.as_deref(),
        ) {
            Ok(v) => Some(v),
            Err(e) => return Ok(lo_error_to_response(e)),
        }
    };
    match rls.execute_ref_sparql_query(
        dataset,
        incarnation,
        dataset_name,
        &target,
        merged.as_deref(),
        sparql,
        &pm,
    ) {
        Ok(val) => Ok(PluginResponse::ok(val)),
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_refs_sparql<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    if req.body.get("query").and_then(Value::as_str).is_some()
        || req
            .body
            .get("sparql_query")
            .and_then(Value::as_str)
            .is_some()
    {
        return handle_refs_sparql_get(
            service,
            rls,
            runtime,
            dataset,
            incarnation,
            dataset_name,
            req,
        );
    }
    let target = match parse_path_ref(req, runtime, dataset)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    if let Err(e) = is_branch_err_404(
        rls,
        dataset,
        incarnation,
        dataset_name,
        &target,
        &caller_rls_principal(&req.caller),
    ) {
        return Ok(lo_error_to_response(e));
    }
    if let Err(err) =
        require_exempt_for_canonical(&req.caller, matches!(target, LoRef::Canonical { .. }))
    {
        return Ok(lo_error_to_response(err));
    }
    let Some(sparql) = req
        .body
        .get("update")
        .or_else(|| req.body.get("sparql"))
        .or_else(|| req.body.get("raw"))
        .and_then(Value::as_str)
    else {
        return Ok(lo_error_to_response(lo_bad_req(
            "/update",
            "missing_sparql_update",
            "body must contain 'update', 'sparql', or raw SPARQL Update text",
            "non-empty SPARQL Update string",
        )));
    };
    let cas = extract_cas_target(req)?;
    ok_with_body_etag(sparql_update_on_ref(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
        &target,
        sparql,
        &cas,
        cancel,
    ))
}

pub fn handle_commit_post<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let target = match req.body.get("ref") {
        Some(v) => match parse_ref_value(v, runtime, dataset) {
            Ok(r) => r,
            Err(err) => return Ok(lo_error_to_response(err)),
        },
        None => LoRef::Canonical { generations: None },
    };
    if let Err(err) =
        require_exempt_for_canonical(&req.caller, matches!(target, LoRef::Canonical { .. }))
    {
        return Ok(lo_error_to_response(err));
    }
    let cas = extract_cas_target(req)?;
    let reclassify_specs: Vec<BeliefReclassifySpec> =
        match req.body.get("reclassify_assertions_to_belief") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
                PluginError::BadRequest(format!("invalid reclassify_assertions_to_belief: {e}"))
            })?,
            None => Vec::new(),
        };
    if let Some(sparql) = req
        .body
        .get("sparql_update")
        .or_else(|| req.body.get("update"))
        .and_then(Value::as_str)
    {
        if !reclassify_specs.is_empty() {
            return Ok(lo_error_to_response(lo_bad_req(
                "/reclassify_assertions_to_belief",
                "conflicting_commit_payload",
                "cannot combine sparql_update with reclassify_assertions_to_belief",
                "either sparql_update or reclassify_assertions_to_belief",
            )));
        }
        return ok_with_body_etag(sparql_update_on_ref(
            dataset,
            incarnation,
            dataset_name,
            runtime,
            service.epoch_service(),
            &target,
            sparql,
            &cas,
            cancel,
        ));
    }
    let (adds, deletes) = match parse_delta_from_body(&req.body) {
        Ok(d) => d,
        Err(err) => return Ok(lo_error_to_response(err)),
    };
    if !reclassify_specs.is_empty() {
        return ok_with_body_etag(rena_lo_evolve::refs_reclassify::commit_reclassify_ref(
            dataset,
            incarnation,
            dataset_name,
            runtime,
            service.epoch_service(),
            &target,
            &adds,
            &deletes,
            &reclassify_specs,
            &cas,
            cancel,
        ));
    }
    ok_with_body_etag(commit_ref(
        dataset,
        incarnation,
        dataset_name,
        runtime,
        service.epoch_service(),
        &target,
        &adds,
        &deletes,
        &cas,
        cancel,
    ))
}

fn ok_with_body_etag(res: rena_lo_spi::LoResult<Value>) -> PluginResult<PluginResponse> {
    match res {
        Ok(val) => {
            let etag = val
                .get("etag")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            Ok(with_etag(PluginResponse::ok(val), etag.as_deref()))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}
