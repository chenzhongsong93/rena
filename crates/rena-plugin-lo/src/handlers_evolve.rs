//! `GET /lo/solvers`、`POST /lo/evolve` 与解耦 MCP `lo_evolve` 协议处理器（WP-2 `#217`）。

use crate::handlers::{
    caller_rls_principal, extract_cas_target, lo_error_to_response, parse_ref_value,
    reject_ablate_on_mutation, with_etag,
};
use crate::runtime::DatasetLoRuntime;
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::EvolveRequestDto;
use rena_plugin_spi::{PluginError, PluginRequest, PluginResponse, PluginResult};
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;

pub fn handle_solvers_list(
    evolve_svc: &LoEvolveService,
    dataset_name: &str,
) -> PluginResult<PluginResponse> {
    Ok(PluginResponse::ok(json!({
        "dataset": dataset_name,
        "protocol": "rena-api/1",
        "solvers": evolve_svc.solver_registry.list_descriptors(),
    })))
}

pub fn handle_evolve_post<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    execute_evolve_value(
        evolve_svc,
        runtime,
        dataset,
        incarnation,
        dataset_name,
        req,
        req.body.clone(),
        None,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_evolve_value<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    mut normalized_body: Value,
    force_dry_run: Option<bool>,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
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
    let mut dto: EvolveRequestDto = serde_json::from_value(normalized_body).map_err(|e| {
        PluginError::BadRequest(format!("invalid /lo/evolve JSON request body: {e}"))
    })?;
    if let Some(flag) = force_dry_run {
        dto.dry_run = flag;
    }
    if !dto.dry_run {
        if let Err(err) = reject_ablate_on_mutation(req) {
            return Ok(lo_error_to_response(err));
        }
    }
    if dto.cas.is_none() {
        let extracted = extract_cas_target(req)?;
        if extracted.generation.is_some()
            || extracted.head_digest.is_some()
            || extracted.schema_epoch.is_some()
            || !extracted.graph_generations.is_empty()
        {
            dto.cas = Some(extracted);
        }
    }
    let pm = caller_rls_principal(&req.caller);
    let caller_is_human_exempt = req.caller.is_human_exempt() || !req.caller.authenticated;
    match evolve_svc.execute_evolve(
        dataset,
        incarnation,
        dataset_name,
        &pm,
        caller_is_human_exempt,
        &dto,
        cancel,
    ) {
        Ok(resp) => {
            let etag = resp.etag.clone();
            let val = serde_json::to_value(resp)
                .map_err(|e| PluginError::Internal(format!("serialize evolve response: {e}")))?;
            Ok(with_etag(PluginResponse::ok(val), etag.as_deref()))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn dispatch_mcp_evolve<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let action = req
        .body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("dry_run");
    match action {
        "list_solvers" => handle_solvers_list(evolve_svc, dataset_name),
        "dry_run" => execute_evolve_value(
            evolve_svc,
            runtime,
            dataset,
            incarnation,
            dataset_name,
            req,
            req.body.clone(),
            Some(true),
            cancel,
        ),
        "commit" => {
            if let Err(err) = reject_ablate_on_mutation(req) {
                return Ok(lo_error_to_response(err));
            }
            execute_evolve_value(
                evolve_svc,
                runtime,
                dataset,
                incarnation,
                dataset_name,
                req,
                req.body.clone(),
                Some(false),
                cancel,
            )
        }
        other => Err(PluginError::BadRequest(format!(
            "unsupported lo_evolve action '{other}'"
        ))),
    }
}
