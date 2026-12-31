//! 批 AP（ADR-AP2/AP3）：OAG tools 发现/调用端点。
//!
//! 设计圣经：`docs/research/深查/03-rena-GraphRAG后端设计.md` §4.6（工具
//! 注册表——`GET /{ds}/oag/tools` 返回 JSON 形态的同一数据）+ 论证 3
//! （三层机制：data = SPARQL 模板 / logic = Function / action = Action）+
//! §4.3/论证 4（审计 calls 档）。
//!
//! ## ADR-AP2 端点契约
//!
//! - `GET /dataset/{ds}/oag/tools`——发现端点：JSON 列表
//!   `{tools: [{name, type, description, auditLevel, params|functionIri|
//!   actionTypeIri+version}]}`（name 字典序；**LLM 工具选择面**——深查
//!   §4.6「封装端点返回 JSON 形态的同一数据」）。ActionTool 的 version
//!   从 action 注册表解析（定义漂移——注册表有定义但进程内 ActionType
//!   未注册——时略 version 字段，调用期二次检查拒，深查 §6.3-7 口径）；
//! - `POST /dataset/{ds}/oag/tools/{name}`——调用端点：body
//!   `{"params": {...}}`（与 action 端点同契约——`parse_params_body`
//!   单源复用，JSON→Term 映射同源防漂移）。分派：
//!   - **DataTool**：参数解析（required/default 合并）→ `$占位` 安全替换
//!     （rena-oag `render_data_tool_query`——词法化裁决详 tools.rs 模块
//!     注释）→ parse → `execute_query_with_config`（ExecConfig 与查询主
//!     路径同源——union 开关 + HNSW 注入）→ **sparql-results+json**
//!     （固定出口——工具调用面不做 Accept 协商，v2 简化写明）；
//!   - **LogicTool**（批 BX ADR-BX3）：`oag:sparql` 查询面 = 参数注入
//!     三道防线与 DataTool 单源（render_data_tool_query 同函数）→ 按
//!     形态分派——SELECT 同 DataTool 链 / CONSTRUCT → Turtle 文本 /
//!     ASK → boolean JSON；`oag:functionIri` 写面委托 → **400
//!     Unsupported**（文案指认 v3 与 oag:sparql 替代面；函数漂移 404——
//!     深查 §6.3-7 调用期二次检查）；
//!   - **ActionTool**：委托 `action_submit_impl`（批 AO 七阶段管线公共
//!     函数——同 handler 逻辑，任务书口径）；action 面未装配 → 404。
//! - 批 BX（ADR-BX1）：三层分派核心抽 `dispatch_tool_call` 公共函数——
//!   HTTP 调用端点与 MCP `tools/call` 同一分派路径单源消费（批 BX2 起
//!   MCP 侧 = mcp_rmcp.rs rmcp 适配器；结果信封差异在调用方：HTTP =
//!   Response / MCP = CallToolResult〔text 镜像 + structuredContent〕）。
//! - 未装配（无 --oag-tools-file）→ 404（零行为变化对照，INT-159）；
//!   bulk-insert 端点不受本挂载门控（批 AO 恒可用语义不变）。
//!
//! ## ADR-AP3 审计触发口径（台账落档）
//!
//! `calls` 档审计覆盖**已解析工具**（name 命中 + body 可解析）的调用，含
//! 成功与调用期失败（status = ok/Committed/NoOp/error）；未知工具名/body
//! 解析失败 = **请求级拒绝**（非调用）不审计。写入 = 调用完成后**独立小
//! 事务**（`write_tool_call_audit` 单源）；写入失败 → `tracing::warn` 不
//! 吞调用结果（查询结果优先于审计侧记录——与批 AN「审计同事务同滚」的
//! 语义差异详 rena-oag audit.rs 模块注释）。Off = 零写入。
//!
//! ## auth/ACL 档位
//!
//! `oag/tools` 全面（GET 发现 + POST 调用）→ **Read 档**（任务书口径——
//! agent 发现/调用面）：bulk-insert（直接写原语）独立 Write 档不受影响；
//! **ActionTool 写委托经 Read 面可达 = v2 已知边界**（静态路径分类无法
//! 按工具类型分档——写侧收紧归 v3 工具级 ACL，深查 01 v3 项「Action 级
//! 权限」在册，台账落档）。

use crate::action_http::{action_submit_impl, parse_params_body, user_term, ActionMount};
use crate::oag_guard::{check_oag_access, filter_tools_for_caller, forbidden_http_response};
use crate::routes::{build_exec_config, query_error_response};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_oag::audit::{write_tool_call_audit, AuditLevel, ToolCallAudit};
use rena_oag::tools::{
    render_data_tool_query, resolve_data_tool_params, OagToolKind, OagToolRegistry,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::serializer::RdfSerializer;
use rena_rdf::term::Quad;
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query_with_config, QueryResult};
use rena_sparql::parser::parse_query;
use rena_sparql::results::{to_ask_json, to_select_json};
use rena_storage::Dataset;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

/// W3C SPARQL Results JSON Content-Type（DataTool 固定出口——routes.rs 同串）
const SPARQL_RESULTS_JSON: &str = "application/sparql-results+json";

/// 参数绑定序列（rena-oag tools/audit 同构形态——type_complexity 收口别名）
pub type BoundParams = Vec<(String, rena_rdf::term::Term)>;

/// OAG tools 挂载面（批 AP ADR-AP2）：工具注册表 + action 挂载引用
///（LogicTool 函数查找 / ActionTool 委托目标——CLI 装配期经
/// `--actions-file` 同源注入；None = 未装配，Logic/Action 调用 404）
pub struct OagToolsMount {
    /// 三层工具注册表（--oag-tools-file 装载）
    pub tools: Arc<OagToolRegistry>,
    /// action 挂载面（--actions-file 装载；发现端点 version 解析 +
    /// Logic/Action 分派目标）
    pub action: Option<Arc<ActionMount>>,
}

/// 装载 OAG tools 文件（ADR-AP2）：Turtle 文件含三层工具定义 quads——
/// 编译期校验 fail-closed（缺 name/坏 SELECT/auditLevel 非法/类型互斥等，
/// 详 rena-oag tools.rs），任一失败 → Err 整体拒（CLI 启动期 fail-fast）。
pub fn load_oag_tools_file(path: &std::path::Path) -> Result<OagToolRegistry, String> {
    let data = std::fs::read(path)
        .map_err(|e| format!("--oag-tools-file 读取失败（{}）：{e}", path.display()))?;
    load_oag_tools_bytes(&data, &path.display().to_string())
}

/// 装载入口（字节面——CLI 读盘 / 测试内联双消费）
pub fn load_oag_tools_bytes(data: &[u8], src: &str) -> Result<OagToolRegistry, String> {
    let quads: Vec<Quad> = TurtleStarParser
        .parse(data)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("--oag-tools-file Turtle 解析失败（{src}）：{e}"))?;
    let registry = OagToolRegistry::new();
    registry
        .register_from_quads(&quads)
        .map_err(|e| format!("--oag-tools-file 工具注册失败（{src}）：{e}"))?;
    if registry.tools().is_empty() {
        return Err(format!(
            "--oag-tools-file 无工具声明（须含 `?t a oag:DataTool|oag:LogicTool|oag:ActionTool` 语句）：{src}"
        ));
    }
    Ok(registry)
}

/// JSON 错误响应（tools 面统一形态——{error, message}，action 面同款）
fn err_json(code: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    (code, Json(json!({ "error": kind, "message": msg.into() }))).into_response()
}

/// GET /dataset/{ds}/oag/tools——发现端点（ADR-AP2）：三层工具 JSON 列表
/// （name 字典序——注册表枚举面稳定序）。
pub async fn oag_tools_list<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let _ = dataset; // dataset 存在性判定先行（与 GSP/action 面错误优先级同序）
    let vu_ref = vu.as_ref().map(|e| &e.0);
    if let Err(msg) = check_oag_access(&st, &ds, vu_ref, None) {
        return Ok(forbidden_http_response(msg));
    }
    let Some(mount) = &st.oag_tools else {
        return Err((
            StatusCode::NOT_FOUND,
            "OAG tools 面未装配（--oag-tools-file）".into(),
        ));
    };
    let visible = match filter_tools_for_caller(&st, &ds, vu_ref, mount.tools.tools()) {
        Ok(list) => list,
        Err(msg) => return Ok(forbidden_http_response(msg)),
    };
    let mut tools: Vec<Value> = Vec::new();
    for tool in visible {
        let mut entry = json!({
            "name": tool.name,
            "type": tool.type_name(),
            "description": tool.description,
            "auditLevel": tool.audit_level.as_str(),
            "perspectiveSafe": tool.perspective_safe,
        });
        match &tool.kind {
            OagToolKind::Data { params, .. } => {
                let params: Vec<Value> = params
                    .iter()
                    .map(|p| {
                        json!({
                            "name": p.pname,
                            "ptype": p.ptype.as_ref().map(|t| t.0.clone()),
                            "required": p.required,
                            "default": p.default.as_ref().map(|d| d.lexical.clone()),
                        })
                    })
                    .collect();
                entry["params"] = Value::Array(params);
            }
            OagToolKind::Logic {
                function_iri,
                sparql,
                ..
            } => {
                // 批 BX（ADR-BX3）：查询面（oag:sparql）呈现 queryForm 元数据
                if let Some(f) = function_iri {
                    entry["functionIri"] = Value::String(f.0.clone());
                }
                if let Some(sp) = sparql {
                    let form = match rena_oag::tools::validate_query_form(sp) {
                        Ok(rena_sparql::ast::QueryForm::Select { .. }) => "select",
                        Ok(rena_sparql::ast::QueryForm::Construct { .. }) => "construct",
                        Ok(rena_sparql::ast::QueryForm::Ask) => "ask",
                        _ => "unknown",
                    };
                    entry["queryForm"] = json!(form);
                }
            }
            OagToolKind::Action { action_type_iri } => {
                entry["actionTypeIri"] = Value::String(action_type_iri.0.clone());
                // version 从 action 注册表解析（漂移——定义在注册表但进程内
                // 未注册——时略字段，调用期二次检查拒，ADR-AP2）
                if let Some(v) = mount
                    .action
                    .as_ref()
                    .and_then(|m| m.registry.action_type(&action_type_iri.0))
                {
                    entry["version"] = json!(v.version);
                }
            }
        }
        tools.push(entry);
    }
    Ok(Json(json!({ "tools": tools })).into_response())
}

/// 调用分派产物：响应 + 审计概要（status/receipt/params——ADR-AP3 触发
/// 口径：已解析工具的全部调用期结果均入审计）。批 BX（ADR-BX1）：分派
/// 核心抽公共函数后，本结构升 pub(crate)——MCP tools/call 信封（批 BX2
/// 起 = mcp_rmcp.rs rmcp 适配器）同一产物消费（body 文本经 to_bytes
/// 物化 + is_error 由 status 推导）。
pub struct Dispatch {
    pub resp: Response,
    pub status: String,
    pub receipt: Option<String>,
    pub params: BoundParams,
}

/// POST /dataset/{ds}/oag/tools/{name}——调用端点（ADR-BX2 分派 +
/// ADR-AP3 审计写入；批 BX ADR-BX1：分派核心委托 dispatch_tool_call）。
pub async fn oag_tool_call<D>(
    Path((ds, name)): Path<(String, String)>,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 请求级拒绝面（不审计——ADR-AP3 触发口径）：body 契约与 action 端点同源
    let params = parse_params_body(&body)?;
    let provided: Vec<(String, rena_rdf::term::Term)> = params
        .iter()
        .map(|(n, t)| (n.to_string(), t.clone()))
        .collect();
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let vu_ref = vu.as_ref().map(|e| &e.0);
        if let Err(msg) = check_oag_access(&st, &ds, vu_ref, None) {
            return Ok(forbidden_http_response(msg));
        }
        let Some(mount) = &st.oag_tools else {
            return Err((
                StatusCode::NOT_FOUND,
                "OAG tools 面未装配（--oag-tools-file）".into(),
            ));
        };
        let Some(tool) = mount.tools.tool(&name) else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("未知 OAG 工具: {name}（GET /dataset/{ds}/oag/tools 列出已注册工具）"),
            ));
        };
        if let Err(msg) = check_oag_access(&st, &ds, vu_ref, Some(&tool)) {
            return Ok(forbidden_http_response(msg));
        }
        let start = Instant::now();
        let out = dispatch_tool_call(&st, &ds, &dataset, mount, &tool, &provided, &vu, &body);
        write_tool_call_audit_maybe(
            dataset.as_ref(),
            &tool,
            tool.type_name(),
            &out,
            &vu,
            start.elapsed(),
        );
        Ok(out.resp)
    })
    .await
}

/// 三层分派核心（批 BX ADR-BX1——HTTP 调用端点与 MCP tools/call 单源）：
/// DataTool SELECT / LogicTool 三形态查询面 / LogicTool functionIri 400 /
/// ActionTool 委托 action 管线；产物 = 响应 + 审计概要（调用方各自落审计
/// ——HTTP 侧 tool_type = tool.type_name()，MCP 侧 = "mcp"）。
#[allow(clippy::too_many_arguments)] // 信封参数集与批 AP 调用端点同构——单源分派所需
pub fn dispatch_tool_call<D>(
    st: &AppState<D>,
    ds: &str,
    dataset: &Arc<D>,
    mount: &OagToolsMount,
    tool: &rena_oag::tools::OagTool,
    provided: &[(String, rena_rdf::term::Term)],
    vu: &Option<axum::Extension<crate::auth::VerifiedUser>>,
    raw_body: &[u8],
) -> Dispatch
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    match &tool.kind {
        // —— DataTool：参数绑定 → 安全替换 → 执行 → sparql-results+json ——
        OagToolKind::Data { sparql, .. } => {
            match run_query_tool(st, ds, dataset, tool, provided, sparql) {
                Ok((resp, bound)) => Dispatch {
                    resp,
                    status: "ok".into(),
                    receipt: None,
                    params: bound,
                },
                Err(resp) => Dispatch {
                    resp: *resp,
                    status: "error".into(),
                    receipt: None,
                    params: provided.to_vec(),
                },
            }
        }
        // —— LogicTool（批 BX ADR-BX3）：oag:sparql 查询面三形态（与
        //    DataTool 同一 run_query_tool 单源——参数注入三道防线复用）；
        //    oag:functionIri 写面委托维持 400（文案指认 v3；函数漂移 404——
        //    深查 §6.3-7 调用期二次检查）——
        OagToolKind::Logic {
            function_iri,
            sparql,
            ..
        } => {
            if let Some(sparql) = sparql {
                match run_query_tool(st, ds, dataset, tool, provided, sparql) {
                    Ok((resp, bound)) => Dispatch {
                        resp,
                        status: "ok".into(),
                        receipt: None,
                        params: bound,
                    },
                    Err(resp) => Dispatch {
                        resp: *resp,
                        status: "error".into(),
                        receipt: None,
                        params: provided.to_vec(),
                    },
                }
            } else {
                let function_iri = function_iri
                    .as_ref()
                    .expect("Logic 恰一声明——sparql None 则 function_iri Some（编译期保证）");
                let registered = mount
                    .action
                    .as_ref()
                    .and_then(|m| m.registry.function(&function_iri.0))
                    .is_some();
                let resp = if registered {
                    err_json(
                        StatusCode::BAD_REQUEST,
                        "unsupported",
                        "logic tool function delegation is planned for v3; declare oag:sparql \
                         for query-side logic tools（写面委托归 v3：ActionFunction trait 为\
                         写管线编辑集生成器 generate → EditSet，无查询面返回值 API）",
                    )
                } else if mount.action.is_none() {
                    err_json(
                        StatusCode::NOT_FOUND,
                        "unknown_function",
                        format!(
                            "函数 {} 不可达（action 面未装配——LogicTool 需 --actions-file 注入函数注册，或改声明 oag:sparql 查询面）",
                            function_iri.0
                        ),
                    )
                } else {
                    err_json(
                        StatusCode::NOT_FOUND,
                        "unknown_function",
                        format!(
                            "函数 {} 未在进程内注册（定义漂移——深查 §6.3-7 对账口径；或改声明 oag:sparql 查询面）",
                            function_iri.0
                        ),
                    )
                };
                Dispatch {
                    resp,
                    status: "error".into(),
                    receipt: None,
                    params: provided.to_vec(),
                }
            }
        }
        // —— ActionTool：委托 action 管线（批 AO handler 公共函数）——
        OagToolKind::Action { action_type_iri } => match mount.action.as_ref() {
            Some(action_mount) => {
                match action_submit_impl(
                    st,
                    ds,
                    dataset,
                    action_mount,
                    action_type_iri,
                    vu,
                    raw_body,
                ) {
                    Ok((resp, outcome)) => Dispatch {
                        resp,
                        status: outcome.status.to_string(),
                        receipt: outcome.exec_id,
                        params: provided.to_vec(),
                    },
                    // 请求级契约错误（body 已预解析通过——不可达防御）
                    Err((code, msg)) => Dispatch {
                        resp: err_json(code, "bad_request", msg),
                        status: "error".into(),
                        receipt: None,
                        params: provided.to_vec(),
                    },
                }
            }
            None => Dispatch {
                resp: err_json(
                    StatusCode::NOT_FOUND,
                    "unknown_action_type",
                    format!(
                        "ActionTool {} 需 action 面装配（--actions-file）",
                        action_type_iri.0
                    ),
                ),
                status: "error".into(),
                receipt: None,
                params: provided.to_vec(),
            },
        },
    }
}

/// 调用审计写入（calls 档——ADR-AP3 触发口径；写入失败 warn 不吞调用结果；
/// 批 BX：tool_type 参数化——HTTP 调用端点 = tool.type_name()、MCP = "mcp"）
pub fn write_tool_call_audit_maybe<D: Dataset>(
    dataset: &D,
    tool: &rena_oag::tools::OagTool,
    tool_type: &'static str,
    out: &Dispatch,
    vu: &Option<axum::Extension<crate::auth::VerifiedUser>>,
    elapsed: std::time::Duration,
) {
    if tool.audit_level == AuditLevel::Calls {
        let audit = ToolCallAudit {
            tool: tool.name.clone(),
            tool_type,
            params: out.params.clone(),
            tenant: dataset.tenant(),
            agent: user_term(vu),
            status: out.status.clone(),
            duration_ms: elapsed.as_millis(),
            receipt: out.receipt.clone(),
        };
        // 写入失败不吞调用结果（查询结果优先——ADR-AP3 语义差异，warn 可观测）
        if let Err(e) = write_tool_call_audit(dataset, &audit) {
            tracing::warn!("OAG tool 审计写入失败（tool={}）：{e}", tool.name);
        }
    }
}

/// 查询型工具执行（批 BX ADR-BX3 泛化 run_data_tool——DataTool SELECT 与
/// LogicTool oag:sparql 三形态同一执行链单源；错误统一转 JSON 响应以入审计
/// 路径；Err 装箱 = clippy result_large_err〔Response ≥128B〕）。
/// - SELECT：变量序非 `*` 投影原序 / `*` 从 pattern 收集（routes.rs 同口径）
///   → sparql-results+json（pretty）；
/// - CONSTRUCT：execute → **Turtle 文本**（批 AF 序列化器）；
/// - ASK：execute → `{boolean}` sparql-results+json。
///
/// 批 BS（ADR-BS3）：D 加 Send + Sync——build_exec_config 的 custom_fn
/// 注入（EcFnResolver trait 对象 upcast）要求
fn run_query_tool<D>(
    st: &AppState<D>,
    ds: &str,
    dataset: &Arc<D>,
    tool: &rena_oag::tools::OagTool,
    provided: &[(String, rena_rdf::term::Term)],
    sparql: &str,
) -> Result<(Response, BoundParams), Box<Response>>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 参数解析（required/default 合并——rena-oag 单源；DataTool 与查询面
    // LogicTool 同一合并语义，ADR-BX3）
    let bound = resolve_data_tool_params(tool, provided).map_err(|e| {
        err_json(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("参数解析失败: {e}"),
        )
    })?;
    // $占位安全替换（词法化裁决——rena-oag tools.rs 单源）
    let query = render_data_tool_query(sparql, &bound).map_err(|e| {
        err_json(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("模板渲染失败: {e}"),
        )
    })?;
    // 替换后整体再 parse（占位符落非 term 位 → 解析失败 400 fail-closed）
    let q = parse_query(&query).map_err(|e| {
        err_json(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("渲染后查询解析失败: {e}"),
        )
    })?;
    let alg = algebra::translate(&q).map_err(|e| {
        let (code, msg) = query_error_response(e);
        err_json(code, "bad_request", msg)
    })?;
    // 执行配置与查询主路径同源；固定 dataset Arc，管理删除不改变在飞工具查询。
    let query_state = st.for_query(ds, Arc::clone(dataset));
    let cfg = build_exec_config(&query_state, ds);
    match execute_query_with_config(dataset.as_ref(), &alg, &cfg) {
        Ok(QueryResult::Select(rows)) => {
            // 变量序：非 `*` 投影原序；`*` 从 pattern 收集（routes.rs 同口径——
            // 禁从结果行反推，空结果集零行即零变量信息）
            let vars = q.select_projection_vars().ok_or_else(|| {
                Box::new(err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "select form must yield projection vars",
                ))
            })?;
            let body =
                serde_json::to_string_pretty(&to_select_json(&vars, &rows)).map_err(|e| {
                    err_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("sparql-results 序列化失败: {e}"),
                    )
                })?;
            Ok((
                ([(header::CONTENT_TYPE, SPARQL_RESULTS_JSON)], body).into_response(),
                bound,
            ))
        }
        Ok(QueryResult::Ask(b)) => {
            let body = serde_json::to_string_pretty(&to_ask_json(b)).map_err(|e| {
                err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    format!("sparql-results 序列化失败: {e}"),
                )
            })?;
            Ok((
                ([(header::CONTENT_TYPE, SPARQL_RESULTS_JSON)], body).into_response(),
                bound,
            ))
        }
        Ok(QueryResult::Construct(quads)) => {
            // 批 BX（ADR-BX3）：LogicTool CONSTRUCT → Turtle 文本（批 AF
            // 序列化器——CONSTRUCT 恒默认图，命名图拒绝面不可达）
            let mut buf: Vec<u8> = Vec::new();
            rena_rdf::serializer::turtle::TurtleSerializer
                .serialize(&mut quads.iter().cloned(), &mut buf)
                .map_err(|e| {
                    err_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("Turtle 序列化失败: {e}"),
                    )
                })?;
            let body = String::from_utf8(buf).map_err(|e| {
                err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    format!("Turtle 序列化非 UTF-8: {e}"),
                )
            })?;
            Ok((
                ([(header::CONTENT_TYPE, "text/turtle")], body).into_response(),
                bound,
            ))
        }
        // Describe 形态编译期已拒（validate_query_form）——防御性映射 500
        Ok(_) => Err(Box::new(err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "query form must yield Select/Ask/Construct result",
        ))),
        Err(e) => {
            let (code, msg) = query_error_response(e);
            Err(Box::new(err_json(code, "bad_request", msg)))
        }
    }
}
