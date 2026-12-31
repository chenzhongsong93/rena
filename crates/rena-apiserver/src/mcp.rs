use crate::auth::{is_valid_dataset_name, ApiCallerIdentity};
use crate::auth::{
    parse_requested_mcp_profile, resolve_effective_mcp_profile, resolve_verified_markings,
    resolve_verified_on_behalf_of, CancelOnDrop, HEADER_ON_BEHALF_OF, HEADER_PRINCIPAL_MARKINGS,
};
use crate::datasets_mcp;
use crate::http::plugin_error_response;
use crate::state::ApiServerState;
use rena_plugin_spi::McpProfile;
use rena_plugin_spi::{
    parse_path_template, PathSegment, PluginCaller, PluginRequest, PluginResponse,
    RegisteredMcpTool, RequestTransport,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServerHandler;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

/// Unified Streamable HTTP MCP service alias hosted at `/mcp`.
pub type UnifiedMcpService = StreamableHttpService<UnifiedMcpServer, LocalSessionManager>;

/// Dynamic MCP server dispatching tool discovery & invocation through `PluginRegistry`.
#[derive(Clone)]
pub struct UnifiedMcpServer {
    state: ApiServerState,
}

impl UnifiedMcpServer {
    pub fn new(state: ApiServerState) -> Self {
        Self { state }
    }

    fn registered_to_mcp_tool(entry: &RegisteredMcpTool, profile: McpProfile) -> Tool {
        let spec = entry.binding.spec_for_profile(profile);
        let schema_map = spec.input_schema.as_object().cloned().unwrap_or_default();
        Tool::new_with_raw(
            spec.name.clone(),
            Some(Cow::Owned(spec.description.clone())),
            Arc::new(schema_map),
        )
    }

    fn profile_and_caller_from_context(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> (
        Option<ApiCallerIdentity>,
        Option<String>,
        Option<String>,
        McpProfile,
    ) {
        let parts = context.extensions.get::<axum::http::request::Parts>();
        let caller = parts
            .and_then(|p| p.extensions.get::<ApiCallerIdentity>())
            .cloned();
        let header_obo = parts
            .and_then(|p| p.headers.get(HEADER_ON_BEHALF_OF))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let header_markings = parts
            .and_then(|p| p.headers.get(HEADER_PRINCIPAL_MARKINGS))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let requested = parts.and_then(|p| parse_requested_mcp_profile(&p.headers, p.uri.query()));
        let effective = resolve_effective_mcp_profile(
            self.state.authenticator().is_some(),
            caller.as_ref(),
            requested,
        );
        (caller, header_obo, header_markings, effective)
    }

    fn response_to_mcp_result(resp: PluginResponse) -> CallToolResult {
        let is_error = resp.status >= 400;
        let text = serde_json::to_string(&resp.body).unwrap_or_else(|_| "{}".to_string());
        let mut result = if is_error {
            CallToolResult::error(vec![ContentBlock::text(text)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(text)])
        };
        result.structured_content = Some(resp.body).filter(Value::is_object);
        result
    }

    async fn call_tool_inner(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let tool_name = request.name.to_string();
        let (caller_identity, header_obo, header_markings, effective_profile) =
            self.profile_and_caller_from_context(context);
        let args_map: Map<String, Value> = request.arguments.unwrap_or_default();
        let arg_obo = args_map.get("on_behalf_of").and_then(Value::as_str);
        let verified_obo = match resolve_verified_on_behalf_of(
            caller_identity.as_ref(),
            header_obo.as_deref(),
            arg_obo,
        ) {
            Ok(obo) => obo,
            Err(denied) => return Ok(Self::response_to_mcp_result(denied)),
        };

        if datasets_mcp::is_dataset_tool(&tool_name) {
            if let Some(admin) = self.state.dataset_admin() {
                let resp = datasets_mcp::call_dataset_mcp_tool(
                    &self.state,
                    &tool_name,
                    args_map,
                    caller_identity.as_ref(),
                    effective_profile,
                    Arc::clone(admin),
                )
                .await?;
                return Ok(Self::response_to_mcp_result(resp));
            }
        }

        let Some(route) = self.state.resolve_mcp_tool(&tool_name) else {
            return Err(ErrorData::invalid_params(
                format!("unknown MCP tool '{tool_name}'; call tools/list to inspect tools"),
                None,
            ));
        };

        let action = args_map
            .get("action")
            .and_then(Value::as_str)
            .or(route.binding.default_action.as_deref());
        let required_profile = route.binding.required_profile_for_action(action);
        if required_profile > effective_profile {
            return Ok(Self::response_to_mcp_result(PluginResponse::error(
                403,
                "FORBIDDEN",
                format!(
                    "MCP tool '{}' (action {:?}) requires '{}' profile (effective: '{}')",
                    tool_name,
                    action,
                    required_profile.as_str(),
                    effective_profile.as_str()
                ),
                None,
            )));
        }
        let acl_op = route.binding.effective_acl_op(action);

        let explicit_dataset = match args_map.get("dataset") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_valid_dataset_name(s) => Some(s.clone()),
            Some(_) => {
                return Err(ErrorData::invalid_params(
                    "parameter 'dataset' must match ^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$ and not be reserved",
                    None,
                ))
            }
        };

        let bound_dataset = if route.scope.binds_dataset() {
            Some(
                explicit_dataset
                    .clone()
                    .unwrap_or_else(|| self.state.default_dataset_name().to_string()),
            )
        } else {
            None
        };

        if let Some(acl) = self.state.authorizer() {
            let acl_target = bound_dataset
                .as_deref()
                .unwrap_or_else(|| self.state.default_dataset_name());
            let allowed = caller_identity
                .as_ref()
                .is_some_and(|id| acl.authorize(&id.tenant, &id.user, acl_target, acl_op));
            if !allowed {
                return Ok(Self::response_to_mcp_result(PluginResponse::error(
                    403,
                    "FORBIDDEN",
                    format!("caller lacks {acl_op:?} permission on dataset '{acl_target}'"),
                    None,
                )));
            }
        }

        if let (Some(target_ds), Some(admin)) = (&bound_dataset, self.state.dataset_admin()) {
            if !admin.exists(target_ds) {
                return Ok(Self::response_to_mcp_result(PluginResponse::error(
                    404,
                    "NOT_FOUND",
                    format!("dataset '{target_ds}' does not exist or has been deleted"),
                    None,
                )));
            }
        }

        let (path_params, rendered_path) = if route.decoupled {
            (BTreeMap::new(), format!("/mcp/{tool_name}"))
        } else {
            let pp = extract_path_params(&route.operation.path_template, &args_map)
                .map_err(|msg| ErrorData::invalid_params(msg, None))?;
            let rp = render_full_path(
                &route.group,
                &route.version,
                explicit_dataset.as_deref(),
                &route.operation.path_template,
                &pp,
            );
            (pp, rp)
        };

        let (allow_markings, deny_markings) =
            match resolve_verified_markings(caller_identity.as_ref(), header_markings.as_deref()) {
                Ok(m) => m,
                Err(denied) => return Ok(Self::response_to_mcp_result(denied)),
            };
        let caller = match caller_identity {
            Some(id) => PluginCaller {
                tenant: Some(id.tenant),
                user: Some(id.user),
                authenticated: true,
                principal_kind: id.principal_kind,
                max_mcp_profile: id.max_mcp_profile,
                on_behalf_of: verified_obo,
                effective_mcp_profile: effective_profile,
                allow_markings,
                deny_markings,
            },
            None => PluginCaller {
                effective_mcp_profile: effective_profile,
                ..PluginCaller::default()
            },
        };

        let plugin_req = PluginRequest {
            operation_id: route.operation.id.clone(),
            group: route.group,
            version: route.version,
            resource: route.operation.resource.clone(),
            dataset: bound_dataset,
            http_method: route.operation.http_method,
            path: rendered_path,
            path_params,
            query_params: BTreeMap::new(),
            body: Value::Object(args_map),
            caller,
            transport: RequestTransport::Mcp,
            request_id: None,
            headers: BTreeMap::new(),
        };

        let plugin = route.plugin;
        let cancel_guard = CancelOnDrop::new();
        let cancel_token = cancel_guard.token();
        let result = tokio::task::spawn_blocking(move || {
            plugin.handle_with_cancel(plugin_req, cancel_token)
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("mcp plugin task failed: {e}"), None))?;
        cancel_guard.disarm();

        let response = match result {
            Ok(resp) => resp,
            Err(err) => plugin_error_response(&err),
        };
        Ok(Self::response_to_mcp_result(response))
    }
}

impl ServerHandler for UnifiedMcpServer {
    fn get_info(&self) -> ServerConfig {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "rena-apiserver",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Rena unified GVR API & MCP gateway (Streamable HTTP /mcp). Call tools/list to discover dynamically registered plugin tools.",
            )
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        let (_, _, _, effective_profile) = self.profile_and_caller_from_context(&context);
        let mut tools: Vec<Tool> = self
            .state
            .list_mcp_tools()
            .iter()
            .filter(|entry| entry.binding.min_profile <= effective_profile)
            .map(|entry| Self::registered_to_mcp_tool(entry, effective_profile))
            .collect();
        if self.state.dataset_admin().is_some() {
            tools.extend(datasets_mcp::dataset_mcp_tools(effective_profile));
            tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        if self.state.dataset_admin().is_some() {
            if let Some(t) = datasets_mcp::get_dataset_mcp_tool(name, McpProfile::Admin) {
                return Some(t);
            }
        }
        self.state.resolve_mcp_tool(name).map(|route| {
            let schema_map = route
                .tool
                .input_schema
                .as_object()
                .cloned()
                .unwrap_or_default();
            Tool::new_with_raw(
                route.tool.name,
                Some(Cow::Owned(route.tool.description)),
                Arc::new(schema_map),
            )
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.call_tool_inner(request, &context)
            .await
            .map(CallToolResponse::from)
    }
}

/// Constructs a single shared Streamable HTTP MCP service instance for `/mcp`.
pub fn build_mcp_service(state: ApiServerState) -> Arc<UnifiedMcpService> {
    let factory_state = state.clone();
    let factory = move || -> Result<UnifiedMcpServer, std::io::Error> {
        Ok(UnifiedMcpServer::new(factory_state.clone()))
    };
    let mut config = StreamableHttpServerConfig::default().with_json_response(true);
    if !state.config().mcp_allowed_hosts.is_empty() {
        config = config.with_allowed_hosts(state.config().mcp_allowed_hosts.iter().cloned());
    }
    Arc::new(StreamableHttpService::new(
        factory,
        Arc::new(LocalSessionManager::default()),
        config,
    ))
}

fn extract_path_params(
    template: &str,
    args: &Map<String, Value>,
) -> Result<BTreeMap<String, String>, String> {
    let segments = parse_path_template(template).map_err(|e| e.to_string())?;
    let mut params = BTreeMap::new();
    for seg in segments {
        let param_name = match seg {
            PathSegment::Static(_) => None,
            PathSegment::Param(name) => Some(name),
            PathSegment::ParamAction { param, .. } => Some(param),
        };
        if let Some(name) = param_name {
            let Some(val) = args.get(&name).and_then(Value::as_str) else {
                return Err(format!("missing required string parameter '{name}'"));
            };
            if val.trim().is_empty() || val.contains('/') || val == "." || val == ".." {
                return Err(format!("invalid path parameter '{name}'"));
            }
            params.insert(name, val.to_string());
        }
    }
    Ok(params)
}

fn render_full_path(
    group: &str,
    version: &str,
    dataset: Option<&str>,
    template: &str,
    params: &BTreeMap<String, String>,
) -> String {
    let mut rendered = String::new();
    if let Ok(segs) = parse_path_template(template) {
        for seg in segs {
            rendered.push('/');
            match seg {
                PathSegment::Static(s) => rendered.push_str(&s),
                PathSegment::Param(k) => {
                    if let Some(v) = params.get(&k) {
                        rendered.push_str(v);
                    }
                }
                PathSegment::ParamAction { param, action } => {
                    if let Some(v) = params.get(&param) {
                        rendered.push_str(v);
                        rendered.push(':');
                        rendered.push_str(&action);
                    }
                }
            }
        }
    }
    match dataset {
        Some(ds) => format!("/v1/api/{group}/{version}/datasets/{ds}{rendered}"),
        None => format!("/v1/api/{group}/{version}{rendered}"),
    }
}
