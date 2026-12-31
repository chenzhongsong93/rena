//! `/lo/schema` 与 `/lo/awaken` HTTP 处理器及 RDF 1.2 内容协商辅助。

use crate::handlers::{
    caller_rls_principal, lo_error_to_response, parse_if_match_for_domain, parse_ref_value,
    require_actor_scope_or_exempt, with_etag,
};
use crate::refs_ops::parse_ref_spec;
use crate::runtime::{DatasetLoRuntime, DatasetRefResolver, RlsDatasetRefResolver};
use rena_lo_engine::{AwakenRequest, LoAwakenService, RowSecurityEngine, SchemaLoadOptions};
use rena_lo_ops::{
    extract_authority_mode_from, extract_canonical_graphs_from, extract_schema_payload_from,
    format_canonical_name, parse_accept_format_raw, parse_format_token_raw,
};
use rena_lo_spi::{AblateParam, AuthorityMode, RefResolverReadPort};
use rena_plugin_spi::{PluginError, PluginRequest, PluginResponse, PluginResult};
use rena_rdf::parser::RdfFormat;
use rena_storage::Dataset;
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
pub fn handle_schema_publish<D: Dataset>(
    service: &LoAwakenService,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    is_patch: bool,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let (payload_bytes, format, body_expected_epoch) = extract_schema_payload(req)?;
    let expected_epoch = match req.query_params.get("expected_epoch") {
        Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| {
            PluginError::BadRequest(format!("invalid expected_epoch query value '{raw}'"))
        })?),
        None => match body_expected_epoch {
            Some(ep) => Some(ep),
            None => parse_if_match_for_domain(&req.headers, "epoch:")?,
        },
    };
    let opts = SchemaLoadOptions {
        authority_mode: extract_authority_mode(req)?,
        canonical_graphs: extract_canonical_graphs(req)?,
        require_precondition: is_patch,
    };

    let _gate = match runtime
        .write_gate
        .acquire_wait(Duration::from_secs(5), cancel)
    {
        Ok(g) => g,
        Err(err) => return Ok(lo_error_to_response(err)),
    };

    match service.epoch_service().publish_epoch_with_floor(
        dataset,
        incarnation,
        dataset_name,
        &payload_bytes,
        format,
        is_patch,
        expected_epoch,
        &opts,
        runtime.feed_high_water(),
    ) {
        Ok(entry) => {
            runtime.sync_feed_high_water(dataset);
            let (mode, graphs, _) = service
                .epoch_service()
                .control_metadata(dataset)
                .map_err(|e| PluginError::Internal(e.to_string()))?;
            let etag = format!("\"epoch:{}\"", entry.snapshot.epoch);
            Ok(with_etag(
                PluginResponse::ok(json!({
                    "dataset": dataset_name,
                    "epoch": entry.snapshot.epoch,
                    "activated_at_state_gen": entry.snapshot.activated_at_state_gen,
                    "schema_digest": entry.snapshot.schema_digest,
                    "rule_count": entry.rule_iris.len(),
                    "warnings": entry.snapshot.warnings,
                    "authority_mode": mode,
                    "canonical_graphs": graphs,
                })),
                Some(&etag),
            ))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

pub fn handle_schema_get<D: Dataset>(
    service: &LoAwakenService,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
) -> PluginResult<PluginResponse> {
    let format = if let Some(raw) = req.query_params.get("format") {
        match parse_format_token(raw) {
            Ok(f) => f,
            Err(resp) => return Ok(resp),
        }
    } else if let Some(accept) = req.headers.get("accept") {
        match parse_accept_format(accept) {
            Ok(Some(f)) => f,
            Ok(None) => RdfFormat::TriG,
            Err(resp) => return Ok(resp),
        }
    } else {
        RdfFormat::TriG
    };

    let requested_epoch =
        match req.query_params.get("epoch") {
            Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| {
                PluginError::BadRequest(format!("invalid epoch query value '{raw}'"))
            })?),
            None => None,
        };

    let active_opt = match service
        .epoch_service()
        .active_epoch(dataset, incarnation, dataset_name)
    {
        Ok(v) => v,
        Err(err) => return Ok(lo_error_to_response(err)),
    };

    let target_epoch = match requested_epoch {
        Some(ep) => ep,
        None => {
            match active_opt.as_ref() {
                Some(entry) => entry.snapshot.epoch,
                None => {
                    return Ok(PluginResponse::error(
                    404,
                    "SCHEMA_NOT_FOUND",
                    format!("dataset '{dataset_name}' has no published Living Ontology schema epoch"),
                    None,
                ));
                }
            }
        }
    };

    match service
        .epoch_service()
        .export_epoch_with_format(dataset, target_epoch, format)
    {
        Ok(content) => {
            let (mode, graphs, _) = service
                .epoch_service()
                .control_metadata(dataset)
                .unwrap_or((AuthorityMode::Upstream, Vec::new(), target_epoch));
            let active_hit = active_opt
                .as_ref()
                .filter(|e| e.snapshot.epoch == target_epoch);
            let etag = format!("\"epoch:{target_epoch}\"");
            Ok(with_etag(
                PluginResponse::ok(json!({
                    "dataset": dataset_name,
                    "epoch": target_epoch,
                    "activated_at_state_gen": active_hit.map(|e| e.snapshot.activated_at_state_gen),
                    "schema_digest": active_hit.map(|e| e.snapshot.schema_digest.clone()),
                    "format": format_canonical_name(format),
                    "content": content,
                    "warnings": active_hit.map(|e| e.snapshot.warnings.clone()).unwrap_or_default(),
                    "authority_mode": mode,
                    "canonical_graphs": graphs,
                })),
                Some(&etag),
            ))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_awaken_post<D: Dataset + Send + Sync>(
    service: &LoAwakenService,
    rls: &RowSecurityEngine,
    runtime: &DatasetLoRuntime,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse> {
    let mut body = req.body.clone();
    if let Some(ref_val) = req.body.get("ref") {
        if ref_val.is_string() {
            let parsed_ref = match parse_ref_value(ref_val, runtime, dataset) {
                Ok(r) => r,
                Err(err) => return Ok(lo_error_to_response(err)),
            };
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "ref".into(),
                    serde_json::to_value(parsed_ref)
                        .map_err(|e| PluginError::Internal(format!("serialize ref: {e}")))?,
                );
            }
        }
    }

    let mut awaken_req: AwakenRequest = if body.is_null() {
        AwakenRequest::default()
    } else {
        serde_json::from_value(body).map_err(|e| {
            PluginError::BadRequest(format!("invalid /lo/awaken JSON request body: {e}"))
        })?
    };

    if awaken_req.ref_target.is_none() {
        if let Some(raw_ref) = req.query_params.get("ref") {
            match parse_ref_spec(raw_ref, runtime, dataset) {
                Ok(r) => awaken_req.ref_target = Some(r),
                Err(err) => return Ok(lo_error_to_response(err)),
            }
        }
    }

    if awaken_req.ablate.is_none() {
        if let Some(raw_ablate) = req.query_params.get("ablate") {
            let norm = raw_ablate.trim().to_ascii_lowercase();
            if matches!(norm.as_str(), "true" | "1") {
                awaken_req.ablate = Some(AblateParam::Bool(true));
            }
        }
    }

    if let Err(err) =
        require_actor_scope_or_exempt(&req.caller, awaken_req.caller_scope_actor.as_deref())
    {
        return Ok(lo_error_to_response(err));
    }

    let caller_is_omniscient_exempt = req.caller.is_human_exempt()
        || (!req.caller.authenticated && awaken_req.caller_scope_actor.is_none());
    let pm = caller_rls_principal(&req.caller);
    let flt = match rls.build_filter_for_dataset(dataset, incarnation, dataset_name, &pm) {
        Ok(f) => f,
        Err(e) => return Ok(lo_error_to_response(e)),
    };
    let rls_fp = flt.as_ref().map(|f| f.rls_fingerprint);
    let result = if let Some(ref ref_target) = awaken_req.ref_target {
        let resolver = RlsDatasetRefResolver {
            inner: DatasetRefResolver {
                dataset,
                runtime,
                dataset_incarnation: incarnation,
                default_cursor: awaken_req.cursor,
            },
            filter: flt,
        };
        match resolver
            .resolve_read(dataset_name, ref_target, None, None, None)
            .and_then(|v| {
                service
                    .epoch_service()
                    .active_epoch(dataset, incarnation, dataset_name)
                    .map(|e| (v, e))
            }) {
            Ok((v, ep)) => service.awaken_snapshot_rls(
                &*v,
                ep.as_deref(),
                &awaken_req,
                caller_is_omniscient_exempt,
                cancel,
                rls_fp,
            ),
            Err(err) => Err(err),
        }
    } else {
        match rls
            .capture_shared_canonical_view(
                dataset,
                incarnation,
                dataset_name,
                awaken_req.cursor,
                Some(&pm),
            )
            .and_then(|v| {
                service
                    .epoch_service()
                    .active_epoch(dataset, incarnation, dataset_name)
                    .map(|e| (v, e))
            }) {
            Ok((v, ep)) => service.awaken_snapshot_rls(
                &*v,
                ep.as_deref(),
                &awaken_req,
                caller_is_omniscient_exempt,
                cancel,
                rls_fp,
            ),
            Err(err) => Err(err),
        }
    };

    match result {
        Ok(resp) => {
            let etag = format!("\"state:{}\"", resp.meta.effective_state_generation);
            let value = serde_json::to_value(resp)
                .map_err(|e| PluginError::Internal(format!("serialize awaken response: {e}")))?;
            Ok(with_etag(PluginResponse::ok(value), Some(&etag)))
        }
        Err(err) => Ok(lo_error_to_response(err)),
    }
}

fn extract_authority_mode(req: &PluginRequest) -> PluginResult<Option<AuthorityMode>> {
    extract_authority_mode_from(
        req.query_params.get("authority_mode").map(String::as_str),
        &req.body,
    )
    .map_err(PluginError::BadRequest)
}

fn extract_canonical_graphs(req: &PluginRequest) -> PluginResult<Option<Vec<String>>> {
    extract_canonical_graphs_from(
        req.query_params.get("canonical_graphs").map(String::as_str),
        &req.body,
    )
    .map_err(PluginError::BadRequest)
}

fn extract_schema_payload(req: &PluginRequest) -> PluginResult<(Vec<u8>, RdfFormat, Option<u64>)> {
    extract_schema_payload_from(
        req.query_params.get("format").map(String::as_str),
        &req.body,
    )
    .map_err(PluginError::BadRequest)
}

fn parse_accept_format(accept: &str) -> Result<Option<RdfFormat>, PluginResponse> {
    parse_accept_format_raw(accept)
        .map_err(|msg| PluginResponse::error(406, "NOT_ACCEPTABLE", msg, None))
}

fn parse_format_token(raw: &str) -> Result<RdfFormat, PluginResponse> {
    parse_format_token_raw(raw)
        .map_err(|msg| PluginResponse::error(406, "NOT_ACCEPTABLE", msg, None))
}
