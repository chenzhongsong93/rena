use axum::http::StatusCode;
use rena_fuseki::auth::{Op, VerifiedUser};
use rena_fuseki::oag_guard::is_live_branch_dataset;
use rena_fuseki::oag_tools_http::{dispatch_tool_call, write_tool_call_audit_maybe, OagToolsMount};
use rena_fuseki::state::AppState;
use rena_oag::tools::{OagTool, OagToolKind};
use rena_plugin_spi::{
    is_valid_mcp_tool_name, ApiExtensionPlugin, ApiOp, McpProfile, McpToolBinding, McpToolSpec,
    PluginCaller, PluginError, PluginManifest, PluginRequest, PluginResponse, PluginResult,
    RenaPlugin, ResourceScope, ResourceSpec, PLUGIN_CONTRACT_V1,
};
use rena_rdf::term::{Literal, Term};
use rena_storage::Dataset;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Instant;

/// Canonical plugin identifier for the unified `/mcp` OAG tools bridge.
pub const OAG_TOOLS_PLUGIN_ID: &str = "rena.oag.tools";

const OP_PREFIX: &str = "oag.v1.tool.";

/// Extension plugin bridging Fuseki's `OagToolsMount` into `rena-apiserver`'s unified `/mcp`.
pub struct OagToolsPlugin<D: Dataset> {
    state: AppState<D>,
    mount: Arc<OagToolsMount>,
    default_dataset: String,
}

impl<D> OagToolsPlugin<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    /// Constructs and fail-fast validates an OAG MCP bridge against reserved `world_*` names.
    pub fn try_new(state: AppState<D>) -> Result<Self, String> {
        let Some(mount) = state.oag_tools.clone() else {
            return Err("cannot construct OagToolsPlugin without AppState.oag_tools".into());
        };

        let tools = mount.tools.tools();
        let mut seen: HashSet<String> = HashSet::with_capacity(tools.len());
        for tool in tools {
            if tool.name.starts_with("world_") {
                return Err(format!(
                    "OAG tool '{}' collides with reserved unified MCP 'world_*' namespace",
                    tool.name
                ));
            }
            if !is_valid_mcp_tool_name(&tool.name) {
                return Err(format!(
                    "OAG tool '{}' is not a valid unified MCP identifier (expected ^[a-zA-Z0-9_-]{{1,64}}$)",
                    tool.name
                ));
            }
            if !seen.insert(tool.name.clone()) {
                return Err(format!(
                    "duplicate OAG tool '{}' detected during unified MCP registration",
                    tool.name
                ));
            }
        }

        let default_dataset = state.registry.default_dataset().to_string();
        Ok(Self {
            state,
            mount,
            default_dataset,
        })
    }

    fn resolve_dataset<'a>(
        &'a self,
        req: &'a PluginRequest,
        args: &'a Map<String, Value>,
    ) -> PluginResult<&'a str> {
        if let Some(ds) = req.dataset.as_deref() {
            let trimmed = ds.trim();
            if trimmed.is_empty() {
                return Err(PluginError::BadRequest(
                    "MCP 'dataset' argument must not be empty".into(),
                ));
            }
            return Ok(trimmed);
        }
        match args.get("dataset") {
            None | Some(Value::Null) => Ok(self.default_dataset.as_str()),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Err(PluginError::BadRequest(
                        "MCP 'dataset' argument must not be empty".into(),
                    ))
                } else {
                    Ok(trimmed)
                }
            }
            Some(_) => Err(PluginError::BadRequest(
                "MCP 'dataset' argument must be a string".into(),
            )),
        }
    }

    fn enforce_dec016_and_acl(
        &self,
        caller: &PluginCaller,
        ds: &str,
        tool: &OagTool,
    ) -> PluginResult<Option<axum::Extension<VerifiedUser>>> {
        let auth_active = self.state.auth.is_some();
        if auth_active && !caller.is_human_exempt() {
            if !tool.perspective_safe {
                return Err(PluginError::Forbidden(format!(
                    "AutonomousAgent cannot invoke OAG tool '{}' because oag:perspectiveSafe is not true",
                    tool.name
                )));
            }
            if is_live_branch_dataset(&self.state, ds) {
                return Err(PluginError::Forbidden(format!(
                    "AutonomousAgent cannot invoke OAG tools on live causal branch dataset '{ds}'; use unified /mcp world_* tools with explicit perspective"
                )));
            }
        }

        let vu = caller_to_verified_user(caller);
        if auth_active {
            if let Some(acl) = &self.state.acl {
                let Some(axum::Extension(user)) = &vu else {
                    return Err(PluginError::Forbidden(
                        "authenticated caller identity is required for ACL check".into(),
                    ));
                };
                let op = match &tool.kind {
                    OagToolKind::Data { .. } | OagToolKind::Logic { .. } => Op::Read,
                    OagToolKind::Action { .. } => Op::Write,
                };
                if !acl.authorize(&user.tenant, &user.user, ds, op) {
                    return Err(PluginError::Forbidden(format!(
                        "ACL denied OAG tool '{}' access on dataset '{ds}'",
                        tool.name
                    )));
                }
            }
        }

        Ok(vu)
    }
}

impl<D> RenaPlugin for OagToolsPlugin<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: OAG_TOOLS_PLUGIN_ID.into(),
            group: "oag".into(),
            version: "v1".into(),
            kind: PluginKind::Extension,
            summary: "Unified /mcp bridge for RDF-defined OAG Data/Logic/Action tools".into(),
            capabilities: vec![],
            dependencies: vec![],
        }
    }
}

impl<D> ApiExtensionPlugin for OagToolsPlugin<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    fn resources(&self) -> Vec<ResourceSpec> {
        Vec::new()
    }

    fn mcp_tools(&self) -> Vec<McpToolBinding> {
        self.mount
            .tools
            .tools()
            .into_iter()
            .map(|tool| tool_to_binding(&tool))
            .collect()
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        let Some(tool_name) = req.operation_id.strip_prefix(OP_PREFIX) else {
            return Err(PluginError::NotFound(format!(
                "unknown OAG MCP operation '{}'",
                req.operation_id
            )));
        };
        let Some(tool) = self.mount.tools.tool(tool_name) else {
            return Err(PluginError::NotFound(format!(
                "unknown OAG tool '{tool_name}'"
            )));
        };

        let args = match &req.body {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            _ => {
                return Err(PluginError::BadRequest(
                    "MCP tool arguments must be a JSON object".into(),
                ));
            }
        };

        let ds = self.resolve_dataset(&req, &args)?;
        let vu = self.enforce_dec016_and_acl(&req.caller, ds, &tool)?;

        let dataset = self
            .state
            .datasets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(ds)
            .cloned()
            .ok_or_else(|| PluginError::NotFound(format!("dataset '{ds}' not found")))?;

        let (provided, raw_body) = build_dispatch_inputs(&tool, &args)?;
        let started = Instant::now();
        let dispatch = dispatch_tool_call(
            &self.state,
            ds,
            &dataset,
            &self.mount,
            &tool,
            &provided,
            &vu,
            &raw_body,
        );
        write_tool_call_audit_maybe(
            dataset.as_ref(),
            &tool,
            "mcp",
            &dispatch,
            &vu,
            started.elapsed(),
        );

        axum_response_to_plugin(dispatch.resp)
    }
}

use rena_plugin_spi::PluginKind;

fn tool_to_binding(tool: &OagTool) -> McpToolBinding {
    let mut properties = Map::new();
    let mut required = Vec::new();
    match &tool.kind {
        OagToolKind::Data { params, .. } | OagToolKind::Logic { params, .. } => {
            for p in params {
                properties.insert(p.pname.clone(), json!({ "type": "string" }));
                if p.required && p.default.is_none() {
                    required.push(Value::String(p.pname.clone()));
                }
            }
        }
        OagToolKind::Action { .. } => {}
    }
    properties.entry("dataset".to_string()).or_insert_with(|| {
        json!({
            "type": "string",
            "description": "Target dataset name (defaults to server default dataset)."
        })
    });

    let mut schema = Map::new();
    schema.insert("type".into(), Value::String("object".into()));
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".into(), Value::Array(required));
    }

    let description = tool
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("OAG {} tool '{}'", tool.type_name(), tool.name));

    let min_profile = if tool.perspective_safe {
        McpProfile::Agent
    } else {
        McpProfile::Author
    };
    let default_op = match &tool.kind {
        OagToolKind::Action { .. } => ApiOp::Write,
        OagToolKind::Data { .. } | OagToolKind::Logic { .. } => ApiOp::Read,
    };

    McpToolBinding {
        operation_id: format!("{OP_PREFIX}{}", tool.name),
        resource: "tools".into(),
        scope: ResourceScope::Both,
        default_op,
        action_ops: BTreeMap::new(),
        min_profile,
        action_min_profiles: BTreeMap::new(),
        default_action: None,
        spec: McpToolSpec {
            name: tool.name.clone(),
            description,
            input_schema: Value::Object(schema),
        },
        agent_spec: None,
    }
}

fn caller_to_verified_user(caller: &PluginCaller) -> Option<axum::Extension<VerifiedUser>> {
    if !caller.authenticated {
        return None;
    }
    let user = caller
        .user
        .as_deref()
        .or(caller.on_behalf_of.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let tenant = caller
        .tenant
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(rena_fuseki::auth::DEFAULT_TENANT);
    Some(axum::Extension(VerifiedUser {
        tenant: tenant.to_string(),
        user: user.to_string(),
    }))
}

type BoundDispatchInputs = (Vec<(String, Term)>, Vec<u8>);

fn build_dispatch_inputs(
    tool: &OagTool,
    args: &Map<String, Value>,
) -> PluginResult<BoundDispatchInputs> {
    match &tool.kind {
        OagToolKind::Data { params, .. } | OagToolKind::Logic { params, .. } => {
            let has_dataset_param = params.iter().any(|p| p.pname == "dataset");
            let has_obo_param = params.iter().any(|p| p.pname == "on_behalf_of");
            let mut provided = Vec::with_capacity(args.len());
            for (k, v) in args {
                if (k == "dataset" && !has_dataset_param) || (k == "on_behalf_of" && !has_obo_param)
                {
                    continue;
                }
                let Value::String(s) = v else {
                    return Err(PluginError::BadRequest(format!(
                        "OAG tool '{}' parameter '{k}' must be a string",
                        tool.name
                    )));
                };
                provided.push((
                    k.clone(),
                    Term::Literal(Literal {
                        lexical: s.clone(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                ));
            }
            Ok((provided, Vec::new()))
        }
        OagToolKind::Action { .. } => {
            let mut params_obj = Map::new();
            for (k, v) in args {
                if k == "dataset" || k == "on_behalf_of" {
                    continue;
                }
                params_obj.insert(k.clone(), v.clone());
            }
            let raw_body = serde_json::to_vec(&json!({ "params": params_obj })).map_err(|e| {
                PluginError::Internal(format!("serialize action params failed: {e}"))
            })?;
            Ok((Vec::new(), raw_body))
        }
    }
}

fn axum_response_to_plugin(resp: axum::response::Response) -> PluginResult<PluginResponse> {
    let status = resp.status();
    let bytes = read_body_bytes(resp.into_body()).map_err(PluginError::Internal)?;
    let parsed_json = serde_json::from_slice::<Value>(&bytes).ok();

    if status.is_client_error() || status.is_server_error() {
        let msg = extract_error_message(parsed_json.as_ref(), &bytes, status);
        return Err(match status {
            StatusCode::BAD_REQUEST => PluginError::BadRequest(msg),
            StatusCode::FORBIDDEN => PluginError::Forbidden(msg),
            StatusCode::NOT_FOUND => PluginError::NotFound(msg),
            StatusCode::CONFLICT => PluginError::Conflict(msg),
            StatusCode::UNPROCESSABLE_ENTITY => PluginError::UnprocessableEntity(msg),
            StatusCode::TOO_MANY_REQUESTS => PluginError::TooManyRequests(msg),
            StatusCode::SERVICE_UNAVAILABLE => PluginError::ServiceUnavailable(msg),
            _ => PluginError::Internal(msg),
        });
    }

    let body = if bytes.is_empty() {
        json!({ "ok": true })
    } else if let Some(val) = parsed_json {
        val
    } else {
        json!({ "text": String::from_utf8_lossy(&bytes).into_owned() })
    };

    Ok(PluginResponse {
        status: status.as_u16(),
        headers: BTreeMap::new(),
        body,
    })
}

fn extract_error_message(parsed: Option<&Value>, bytes: &[u8], status: StatusCode) -> String {
    if let Some(v) = parsed {
        if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
        if let Some(err) = v.get("error").and_then(|e| {
            e.as_str()
                .or_else(|| e.get("message").and_then(|m| m.as_str()))
        }) {
            return err.to_string();
        }
        return v.to_string();
    }
    let raw = String::from_utf8_lossy(bytes).trim().to_string();
    if raw.is_empty() {
        status.to_string()
    } else {
        raw
    }
}

fn read_body_bytes(body: axum::body::Body) -> Result<Vec<u8>, String> {
    fn noop_clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &NOOP_VTABLE)
    }
    fn noop(_: *const ()) {}
    static NOOP_VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);

    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &NOOP_VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(axum::body::to_bytes(body, usize::MAX));
    match Pin::new(&mut fut).poll(&mut cx) {
        Poll::Ready(res) => res
            .map(|b| b.to_vec())
            .map_err(|e| format!("failed to read OAG response body: {e}")),
        Poll::Pending => {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle
                    .block_on(fut)
                    .map(|b| b.to_vec())
                    .map_err(|e| format!("failed to read OAG response body: {e}"))
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("failed to build tokio runtime for OAG response: {e}"))?
                    .block_on(fut)
                    .map(|b| b.to_vec())
                    .map_err(|e| format!("failed to read OAG response body: {e}"))
            }
        }
    }
}
