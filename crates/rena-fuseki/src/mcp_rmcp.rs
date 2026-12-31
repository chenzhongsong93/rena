//! 批 BX2（ADR-BX2-2/BX2-3 + BX2-6 源码实证补丁）：MCP 端点 rmcp 官方 SDK
//! 适配——批 BX 手搓 JSON-RPC 面（mcp_http.rs）作废删除，协议面（会话/版本
//! 协商/SSE 帧/discover）全交 rmcp 3.2.0；rena 侧只保留 OAG registry
//! dispatch_tool_call 单源分派 + 审计 toolType="mcp" 接线（能力不推翻，
//! 实现替换——spec §0.1 裁决 4）。
//!
//! 设计圣经：`specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`
//! §4 + §7（rmcp 3.2.0 vendored 源码核对补丁——挂载/签名/config/feature 钉版）。
//!
//! ## 端点契约（SDK 接管后的协议面事实——ADR-BX2-6 源码实证）
//!
//! `POST|GET|DELETE /dataset/{ds}/mcp`——同路径保留，handler 查表取/建
//! per-dataset `StreamableHttpService` 后 `service.handle(request)` 直返
//! （`Error = !` 无失败面）。SDK 协议面：
//!
//! - POST 须 `Accept: application/json, text/event-stream` 双含（否则 406）
//!   且 `Content-Type: application/json`（否则 415）——MCP Streamable HTTP
//!   规范硬条款，SDK 强制；
//! - `initialize` 恒走 legacy 会话路径（协议 2026-07-28 起握手退役，SDK
//!   自动分流）→ SSE 响应 + `Mcp-Session-Id` 头；会话管理 =
//!   `LocalSessionManager`（手搓 mcp_sessions 表删除——ADR-BX2-3）；
//! - `server/discover` 无会话直答（`json_response: true` → 单 JSON 响应，
//!   对齐批 BX 单 JSON 面）；
//! - `MCP-Protocol-Version` 头不在 SDK KNOWN_VERSIONS（2024-11-05 ~
//!   2026-07-28 五版）→ 400 纯文本拒；版本协商本身由
//!   `ServerHandler::supported_protocol_versions` 默认全知面接管；
//! - Host 校验（DNS rebinding 防护）：`allowed_hosts` 缺省 loopback-only
//!   （localhost/127.0.0.1/::1，不带端口条目匹配任意端口）——生产非
//!   loopback 部署必须经 CLI `--mcp-allowed-hosts` 显式配置（整表替换
//!   缺省集），否则 Host 校验拒（403）。
//!
//! ## 工具面（rena 侧保留面）
//!
//! - `get_info` → ServerInfo（name="rena-mcp"，version = crate 版本，
//!   capabilities.tools 启用，instructions 简述三入口）；
//! - `list_tools`/`get_tool` → OAG registry 枚举面单源（与 GET
//!   /dataset/{ds}/oag/tools 同源数据；inputSchema 最小映射沿用批 BX
//!   口径）；registry 未装配 → list_tools 空表（ADR-BX2-2），call_tool
//!   明确错误（-32002 语义 → SDK `ErrorCode::RESOURCE_NOT_FOUND`）；
//! - `call_tool` → 参数信封（字符串值字面量面，非字符串值 →
//!   `invalid_params` -32602，批 BX 参数面逐字保持）→ **dispatch_tool_call
//!   单源**（与 HTTP `POST /oag/tools/{name}` 同一函数）→ 结果映射
//!   `CallToolResult`：响应体原文 text 镜像 + JSON object 体升
//!   `structured_content` 承载；工具执行失败 = `CallToolResult::error`
//!   （is_error=true）**不是**协议层 McpError——与批 BX「isError 工具
//!   失败」语义逐字对齐；未知工具 = `invalid_params`（-32602 族）；
//! - 审计：call_tool 经 `write_tool_call_audit_maybe` 落 ToolCall 审计
//!   （tool_type="mcp"——信封来源可区分；ADR-AP3 触发口径不变：已解析
//!   工具的调用期结果入审计，请求级拒绝〔未知工具/坏参数〕不入）；
//! - auth/ACL：classify `/dataset/{ds}/mcp` → Read 档维持批 BX 原档
//!   （auth.rs 不动）；请求 HTTP parts 由 SDK 注入 RequestContext
//!   extensions（tower.rs 实证），VerifiedUser 经 parts.extensions 取回。
//!
//! 明确不做（ADR-BX2-5 登记需求驱动）：OAuth RS 模型 / MCP Extensions
//! 框架 / resources·prompts 面 / Tasks 扩展（SEP-2663）/ stdio
//! transport / 旧 2024-11-05 HTTP+SSE。

use crate::auth::VerifiedUser;
use crate::oag_guard::{
    caller_is_autonomous_agent, check_oag_access, filter_tools_for_caller, forbidden_http_response,
    forbidden_mcp_error, is_live_branch_dataset,
};
use crate::oag_tools_http::{dispatch_tool_call, write_tool_call_audit_maybe};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use rena_oag::tools::{OagTool, OagToolParam};
use rena_rdf::term::{Literal, Term};
use rena_storage::Dataset;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServerHandler;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

/// tools/call 结果体物化上限（MCP text content 上界——批 BX 同值 64MB）
const MAX_MCP_TEXT_BYTES: usize = 64 * 1024 * 1024;

/// per-dataset MCP 服务（批 BX2 ADR-BX2-3）：rmcp StreamableHttpService
/// 钉版形态——ServerHandler = RenaMcpServer，会话管理 = LocalSessionManager
/// （跨实例恢复钩 session_store 归集群续批注记，本批不用）
pub type RenaMcpService<D> = StreamableHttpService<RenaMcpServer<D>, LocalSessionManager>;

/// per-dataset MCP 服务表（dataset 名 → 服务 Arc；AppState.mcp_services 承载）
pub type McpServiceMap<D> = HashMap<String, Arc<RenaMcpService<D>>>;

/// rena MCP 服务器（批 BX2 ADR-BX2-2）：per-dataset 实例——ServerHandler
/// 手写 impl（动态工具面，宏路径不适用：spec §0.1 裁决 5/备选 7）。
/// 字段 = dataset 名 + AppState 克隆（Arc 字段浅克隆——datasets/registry/
/// 审计面经 st 取，生命周期随进程注册表）
pub struct RenaMcpServer<D: Dataset> {
    ds: String,
    st: AppState<D>,
}

impl<D> RenaMcpServer<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    /// registry 枚举面 → rmcp Tool 映射（list_tools/get_tool 共用单源——
    /// inputSchema 最小映射口径继承批 BX：`{type:"object",
    /// properties:{p:{type:"string"}}, required:[..]}`；无 SHACL 高级约束，
    /// 诚实降级〔服务端二次校验为准〕）
    fn tool_to_mcp(tool: &OagTool) -> Tool {
        let params: &[OagToolParam] = match &tool.kind {
            rena_oag::tools::OagToolKind::Data { params, .. } => params,
            rena_oag::tools::OagToolKind::Logic { params, .. } => params,
            rena_oag::tools::OagToolKind::Action { .. } => &[],
        };
        let mut properties = serde_json::Map::new();
        for p in params {
            properties.insert(p.pname.clone(), serde_json::json!({ "type": "string" }));
        }
        let required: Vec<Value> = params
            .iter()
            .filter(|p| p.required && p.default.is_none())
            .map(|p| Value::String(p.pname.clone()))
            .collect();
        let mut schema = serde_json::Map::new();
        schema.insert("type".to_string(), Value::String("object".to_string()));
        schema.insert("properties".to_string(), Value::Object(properties));
        schema.insert("required".to_string(), Value::Array(required));
        Tool::new_with_raw(
            tool.name.clone(),
            tool.description.clone().map(Cow::Owned),
            Arc::new(schema),
        )
    }

    /// registry 解析（None = 未装配——list_tools 空表/call_tool -32002 两路
    /// 消费；dataset 存在性由路由 handler 先行 404，本处防御性复查）
    fn mount(&self) -> Option<Arc<crate::oag_tools_http::OagToolsMount>> {
        self.st.oag_tools.clone()
    }

    pub(crate) fn list_tools_for_caller(
        &self,
        vu: Option<&VerifiedUser>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = match self.mount() {
            Some(mount) => {
                let raw = mount.tools.tools();
                let allowed = filter_tools_for_caller(&self.st, &self.ds, vu, raw)
                    .map_err(forbidden_mcp_error)?;
                allowed.iter().map(|t| Self::tool_to_mcp(t)).collect()
            }
            None => {
                check_oag_access(&self.st, &self.ds, vu, None).map_err(forbidden_mcp_error)?;
                Vec::new()
            }
        };
        Ok(ListToolsResult::with_all_items(tools))
    }

    /// tools/call 本体（dispatch_tool_call 单源消费 + 审计接线；返回
    /// CallToolResult——错误语义分岔：协议级 = Err(ErrorData)，工具执行级
    /// = Ok(CallToolResult::error)〔is_error=true〕，批 BX 逐字对齐）
    async fn call_tool_inner(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let name = request.name.to_string();
        // 参数信封：v1 MCP 参数面 = 字符串值（→ 简单字面量，RDF 1.1 语义即
        // xsd:string——action 端点 json_value_to_term String 臂同口径）；
        // 非字符串值 = 请求级拒绝（-32602，批 BX 参数面逐字保持；结构化值
        // 走 /oag/tools JSON→Term 同源映射）
        let arguments = request.arguments.unwrap_or_default();
        let mut provided: Vec<(String, Term)> = Vec::with_capacity(arguments.len());
        for (k, val) in &arguments {
            let Some(s) = val.as_str() else {
                return Err(ErrorData::invalid_params(
                    format!(
                        "参数 {k} 值须为字符串（v1 MCP 信封参数面；结构化值走 /oag/tools JSON→Term 同源映射）"
                    ),
                    None,
                ));
            };
            provided.push((
                k.clone(),
                Term::Literal(Literal {
                    lexical: s.to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ));
        }
        // VerifiedUser 取回：SDK 把 HTTP request parts 注入 RequestContext
        // extensions（tower.rs 实证），auth 层 VerifiedUser 在 parts.extensions
        let vu_ext: Option<axum::Extension<VerifiedUser>> = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<VerifiedUser>())
            .cloned()
            .map(axum::Extension);
        // dataset / registry / 工具解析 + 分派 + 审计（错误优先级与 HTTP
        // 调用端点同序）。rmcp 协议壳保持 async；同步查询/事务/审计整体下沉
        // blocking pool，避免 ActionTool 在集群态等待 Raft apply 时饿死 runtime。
        let st = self.st.clone();
        let ds = self.ds.clone();
        let (resp, audit_status) = tokio::task::spawn_blocking(move || {
            let dataset = st
                .dataset_arc(&ds)
                .map_err(|message| ErrorData::internal_error(message, None))?
                .ok_or_else(|| {
                    ErrorData::resource_not_found(format!("dataset not found: {ds}"), None)
                })?;
            let vu_ref = vu_ext.as_ref().map(|e| &e.0);
            check_oag_access(&st, &ds, vu_ref, None).map_err(forbidden_mcp_error)?;
            let Some(mount) = &st.oag_tools else {
                return Err(ErrorData::resource_not_found(
                    "oag tools not configured",
                    None,
                ));
            };
            let Some(tool) = mount.tools.tool(&name) else {
                return Err(ErrorData::invalid_params(
                    format!("未知工具: {name}（tools/list 列出已注册工具）"),
                    None,
                ));
            };
            check_oag_access(&st, &ds, vu_ref, Some(&tool)).map_err(forbidden_mcp_error)?;
            let raw_body = serde_json::to_vec(&serde_json::json!({ "params": arguments }))
                .map_err(|e| ErrorData::internal_error(format!("arguments 转写失败: {e}"), None))?;
            let start = Instant::now();
            let out = dispatch_tool_call(
                &st, &ds, &dataset, mount, &tool, &provided, &vu_ext, &raw_body,
            );
            let status = out.status.clone();
            write_tool_call_audit_maybe(
                dataset.as_ref(),
                &tool,
                "mcp",
                &out,
                &vu_ext,
                start.elapsed(),
            );
            Ok::<_, ErrorData>((out.resp, status))
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("MCP blocking 任务失败: {e}"), None))??;
        // 响应体物化（Response → text——MCP content 信封；HTTP 信封同一
        // 响应体）
        let (_, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, MAX_MCP_TEXT_BYTES)
            .await
            .map_err(|e| ErrorData::internal_error(format!("结果体物化失败: {e}"), None))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let is_error = audit_status == "error";
        let mut result = if is_error {
            CallToolResult::error(vec![ContentBlock::text(text.clone())])
        } else {
            CallToolResult::success(vec![ContentBlock::text(text.clone())])
        };
        // JSON object 体升 structured_content 承载（ADR-BX2-6-4；Turtle 等
        // 非 JSON 体 None——content 文本镜像为唯一载体）
        result.structured_content = serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object);
        Ok(result)
    }
}

impl<D> ServerHandler for RenaMcpServer<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    fn get_info(&self) -> ServerConfig {
        rmcp::model::InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rena-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "[DEPRECATED: migrate to unified /mcp] rena legacy per-dataset MCP 端点（dataset={}）三入口：initialize 握手 / tools·list+call \
                 工具面（OAG registry 单源枚举与分派）/ server·discover 发现；\
                 工具参数信封 = 字符串值字面量面；新接入请改用统一网关 /mcp",
                self.ds
            ))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        let vu = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<VerifiedUser>());
        std::future::ready(self.list_tools_for_caller(vu))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        // SDK 校验一致性消费面（SEP-2243 schema 缓存经 get_tool 惰性填充）
        self.mount()
            .and_then(|mount| mount.tools.tool(name))
            .map(|tool| Self::tool_to_mcp(&tool))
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

/// per-dataset MCP 服务工厂（批 BX2 ADR-BX2-3 + BX2-6-1 定稿：工厂闭包
/// 无请求位——「带 request parts」变体源码实证不存在）：闭包捕获 ds 与
/// AppState 克隆；config 三件套 = json_response:true（对齐批 BX 单 JSON
/// 响应面），legacy_session_mode 默认 true（旧版会话 SDK
/// LocalSessionManager 接管），allowed_hosts 从 AppState 注入（空 = SDK
/// loopback-only 缺省——**生产非 loopback 部署必须经 CLI
/// --mcp-allowed-hosts 显式配置**，否则 Host 校验拒；其余字段 Default）
pub fn build_mcp_service<D>(ds: String, st: AppState<D>) -> RenaMcpService<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let factory_ds = ds.clone();
    let factory_st = st.clone();
    let factory = move || -> Result<RenaMcpServer<D>, std::io::Error> {
        Ok(RenaMcpServer {
            ds: factory_ds.clone(),
            st: factory_st.clone(),
        })
    };
    let mut config = StreamableHttpServerConfig::default().with_json_response(true);
    if !st.mcp_allowed_hosts.is_empty() {
        config = config.with_allowed_hosts(st.mcp_allowed_hosts.iter().cloned());
    }
    StreamableHttpService::new(factory, Arc::new(LocalSessionManager::default()), config)
}

/// 服务表惰性解析（快路径读锁查表 → dataset 存在性判定〔未知 → 404 精确
/// 文案，不建服务〕→ 写锁 entry 建表）。动态建库兼容（批 AA 后建 dataset
/// 首请求即建服务）；动态删库后残留条目由 handler 先行 404 拦截不可达
fn resolve_mcp_service<D>(
    st: &AppState<D>,
    ds: &str,
) -> Result<Arc<RenaMcpService<D>>, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 固定锁序 registry → MCP table。持 registry 读锁只做存在性判定与服务表
    // 取/建；delete 取得写锁后会摘册并清表，因而不存在“删除后旧服务回填”。
    let datasets = st.datasets.read().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "dataset registry lock poisoned".to_string(),
        )
    })?;
    if !datasets.contains_key(ds) {
        return Err((StatusCode::NOT_FOUND, format!("dataset not found: {ds}")));
    }
    {
        let table = st.mcp_services.read().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "mcp service table lock poisoned".to_string(),
            )
        })?;
        if let Some(svc) = table.get(ds) {
            return Ok(Arc::clone(svc));
        }
    }
    let mut table = st.mcp_services.write().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "mcp service table lock poisoned".to_string(),
        )
    })?;
    Ok(Arc::clone(table.entry(ds.to_string()).or_insert_with(
        || Arc::new(build_mcp_service(ds.to_string(), st.clone())),
    )))
}

/// POST|GET|DELETE /dataset/{ds}/mcp——路由 handler：查表取/建 per-dataset
/// 服务后 `service.handle(request)` 直返（SDK `Error = !` 无失败面，接线
/// 零胶水；GET = SSE 流/DELETE = 会话关闭由 SDK 按协商协议形态处理）
pub async fn mcp_handler<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    req: axum::extract::Request,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let svc = resolve_mcp_service(&st, &ds)?;
    let vu = req.extensions().get::<VerifiedUser>();
    if caller_is_autonomous_agent(&st, vu) && is_live_branch_dataset(&st, &ds) {
        return Ok(forbidden_http_response(format!(
            "403 FORBIDDEN: AutonomousAgent cannot access legacy /dataset/{ds}/mcp on a live causal branch dataset; use unified /mcp with explicit perspective"
        )));
    }
    let resp = svc.handle(req).await;
    Ok(resp.map(axum::body::Body::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthMcpProfile, AuthPolicy, AuthPrincipalKind};
    use crate::oag_tools_http::{load_oag_tools_bytes, OagToolsMount};
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};
    use rena_storage::{MemoryDataset, WriteTx};
    use std::collections::HashSet;

    struct StaticPrincipalAuth;

    impl AuthPolicy for StaticPrincipalAuth {
        fn verify(&self, _headers: &axum::http::HeaderMap) -> Result<(), String> {
            Ok(())
        }
        fn caller_profile(&self, _tenant: &str, user: &str) -> (AuthPrincipalKind, AuthMcpProfile) {
            if user == "author" {
                (AuthPrincipalKind::HumanAuthor, AuthMcpProfile::Author)
            } else {
                (AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent)
            }
        }
    }

    #[test]
    fn list_tools_for_caller_enforces_live_branch_and_perspective_safe_guard() {
        let mut datasets = HashMap::new();
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        let gn = NamedNode::new("urn:rena:world:w1:branch:main:meta");
        tx.insert(&Quad {
            g: Some(gn),
            s: Term::NamedNode(NamedNode::new("urn:ex:s")),
            p: NamedNode::new("urn:ex:p"),
            o: Term::Literal(Literal {
                lexical: "1".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
        datasets.insert("live".into(), ds);

        let doc = r#"PREFIX oag: <https://rena.dev/oag#>
<https://ex.dev/tool/Safe> a oag:DataTool ; oag:name "safe" ;
    oag:perspectiveSafe true ;
    oag:sparql "SELECT ?s WHERE { ?s ?p ?o }" ."#;
        let tools = load_oag_tools_bytes(doc.as_bytes(), "test").unwrap();
        let st = AppState::with_admin(
            datasets,
            Vec::new(),
            HashSet::new(),
            None,
            false,
            Some(Arc::new(StaticPrincipalAuth)),
        )
        .with_oag_tools(Some(Arc::new(OagToolsMount {
            tools: Arc::new(tools),
            action: None,
        })));
        let srv = RenaMcpServer {
            ds: "live".into(),
            st,
        };
        let agent = VerifiedUser {
            tenant: "default".into(),
            user: "bot".into(),
        };
        let err = srv.list_tools_for_caller(Some(&agent)).unwrap_err();
        assert_eq!(
            err.code,
            rmcp::model::ErrorCode(crate::oag_guard::MCP_FORBIDDEN_CODE)
        );
        assert!(err.message.contains("FORBIDDEN"));

        let author = VerifiedUser {
            tenant: "default".into(),
            user: "author".into(),
        };
        let ok = srv.list_tools_for_caller(Some(&author)).unwrap();
        assert_eq!(ok.tools.len(), 1);
    }
}
