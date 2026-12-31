//! `POST /lo/bottleneck`、`POST /lo/explorer:simulate` 与 MCP `lo_bottleneck` / `lo_explorer_simulate` 薄适配器。

use crate::handlers::{
    caller_rls_principal, lo_error_to_response, parse_ref_value, reject_ablate_on_mutation,
};
use crate::runtime::DatasetLoRuntime;
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::explorer::{BottleneckRequestDto, ExplorerInboundProposal};
use rena_lo_spi::LoError;
use rena_plugin_spi::{PluginError, PluginRequest, PluginResponse, PluginResult};
use rena_storage::Dataset;
use serde_json::json;

/// 探索器端点专用错误映射（小写错误码 + RFC 6901 `details.pointer` + 同构 `404` 隐藏分支脱敏）。
fn explorer_error_to_response(err: LoError, ref_pointer: &str) -> PluginResponse {
    match err {
        LoError::EpochConflict { expected, actual } => PluginResponse::error(
            409,
            "epoch_conflict",
            format!("expected schema epoch {expected}, actual {actual}"),
            Some(json!({
                "pointer": "/base_epoch",
                "expected": expected,
                "actual": actual,
            })),
        ),
        LoError::SchemaShaclViolation {
            message,
            violations,
        } => PluginResponse::error(
            422,
            "schema_shacl_violation",
            message,
            Some(json!({
                "pointer": "/candidate_schema_patch_trig",
                "violations": violations,
            })),
        ),
        LoError::NotFound(_) => PluginResponse::error(
            404,
            "not_found",
            "ref not found",
            Some(json!({ "pointer": ref_pointer })),
        ),
        other => lo_error_to_response(other),
    }
}

pub fn handle_bottleneck_post<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    if let Err(err) = reject_ablate_on_mutation(req) {
        return Ok(explorer_error_to_response(err, "/ref"));
    }
    let mut normalized = req.body.clone();
    if let Some(ref_val) = req.body.get("ref") {
        if ref_val.is_string() {
            let parsed_ref = match parse_ref_value(ref_val, runtime, dataset) {
                Ok(r) => r,
                Err(err) => return Ok(explorer_error_to_response(err, "/ref")),
            };
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert(
                    "ref".into(),
                    serde_json::to_value(parsed_ref)
                        .map_err(|e| PluginError::Internal(format!("serialize ref: {e}")))?,
                );
            }
        }
    }
    let dto: BottleneckRequestDto = serde_json::from_value(normalized).map_err(|e| {
        PluginError::BadRequest(format!("invalid /lo/bottleneck JSON request body: {e}"))
    })?;
    let pm = caller_rls_principal(&req.caller);
    match evolve_svc.extract_bottleneck_packet(dataset, incarnation, dataset_name, &pm, &dto) {
        Ok(packet) => serde_json::to_value(packet)
            .map(PluginResponse::ok)
            .map_err(|e| PluginError::Internal(format!("serialize bottleneck packet: {e}"))),
        Err(err) => Ok(explorer_error_to_response(err, "/ref")),
    }
}

pub fn handle_explorer_simulate<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    if let Err(err) = reject_ablate_on_mutation(req) {
        return Ok(explorer_error_to_response(err, "/target_ref"));
    }
    let mut normalized = req.body.clone();
    if let Some(obj) = normalized.as_object_mut() {
        if !obj.contains_key("target_ref") {
            if let Some(v) = obj.get("ref").cloned() {
                obj.insert("target_ref".into(), v);
            }
        }
        obj.remove("ref");
    }
    if let Some(ref_val) = normalized.get("target_ref").cloned() {
        if ref_val.is_string() {
            let parsed_ref = match parse_ref_value(&ref_val, runtime, dataset) {
                Ok(r) => r,
                Err(err) => {
                    let fixed = match err {
                        LoError::BadRequest {
                            code,
                            message,
                            expected,
                            ..
                        } => LoError::BadRequest {
                            pointer: "/target_ref".into(),
                            code,
                            message,
                            expected,
                        },
                        other => other,
                    };
                    return Ok(explorer_error_to_response(fixed, "/target_ref"));
                }
            };
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert(
                    "target_ref".into(),
                    serde_json::to_value(parsed_ref)
                        .map_err(|e| PluginError::Internal(format!("serialize ref: {e}")))?,
                );
            }
        }
    }
    let dto: ExplorerInboundProposal<rena_lo_evolve::OnlineRippleVerificationSpec> =
        serde_json::from_value(normalized).map_err(|e| {
            PluginError::BadRequest(format!(
                "invalid /lo/explorer:simulate JSON request body: {e}"
            ))
        })?;
    let pm = caller_rls_principal(&req.caller);
    match evolve_svc.simulate_explorer_proposal(dataset, incarnation, dataset_name, &pm, &dto) {
        Ok(receipt) => serde_json::to_value(receipt)
            .map(PluginResponse::ok)
            .map_err(|e| PluginError::Internal(format!("serialize explorer receipt: {e}"))),
        Err(err) => Ok(explorer_error_to_response(err, "/target_ref")),
    }
}

pub fn dispatch_mcp_bottleneck<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let mut mapped = req.clone();
    if let Some(obj) = mapped.body.as_object_mut() {
        obj.remove("action");
    }
    handle_bottleneck_post(
        evolve_svc,
        runtime,
        dataset,
        incarnation,
        dataset_name,
        &mapped,
    )
}

pub fn dispatch_mcp_explorer_simulate<D: Dataset + Send + Sync>(
    evolve_svc: &LoEvolveService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let mut mapped = req.clone();
    if let Some(obj) = mapped.body.as_object_mut() {
        obj.remove("action");
    }
    handle_explorer_simulate(
        evolve_svc,
        runtime,
        dataset,
        incarnation,
        dataset_name,
        &mapped,
    )
}
