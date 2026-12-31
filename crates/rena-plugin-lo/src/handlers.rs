//! `lo/v1` 请求分派、`LoError` HTTP 状态码映射与请求头/CAS 提取。

use crate::handlers_evolve::{handle_evolve_post, handle_solvers_list};
use crate::handlers_explorer::{handle_bottleneck_post, handle_explorer_simulate};
use crate::handlers_ledger::{
    handle_ledger_get, handle_ledger_receipt_post, handle_ledger_reconcile,
};
use crate::handlers_proposals::{
    handle_proposals_approve, handle_proposals_get, handle_proposals_list, handle_proposals_reject,
    handle_proposals_submit, handle_proposals_validate_holdout,
};
use crate::handlers_refs::{
    handle_commit_post, handle_refs_delete, handle_refs_fork, handle_refs_get, handle_refs_list,
    handle_refs_merge_or_promote, handle_refs_reconcile, handle_refs_revert, handle_refs_sparql,
    handle_refs_sparql_get,
};
use crate::handlers_schema::{handle_awaken_post, handle_schema_get, handle_schema_publish};
use crate::handlers_windtunnel::{
    dispatch_mcp_op, handle_admin_markings, handle_feed_get, handle_gc_post, handle_quota_get,
    handle_quota_put, handle_ripple_post, handle_verify_post,
};
use crate::refs_ops::parse_ref_spec;
use crate::runtime::{DatasetLoRuntime, LoRuntimeManager};
use crate::spec::{
    OP_ADMIN_GC_POST, OP_ADMIN_MARKINGS_GET, OP_ADMIN_MARKINGS_PATCH, OP_ADMIN_MARKINGS_PUT,
    OP_ADMIN_QUOTA_GET, OP_ADMIN_QUOTA_PUT, OP_AWAKEN_POST, OP_BOTTLENECK_POST, OP_COMMIT_POST,
    OP_EVOLVE_POST, OP_EXPLORER_SIMULATE, OP_FEED_GET, OP_LEDGER_GET, OP_LEDGER_RECEIPTS_POST,
    OP_LEDGER_RECEIPT_RECONCILE, OP_LEDGER_RECONCILE, OP_PROPOSALS_EPOCH_APPROVE,
    OP_PROPOSALS_EPOCH_GET, OP_PROPOSALS_EPOCH_HOLDOUT, OP_PROPOSALS_EPOCH_LIST,
    OP_PROPOSALS_EPOCH_POST, OP_PROPOSALS_EPOCH_REJECT, OP_REFS_DELETE, OP_REFS_FORK, OP_REFS_GET,
    OP_REFS_LIST, OP_REFS_MERGE, OP_REFS_PROMOTE, OP_REFS_RECONCILE, OP_REFS_REVERT,
    OP_REFS_SPARQL, OP_REFS_SPARQL_GET, OP_RIPPLE_POST, OP_SCHEMA_GET, OP_SCHEMA_PATCH,
    OP_SCHEMA_PUT, OP_SOLVERS_LIST, OP_VERIFY_POST,
};
use rena_lo_engine::{LoAwakenService, RowSecurityEngine};
use rena_lo_evolve::LoEvolveService;
use rena_lo_spi::{lo_bad_req, CasTarget, LoError, LoRef, LoResult};
use rena_plugin_spi::{
    CallerPrincipalKind, PluginCaller, PluginError, PluginRequest, PluginResponse, PluginResult,
};
use rena_storage::rls::{PrincipalMarkings, RlsPrincipalTier};
use rena_storage::{is_valid_dataset_name, Dataset, DatasetRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub fn with_etag(mut resp: PluginResponse, etag: Option<&str>) -> PluginResponse {
    if let Some(tag) = etag {
        resp.headers.insert("etag".into(), tag.to_string());
    }
    resp
}

pub fn parse_ref_value<D: Dataset>(
    val: &Value,
    runtime: &DatasetLoRuntime,
    dataset: &D,
) -> LoResult<LoRef> {
    if let Some(s) = val.as_str() {
        return parse_ref_spec(s, runtime, dataset);
    }
    serde_json::from_value(val.clone()).map_err(|e| {
        lo_bad_req(
            "/ref",
            "invalid_ref",
            format!("invalid ref JSON: {e}"),
            "ref string or LoRef object",
        )
    })
}

pub fn parse_if_match_for_domain(
    headers: &BTreeMap<String, String>,
    expected_prefix: &str,
) -> PluginResult<Option<u64>> {
    let Some(raw) = headers.get("if-match") else {
        return Ok(None);
    };
    let mut s = raw.trim();
    if s == "*" {
        return Err(PluginError::BadRequest(
            "wildcard If-Match '*' is not allowed for CAS operations".into(),
        ));
    }
    if let Some(rest) = s.strip_prefix("W/").or_else(|| s.strip_prefix("w/")) {
        s = rest.trim();
    }
    s = s.trim_matches('"').trim();
    if let Some((pfx, rest)) = s.split_once(':') {
        let with_colon = format!("{pfx}:");
        if with_colon != expected_prefix {
            return Err(PluginError::BadRequest(format!(
                "invalid If-Match domain prefix '{with_colon}' (expected '{expected_prefix}')"
            )));
        }
        s = rest.trim();
    }
    let val = s
        .parse::<u64>()
        .map_err(|_| PluginError::BadRequest(format!("invalid If-Match header value '{raw}'")))?;
    Ok(Some(val))
}

pub fn parse_if_match_generation(headers: &BTreeMap<String, String>) -> PluginResult<Option<u64>> {
    let Some(raw) = headers.get("if-match") else {
        return Ok(None);
    };
    let mut s = raw.trim();
    if s == "*" {
        return Err(PluginError::BadRequest(
            "wildcard If-Match '*' is not allowed for CAS operations".into(),
        ));
    }
    if let Some(rest) = s.strip_prefix("W/").or_else(|| s.strip_prefix("w/")) {
        s = rest.trim();
    }
    s = s.trim_matches('"').trim();
    for prefix in ["epoch:", "canonical:", "state:", "markings:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    let val = s
        .parse::<u64>()
        .map_err(|_| PluginError::BadRequest(format!("invalid If-Match header value '{raw}'")))?;
    Ok(Some(val))
}

pub fn extract_cas_target(req: &PluginRequest) -> PluginResult<CasTarget> {
    let mut cas = if let Some(val) = req.body.get("cas") {
        serde_json::from_value::<CasTarget>(val.clone())
            .map_err(|e| PluginError::BadRequest(format!("invalid cas object: {e}")))?
    } else {
        CasTarget::default()
    };
    if cas.generation.is_none() {
        cas.generation = req
            .body
            .get("expected_generation")
            .and_then(Value::as_u64)
            .or_else(|| {
                req.query_params
                    .get("expected_generation")
                    .and_then(|s| s.trim().parse::<u64>().ok())
            });
    }
    if cas.generation.is_none() {
        cas.generation = parse_if_match_generation(&req.headers)?;
    }
    if cas.head_digest.is_none() {
        cas.head_digest = req
            .body
            .get("expected_head")
            .and_then(Value::as_str)
            .map(ToString::to_string);
    }
    if cas.schema_epoch.is_none() {
        cas.schema_epoch = req.body.get("expected_epoch").and_then(Value::as_u64);
    }
    Ok(cas)
}

/// 按 `operation_id` 分派 `lo/v1` HTTP 与解耦 `/mcp` 请求
pub fn caller_rls_principal(caller: &PluginCaller) -> PrincipalMarkings {
    let tier = if !caller.authenticated {
        RlsPrincipalTier::SystemAdmin
    } else {
        match caller.principal_kind {
            CallerPrincipalKind::AutonomousAgent => RlsPrincipalTier::RestrictedCaller,
            CallerPrincipalKind::HumanAuthor => RlsPrincipalTier::HumanAuthor,
            CallerPrincipalKind::TrustedPlatformProxy => RlsPrincipalTier::TrustedPlatformProxy,
            CallerPrincipalKind::SystemAdmin => RlsPrincipalTier::SystemAdmin,
        }
    };
    PrincipalMarkings {
        tenant: caller.tenant.clone().unwrap_or_else(|| "default".into()),
        principal_id: caller.user.clone().unwrap_or_default(),
        tier,
        allow_markings: caller.allow_markings.clone(),
        deny_markings: caller.deny_markings.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_lo_request<D: Dataset + Send + Sync + 'static>(
    registry: &Arc<DatasetRegistry<D>>,
    awaken_service: &Arc<LoAwakenService>,
    rls_engine: &Arc<RowSecurityEngine>,
    evolve_service: &Arc<LoEvolveService>,
    runtime_manager: &Arc<LoRuntimeManager>,
    req: PluginRequest,
    cancel: Option<&AtomicBool>,
) -> PluginResult<PluginResponse>
where
    D::G: Send + Sync,
{
    let dataset_name = req
        .dataset
        .as_deref()
        .unwrap_or_else(|| registry.default_dataset())
        .to_string();
    if !is_valid_dataset_name(&dataset_name) {
        return Err(PluginError::BadRequest(format!(
            "invalid dataset identifier '{dataset_name}'"
        )));
    }
    let dataset = registry.get(&dataset_name).ok_or_else(|| {
        PluginError::NotFound(format!("dataset '{dataset_name}' is not registered"))
    })?;
    let incarnation = Arc::as_ptr(&dataset) as usize;
    let runtime = match runtime_manager.resolve(&dataset_name, incarnation) {
        Ok(rt) => rt,
        Err(err) => return Ok(lo_error_to_response(err)),
    };

    if req.operation_id.starts_with("lo.v1.mcp.") {
        return dispatch_mcp_op(
            awaken_service,
            rls_engine,
            evolve_service,
            &runtime,
            &dataset,
            incarnation,
            &dataset_name,
            &req,
            cancel,
        );
    }

    if matches!(
        req.operation_id.as_str(),
        OP_SCHEMA_PUT
            | OP_SCHEMA_PATCH
            | OP_COMMIT_POST
            | OP_REFS_FORK
            | OP_REFS_DELETE
            | OP_REFS_MERGE
            | OP_REFS_PROMOTE
            | OP_REFS_REVERT
            | OP_REFS_RECONCILE
            | OP_REFS_SPARQL
            | OP_ADMIN_QUOTA_PUT
            | OP_ADMIN_GC_POST
    ) {
        if let Err(err) = reject_ablate_on_mutation(&req) {
            return Ok(lo_error_to_response(err));
        }
    }

    let (svc, rt, ds, inc, dn) = (
        awaken_service,
        &runtime,
        dataset.as_ref(),
        incarnation,
        dataset_name.as_str(),
    );
    match req.operation_id.as_str() {
        OP_SCHEMA_PUT => handle_schema_publish(svc, rt, ds, inc, dn, &req, false, cancel),
        OP_SCHEMA_PATCH => handle_schema_publish(svc, rt, ds, inc, dn, &req, true, cancel),
        OP_SCHEMA_GET => handle_schema_get(svc, ds, inc, dn, &req),
        OP_AWAKEN_POST => handle_awaken_post(svc, rls_engine, rt, ds, inc, dn, &req, cancel),
        OP_RIPPLE_POST => handle_ripple_post(svc, rls_engine, rt, ds, inc, dn, &req, cancel),
        OP_SOLVERS_LIST => handle_solvers_list(evolve_service, dn),
        OP_EVOLVE_POST => handle_evolve_post(evolve_service, rt, ds, inc, dn, &req, cancel),
        OP_BOTTLENECK_POST => handle_bottleneck_post(evolve_service, rt, ds, inc, dn, &req),
        OP_EXPLORER_SIMULATE => handle_explorer_simulate(evolve_service, rt, ds, inc, dn, &req),
        OP_LEDGER_GET => handle_ledger_get(evolve_service, rls_engine, ds, inc, dn, &req),
        OP_LEDGER_RECEIPTS_POST => {
            handle_ledger_receipt_post(evolve_service, rls_engine, rt, ds, inc, dn, &req, cancel)
        }
        OP_LEDGER_RECONCILE | OP_LEDGER_RECEIPT_RECONCILE => {
            handle_ledger_reconcile(evolve_service, rls_engine, rt, ds, inc, dn, &req, cancel)
        }
        OP_PROPOSALS_EPOCH_LIST => handle_proposals_list(evolve_service, ds, inc, dn, &req),
        OP_PROPOSALS_EPOCH_GET => handle_proposals_get(evolve_service, ds, inc, dn, &req),
        OP_PROPOSALS_EPOCH_POST => {
            handle_proposals_submit(evolve_service, rt, ds, inc, dn, &req, cancel)
        }
        OP_PROPOSALS_EPOCH_HOLDOUT => {
            handle_proposals_validate_holdout(evolve_service, rt, ds, inc, dn, &req, cancel)
        }
        OP_PROPOSALS_EPOCH_APPROVE => {
            handle_proposals_approve(evolve_service, rt, ds, inc, dn, &req, cancel)
        }
        OP_PROPOSALS_EPOCH_REJECT => {
            handle_proposals_reject(evolve_service, rt, ds, inc, dn, &req, cancel)
        }
        OP_VERIFY_POST => handle_verify_post(svc, ds, inc, dn, &req),
        OP_FEED_GET => handle_feed_get(svc, rt, ds, inc, dn, &req),
        OP_REFS_LIST => handle_refs_list(svc, rls_engine, rt, ds, inc, dn, &req),
        OP_REFS_GET => handle_refs_get(svc, rls_engine, rt, ds, inc, dn, &req),
        OP_REFS_DELETE => handle_refs_delete(rls_engine, rt, ds, inc, dn, &req),
        OP_REFS_FORK => handle_refs_fork(svc, rls_engine, rt, &dataset, inc, dn, &req, cancel),
        OP_REFS_MERGE => {
            handle_refs_merge_or_promote(svc, rls_engine, rt, ds, inc, dn, &req, false, cancel)
        }
        OP_REFS_PROMOTE => {
            handle_refs_merge_or_promote(svc, rls_engine, rt, ds, inc, dn, &req, true, cancel)
        }
        OP_REFS_REVERT => handle_refs_revert(rls_engine, rt, ds, inc, dn, &req, cancel),
        OP_REFS_RECONCILE => handle_refs_reconcile(svc, rt, ds, inc, dn, &req, cancel),
        OP_REFS_SPARQL => handle_refs_sparql(svc, rls_engine, rt, ds, inc, dn, &req, cancel),
        OP_REFS_SPARQL_GET => handle_refs_sparql_get(svc, rls_engine, rt, ds, inc, dn, &req),
        OP_COMMIT_POST => handle_commit_post(svc, rt, ds, inc, dn, &req, cancel),
        OP_ADMIN_QUOTA_GET => handle_quota_get(rt, dn),
        OP_ADMIN_QUOTA_PUT => handle_quota_put(rt, dn, &req),
        OP_ADMIN_GC_POST => handle_gc_post(rt, ds, dn),
        OP_ADMIN_MARKINGS_GET => {
            handle_admin_markings(rls_engine, rt, ds, inc, dn, &req, "get", cancel)
        }
        OP_ADMIN_MARKINGS_PUT => {
            handle_admin_markings(rls_engine, rt, ds, inc, dn, &req, "put", cancel)
        }
        OP_ADMIN_MARKINGS_PATCH => {
            handle_admin_markings(rls_engine, rt, ds, inc, dn, &req, "patch", cancel)
        }
        other => Err(PluginError::NotFound(format!(
            "unknown lo/v1 operation '{other}'"
        ))),
    }
}

/// 将 `LoError` 精确映射为稳定 HTTP 状态码与错误码
pub fn lo_error_to_response(err: LoError) -> PluginResponse {
    match err {
        LoError::BootSelfCheckFailed(msg) => {
            PluginResponse::error(500, "BOOT_SELF_CHECK_FAILED", msg, None)
        }
        LoError::RmetaVocabReadOnly(msg) => {
            PluginResponse::error(403, "RMETA_VOCAB_READONLY", msg, None)
        }
        LoError::SchemaParse(msg) => PluginResponse::error(400, "SCHEMA_PARSE_ERROR", msg, None),
        LoError::SchemaShaclViolation {
            message,
            violations,
        } => PluginResponse::error(
            422,
            "SCHEMA_SHACL_VIOLATION",
            message,
            Some(json!({ "violations": violations })),
        ),
        LoError::SrlRulesetError(msg) => {
            PluginResponse::error(422, "SRL_UNSTRATIFIABLE_OR_SYNTAX_ERROR", msg, None)
        }
        LoError::EpochConflict { expected, actual } => PluginResponse::error(
            409,
            "EPOCH_CONFLICT",
            format!("expected schema epoch {expected}, actual {actual}"),
            Some(json!({ "expected": expected, "actual": actual })),
        ),
        LoError::WriteConflict(msg) => PluginResponse::error(409, "WRITE_CONFLICT", msg, None),
        LoError::AuthorityConflict(msg) => {
            PluginResponse::error(409, "AUTHORITY_CONFLICT", msg, None)
        }
        LoError::PreconditionRequired(msg) => {
            PluginResponse::error(428, "PRECONDITION_REQUIRED", msg, None)
        }
        LoError::NotAcceptable(msg) => PluginResponse::error(406, "NOT_ACCEPTABLE", msg, None),
        LoError::BadRequest {
            pointer,
            code,
            message,
            expected,
        } => PluginResponse::error(
            400,
            code.clone(),
            message,
            Some(
                json!({ "pointer": pointer, "json_pointer": pointer, "error_code": code, "expected": expected }),
            ),
        ),
        LoError::PayloadTooLarge(msg) => PluginResponse::error(413, "PAYLOAD_TOO_LARGE", msg, None),
        LoError::Structured {
            status,
            code,
            message,
            details,
        } => PluginResponse::error(status, code, message, Some(details)),
        LoError::Forbidden(msg) => PluginResponse::error(403, "FORBIDDEN", msg, None),
        LoError::NotFound(msg) => PluginResponse::error(404, "NOT_FOUND", msg, None),
        LoError::QuotaExceeded(msg) => PluginResponse::error(429, "QUOTA_EXCEEDED", msg, None),
        LoError::Cancelled => {
            PluginResponse::error(499, "REQUEST_CANCELLED", "operation cancelled", None)
        }
        LoError::Storage(msg) => PluginResponse::error(500, "STORAGE_ERROR", msg, None),
        LoError::Internal(msg) => PluginResponse::error(500, "INTERNAL_ERROR", msg, None),
    }
}

/// 严格拒绝所有写类端点/工具携带 `ablate` 消融参数（HTTP 400 `ABLATE_FORBIDDEN_ON_MUTATION`）
pub fn reject_ablate_on_mutation(req: &PluginRequest) -> LoResult<()> {
    if req.body.get("ablate").is_some() || req.query_params.contains_key("ablate") {
        return Err(lo_bad_req(
            "/ablate",
            "ABLATE_FORBIDDEN_ON_MUTATION",
            "ablate parameter is strictly forbidden on mutation endpoints",
            "omit ablate parameter",
        ));
    }
    Ok(())
}

/// `H-5`：已鉴权非豁免主体调用 `/lo/awaken` 或 `/lo/ripple` 必须显式绑定 `caller_scope_actor`
pub fn require_actor_scope_or_exempt(caller: &PluginCaller, actor: Option<&str>) -> LoResult<()> {
    if caller.authenticated
        && !caller.is_human_exempt()
        && actor.map(str::trim).is_none_or(str::is_empty)
    {
        return Err(LoError::Forbidden(
            "authenticated non-exempt caller must specify caller_scope_actor (H-5)".into(),
        ));
    }
    Ok(())
}

/// `H-5`：已鉴权非豁免主体禁止直接修改 Canonical 正典图
pub fn require_exempt_for_canonical(caller: &PluginCaller, is_canonical: bool) -> LoResult<()> {
    if is_canonical && caller.authenticated && !caller.is_human_exempt() {
        return Err(LoError::Forbidden(
            "canonical mutation requires exempt human/author/admin principal (H-5)".into(),
        ));
    }
    Ok(())
}
