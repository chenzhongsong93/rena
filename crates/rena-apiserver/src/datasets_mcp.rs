//! Converged `world_dataset` MCP primitive (`author`/`admin` profile only) wired alongside plugin tools on `/mcp`.

use crate::auth::ApiCallerIdentity;
use crate::http::plugin_error_response;
use crate::state::ApiServerState;
use rena_plugin_spi::{
    ApiOp, BackupDatasetRequest, CreateDatasetRequest, DatasetAdminPort, DatasetGcRequest,
    DatasetQuotaPatch, McpProfile, PluginResponse,
};
use rmcp::model::{ErrorData, Tool};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::sync::Arc;

/// Canonical MCP golden primitive managing platform datasets (`author`/`admin` only).
pub const WORLD_DATASET_TOOL: &str = "world_dataset";

pub(crate) fn is_dataset_tool(name: &str) -> bool {
    name == WORLD_DATASET_TOOL
}

fn world_dataset_tool_def() -> Tool {
    let schema = json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "get", "create", "delete", "compact", "backup", "quota", "gc"]
            },
            "name": { "type": "string" },
            "dataset": { "type": "string" },
            "storage": { "type": "string", "enum": ["rena-mem", "rena-disk"] },
            "unionDefaultGraph": { "type": "boolean" },
            "filename": { "type": "string" },
            "branch": { "type": "string" },
            "anchored_at": { "type": "string" },
            "dry_run": { "type": "boolean" },
            "purge_expired": { "type": "boolean" },
            "purge_rejected": { "type": "boolean" },
            "max_branches_per_dataset": { "type": "integer", "minimum": 1 },
            "max_active_proposals_per_branch": { "type": "integer", "minimum": 1 },
            "max_payload_bytes": { "type": "integer", "minimum": 1 }
        },
        "required": ["action"]
    });
    let map = schema.as_object().cloned().unwrap_or_default();
    Tool::new_with_raw(
        WORLD_DATASET_TOOL.to_string(),
        Some(Cow::Owned(
            "Manage platform datasets (list, get, create, delete, compact, backup, quota, gc) [author/admin only]"
                .to_string(),
        )),
        Arc::new(map),
    )
}

pub(crate) fn dataset_mcp_tools(effective_profile: McpProfile) -> Vec<Tool> {
    if effective_profile >= McpProfile::Author {
        vec![world_dataset_tool_def()]
    } else {
        Vec::new()
    }
}

pub(crate) fn get_dataset_mcp_tool(name: &str, effective_profile: McpProfile) -> Option<Tool> {
    dataset_mcp_tools(effective_profile)
        .into_iter()
        .find(|t| t.name == name)
}

fn check_acl(
    state: &ApiServerState,
    caller: Option<&ApiCallerIdentity>,
    target: &str,
    op: ApiOp,
    discovery_only: bool,
) -> Option<PluginResponse> {
    let acl = state.authorizer()?;
    let allowed = caller.is_some_and(|id| {
        if discovery_only {
            acl.authorize_discovery(&id.tenant, &id.user)
        } else {
            acl.authorize(&id.tenant, &id.user, target, op)
        }
    });
    if allowed {
        None
    } else {
        Some(PluginResponse::error(
            403,
            "FORBIDDEN",
            format!("caller lacks {op:?} permission on dataset '{target}'"),
            None,
        ))
    }
}

fn req_str(args: &Map<String, Value>, key: &str) -> Result<String, ErrorData> {
    match args.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ErrorData::invalid_params(
            format!("missing or invalid string parameter '{key}'"),
            None,
        )),
    }
}

fn req_dataset_target(args: &Map<String, Value>) -> Result<String, ErrorData> {
    match args.get("dataset").or_else(|| args.get("name")) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ErrorData::invalid_params(
            "missing or invalid string parameter 'dataset'",
            None,
        )),
    }
}

pub(crate) async fn call_dataset_mcp_tool(
    state: &ApiServerState,
    tool_name: &str,
    mut args: Map<String, Value>,
    caller: Option<&ApiCallerIdentity>,
    effective_profile: McpProfile,
    admin: Arc<dyn DatasetAdminPort>,
) -> Result<PluginResponse, ErrorData> {
    if tool_name != WORLD_DATASET_TOOL {
        return Err(ErrorData::invalid_params(
            format!("unknown dataset tool '{tool_name}'"),
            None,
        ));
    }
    if effective_profile < McpProfile::Author {
        return Ok(PluginResponse::error(
            403,
            "FORBIDDEN",
            format!(
                "tool '{WORLD_DATASET_TOOL}' requires author or admin MCP profile (effective: '{}')",
                effective_profile.as_str()
            ),
            None,
        ));
    }

    let action = req_str(&args, "action")?;
    match action.as_str() {
        "list" => {
            if let Some(denied) = check_acl(state, caller, "*", ApiOp::Read, true) {
                return Ok(denied);
            }
            let acl = state.authorizer().cloned();
            let caller_c = caller.cloned();
            let res = tokio::task::spawn_blocking(move || admin.list())
                .await
                .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(records) => {
                    let visible: Vec<_> = match (acl, caller_c) {
                        (Some(a), Some(id)) => records
                            .into_iter()
                            .filter(|r| a.authorize(&id.tenant, &id.user, &r.name, ApiOp::Read))
                            .collect(),
                        (Some(_), None) => Vec::new(),
                        (None, _) => records,
                    };
                    PluginResponse::ok(json!({ "datasets": visible }))
                }
                Err(err) => plugin_error_response(&err),
            })
        }
        "create" => {
            if !args.contains_key("name") {
                if let Some(ds_val) = args.get("dataset").cloned() {
                    args.insert("name".into(), ds_val);
                }
            }
            let acl_target = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("*");
            if let Some(denied) = check_acl(state, caller, acl_target, ApiOp::Admin, false) {
                return Ok(denied);
            }
            let req: CreateDatasetRequest =
                serde_json::from_value(Value::Object(args)).map_err(|e| {
                    ErrorData::invalid_params(format!("invalid create params: {e}"), None)
                })?;
            let res = tokio::task::spawn_blocking(move || admin.create(req))
                .await
                .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(rec) => {
                    PluginResponse::created(serde_json::to_value(rec).unwrap_or(Value::Null))
                }
                Err(err) => plugin_error_response(&err),
            })
        }
        "get" => {
            let dataset = req_dataset_target(&args)?;
            if let Some(denied) = check_acl(state, caller, &dataset, ApiOp::Read, false) {
                return Ok(denied);
            }
            let res = tokio::task::spawn_blocking(move || admin.get(&dataset))
                .await
                .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(rec) => PluginResponse::ok(serde_json::to_value(rec).unwrap_or(Value::Null)),
                Err(err) => plugin_error_response(&err),
            })
        }
        "delete" | "compact" | "backup" => {
            let dataset = req_dataset_target(&args)?;
            if let Some(denied) = check_acl(state, caller, &dataset, ApiOp::Admin, false) {
                return Ok(denied);
            }
            let filename = args
                .get("filename")
                .and_then(Value::as_str)
                .map(str::to_string);
            let act = action;
            let res = tokio::task::spawn_blocking(move || match act.as_str() {
                "delete" => admin.delete(&dataset),
                "compact" => admin.compact(&dataset),
                _ => admin.backup(&dataset, BackupDatasetRequest { filename }),
            })
            .await
            .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(receipt) => {
                    PluginResponse::ok(serde_json::to_value(receipt).unwrap_or(Value::Null))
                }
                Err(err) => plugin_error_response(&err),
            })
        }
        "quota" => {
            let dataset = req_dataset_target(&args)?;
            let patch = parse_quota_patch_args(&args)?;
            let op = if patch.is_empty() {
                ApiOp::Read
            } else {
                ApiOp::Write
            };
            if let Some(denied) = check_acl(state, caller, &dataset, op, false) {
                return Ok(denied);
            }
            let res = tokio::task::spawn_blocking(move || {
                if patch.is_empty() {
                    admin.get_quota(&dataset)
                } else {
                    admin.set_quota(&dataset, patch)
                }
            })
            .await
            .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(view) => PluginResponse::ok(serde_json::to_value(view).unwrap_or(Value::Null)),
                Err(err) => plugin_error_response(&err),
            })
        }
        "gc" => {
            let dataset = req_dataset_target(&args)?;
            let gc_req = parse_gc_args(&args)?;
            let op = if gc_req.dry_run {
                ApiOp::Read
            } else {
                ApiOp::Write
            };
            if let Some(denied) = check_acl(state, caller, &dataset, op, false) {
                return Ok(denied);
            }
            let res = tokio::task::spawn_blocking(move || admin.run_gc(&dataset, gc_req))
                .await
                .map_err(|e| ErrorData::internal_error(format!("mcp task failed: {e}"), None))?;
            Ok(match res {
                Ok(report) => {
                    PluginResponse::ok(serde_json::to_value(report).unwrap_or(Value::Null))
                }
                Err(err) => plugin_error_response(&err),
            })
        }
        other => Err(ErrorData::invalid_params(
            format!("unsupported world_dataset action '{other}'"),
            None,
        )),
    }
}

fn opt_usize_arg(
    args: &Map<String, Value>,
    snake: &str,
    camel: &str,
) -> Result<Option<usize>, ErrorData> {
    let Some(v) = args.get(snake).or_else(|| args.get(camel)) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(n) = v.as_u64().and_then(|u| usize::try_from(u).ok()) else {
        return Err(ErrorData::invalid_params(
            format!("parameter '{snake}' must be a non-negative integer"),
            None,
        ));
    };
    Ok(Some(n))
}

fn opt_bool_arg(args: &Map<String, Value>, snake: &str, camel: &str) -> Result<bool, ErrorData> {
    let Some(v) = args.get(snake).or_else(|| args.get(camel)) else {
        return Ok(false);
    };
    if v.is_null() {
        return Ok(false);
    }
    v.as_bool().ok_or_else(|| {
        ErrorData::invalid_params(format!("parameter '{snake}' must be a boolean"), None)
    })
}

fn opt_str_arg(
    args: &Map<String, Value>,
    snake: &str,
    camel: &str,
) -> Result<Option<String>, ErrorData> {
    let Some(v) = args.get(snake).or_else(|| args.get(camel)) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(s) = v.as_str() else {
        return Err(ErrorData::invalid_params(
            format!("parameter '{snake}' must be a string"),
            None,
        ));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

fn parse_quota_patch_args(args: &Map<String, Value>) -> Result<DatasetQuotaPatch, ErrorData> {
    Ok(DatasetQuotaPatch {
        max_branches_per_dataset: opt_usize_arg(
            args,
            "max_branches_per_dataset",
            "maxBranchesPerDataset",
        )?,
        max_active_proposals_per_branch: opt_usize_arg(
            args,
            "max_active_proposals_per_branch",
            "maxActiveProposalsPerBranch",
        )?,
        max_payload_bytes: opt_usize_arg(args, "max_payload_bytes", "maxPayloadBytes")?,
    })
}

fn parse_gc_args(args: &Map<String, Value>) -> Result<DatasetGcRequest, ErrorData> {
    Ok(DatasetGcRequest {
        branch: opt_str_arg(args, "branch", "branch")?,
        anchored_at: opt_str_arg(args, "anchored_at", "anchoredAt")?,
        dry_run: opt_bool_arg(args, "dry_run", "dryRun")?,
        purge_expired: opt_bool_arg(args, "purge_expired", "purgeExpired")?,
        purge_rejected: opt_bool_arg(args, "purge_rejected", "purgeRejected")?,
    })
}
