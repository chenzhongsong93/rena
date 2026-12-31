//! 批 BX2（MCP 端点 rmcp 3.2.0 官方 SDK 重做，ADR-BX2-1~6）+ 批 BX WS
//! streaming HTTP 行为锁。
//!
//! - INT-220：rmcp 官方 client（StreamableHttpClientTransport，reqwest
//!   形态）全链——initialize 握手 peer_info 钉版（rena-mcp/协商版本/
//!   instructions）；tools/list 与 GET /oag/tools 同源 name 集相等 +
//!   inputSchema 最小映射钉版；tools/call DataTool 与直连
//!   /oag/tools/{name} 深度相等（structuredContent 承载 + content 文本
//!   镜像）；wire 级手搓 JSON-RPC 锚（server/discover 单 JSON 200 +
//!   initialize SSE + Mcp-Session-Id）防「SDK 双侧同错」盲区。
//! - INT-221：LogicTool 三形态查询面经 MCP 通道复验（CONSTRUCT/ASK/
//!   SELECT 恰一声明消费面）+ functionIri-only 明确错误文案。
//! - INT-222：失败面——未知工具/非字符串参数〔-32602〕、未装配
//!   registry（list 空表 + call〔-32002〕）、未知 dataset 404、非法
//!   MCP-Protocol-Version 头 400、工具执行失败 isError=true；三锁各挂
//!   审计 toolType="mcp" 断言。
//! - INT-223：LogicTool 查询面直连 HTTP 侧（MCP 通道面归 INT-221——批
//!   BX 原 INT-223 MCP 信封段迁出，直连段逐字保留）。
//! - INT-224~225：WS 面批 BX 原文一行不动。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test int_bx_mcp_ws`——common::spawn 内建守卫
//! （rmcp client 内置 reqwest 同受此守卫）。
//!
//! WS 客户端 = tokio-tungstenite（axum ws feature 传递依赖同版 0.29——
//! 防双版本）；无 auth 配置时 upgrade 直连（auth 层缺席零拦截）。

mod common;

use common::spawn;
use futures_util::{SinkExt, StreamExt};
use rena_action::function::{FunctionCx, Params};
use rena_action::{ActionError, ActionFunction, EditSet};
use rena_fuseki::oag_tools_http::{load_oag_tools_bytes, OagToolsMount};
use rena_storage::MemoryDataset;
// 批 BX2：rmcp 官方 client（dev 特性 client + transport-streamable-http-
// client-reqwest——内置 reqwest 0.13 与本仓 reqwest 0.12 双版本共存，dev-only）
use rmcp::model::{CallToolRequestParams, ClientConfig, ErrorCode};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ServiceError, ServiceExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DS: &str = "bx";
const OAG: &str = "https://rena.dev/oag#";
const OAG_AUDIT_G: &str = "urn:rena:oag:audit";

/// 帧协议常量（spec ADR-BX2 钉版——与服务端 ws_http.rs 同值测试侧复刻）
const FRAME_MAGIC: u16 = 0x524E;
const FRAME_TYPE_REQUEST: u8 = 0x01;
const FRAME_TYPE_RESPONSE: u8 = 0x02;
const FRAME_TYPE_ERROR: u8 = 0x03;

/// 测试工具面：DataTool + LogicTool 三形态（CONSTRUCT/ASK/SELECT）+
/// functionIri-only LogicTool（写面委托 v3 维持 400 面）
const TOOLS_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Lookup>
    a oag:DataTool ;
    oag:name "lookup" ;
    oag:description "按标签查节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .

<https://ex.dev/tool/Expand>
    a oag:LogicTool ;
    oag:name "expand" ;
    oag:description "单跳邻域展开" ;
    oag:sparql "CONSTRUCT { ?n <https://ex.dev/ns/known> $src } WHERE { ?n <https://ex.dev/ns/label> $src }" ;
    oag:param [ oag:pname "src" ; oag:required true ] .

<https://ex.dev/tool/AskAny>
    a oag:LogicTool ;
    oag:name "ask_any" ;
    oag:sparql "ASK { ?s <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .

<https://ex.dev/tool/SelectNodes>
    a oag:LogicTool ;
    oag:name "select_nodes" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .

<https://ex.dev/tool/ScoreFn>
    a oag:LogicTool ;
    oag:name "score_fn" ;
    oag:functionIri <https://ex.dev/fn/score> .
"#;

/// 播种数据（默认图）：a --label--> "alpha"、a --next--> b、b --next--> c、
/// c --label--> "charlie"
const SEED_TURTLE: &str = "<urn:bx:a> <https://ex.dev/ns/label> \"alpha\" .\n\
                           <urn:bx:a> <https://ex.dev/ns/next> <urn:bx:b> .\n\
                           <urn:bx:b> <https://ex.dev/ns/next> <urn:bx:c> .\n\
                           <urn:bx:c> <https://ex.dev/ns/label> \"charlie\" .";

/// 装配（oag tools 挂载可选——INT-221 未装配 -32002 对照）
fn bx_app(mount_tools: bool) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    );
    let st = if mount_tools {
        let reg = load_oag_tools_bytes(TOOLS_DOC.as_bytes(), "bx-tools").expect("tools 装载");
        st.with_oag_tools(Some(Arc::new(OagToolsMount {
            tools: Arc::new(reg),
            action: None,
        })))
    } else {
        st
    };
    rena_fuseki::routes::router(st)
}

/// 评分函数（INT-223 functionIri 400 面目标——generate 不被调用，仅注册面）
struct ScoreFn;

impl ActionFunction for ScoreFn {
    fn iri(&self) -> &str {
        "https://ex.dev/fn/score"
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Ok(EditSet::new())
    }
}

/// ActionType 定义（action 挂载面最小装载——INT-223 依赖 action 注册表在场）
const ACTIONS_DOC: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>

<https://ex.dev/action/Noop>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape
    ] ;
    rena:updateTemplate "INSERT { } WHERE {}" .
"#;

/// action + tools 双挂载装配（INT-223 functionIri 已注册函数 → 400 面对照）
fn bx_app_with_action() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let action_mount = Arc::new(
        rena_fuseki::action_http::load_actions_bytes(ACTIONS_DOC.as_bytes(), "bx-actions")
            .expect("actions 装载"),
    );
    action_mount.registry.register_function(Arc::new(ScoreFn));
    let tools = load_oag_tools_bytes(TOOLS_DOC.as_bytes(), "bx-tools").expect("tools 装载");
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    )
    .with_actions(Some(action_mount.clone()))
    .with_oag_tools(Some(Arc::new(OagToolsMount {
        tools: Arc::new(tools),
        action: Some(action_mount),
    })));
    rena_fuseki::routes::router(st)
}

/// MCP POST 便捷（wire 锚专用——Accept 双 mime 齐备〔rmcp SDK 406 硬条款〕，
/// 状态/头/体三元返回；SSE/纯文本体 JSON 解析落空 → Value::Null，需原文走
/// mcp_post_raw）
async fn mcp_post(
    client: &reqwest::Client,
    url: &str,
    body: Value,
    extra_headers: &[(&str, &str)],
) -> (u16, reqwest::header::HeaderMap, Value) {
    let (status, headers, text) = mcp_post_raw(client, url, body, extra_headers).await;
    let v = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, headers, v)
}

/// MCP POST 原文出口（initialize SSE 帧 / 400 纯文本错误面 / 404 文案锚）
async fn mcp_post_raw(
    client: &reqwest::Client,
    url: &str,
    body: Value,
    extra_headers: &[(&str, &str)],
) -> (u16, reqwest::header::HeaderMap, String) {
    let mut req = client
        .post(url.to_string())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(body.to_string());
    for (k, v) in extra_headers {
        req = req.header(k.to_string(), v.to_string());
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let text = resp.text().await.unwrap();
    (status, headers, text)
}

/// rmcp 官方 client 装配（批 BX2 ADR-BX2-6-7）：StreamableHttpClientTransport
/// from_uri（内置 reqwest——NO_PROXY 内建守卫同生效）→ ClientInfo::default()
/// .serve 全链 initialize 握手；返回 RunningService（Deref Peer——
/// list_tools/call_tool/peer_info 直挂）
async fn mcp_client(base: &str) -> RunningService<RoleClient, ClientConfig> {
    let transport = StreamableHttpClientTransport::from_uri(format!("{base}/dataset/{DS}/mcp"));
    ClientConfig::default()
        .serve(transport)
        .await
        .expect("MCP initialize 握手")
}

/// arguments JSON → rmcp JsonObject（CallToolRequestParams::with_arguments 入口形态）
fn mcp_args(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().expect("arguments object").clone()
}

/// tools/call 结果 content[0] 文本取出（rena 侧单文本块钉版面——ADR-BX2-4）
fn call_text(result: &rmcp::model::CallToolResult) -> &str {
    assert_eq!(result.content.len(), 1, "单 content 块：{result:?}");
    result.content[0]
        .as_text()
        .expect("text content")
        .text
        .as_str()
}

/// 播种默认图（GSP POST——外部写通道）
async fn seed(client: &reqwest::Client, base: &str) {
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("Content-Type", "text/turtle")
        .body(SEED_TURTLE.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "播种失败");
}

/// 直连 /oag/tools/{name} 调用（INT-222 对照面）
async fn call_tool_direct(client: &reqwest::Client, base: &str, name: &str, body: &str) -> Value {
    let resp = client
        .post(format!("{base}/dataset/{DS}/oag/tools/{name}"))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    serde_json::from_str(&text)
        .unwrap_or_else(|_| panic!("直连调用非 JSON（status={status}）：{text}"))
}

/// 直连 /oag/tools/{name} 调用（原文出口——CONSTRUCT text/turtle 对照面）
async fn call_tool_direct_text(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    body: &str,
) -> String {
    let resp = client
        .post(format!("{base}/dataset/{DS}/oag/tools/{name}"))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "直连 CONSTRUCT 调用 200");
    resp.text().await.unwrap()
}

/// SELECT COUNT 标量
async fn sparql_count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let j: Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("查询响应非 JSON：{text}"));
    assert_eq!(status, 200, "COUNT 查询非 200：{sparql}\n{j}");
    j["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("COUNT 响应缺 n.value：{j}"))
        .parse()
        .unwrap()
}

/// 开 agent 会话 → sessionId（INT-224 HTTP context 对照面）
async fn open_session(client: &reqwest::Client, base: &str) -> String {
    let resp = client
        .post(format!("{base}/dataset/{DS}/agent/sessions"))
        .header("Content-Type", "application/json")
        .body(json!({ "agentId": "bx-agent" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 201, "会话开启 201");
    let j: Value = resp.json().await.unwrap();
    j["sessionId"].as_str().expect("sessionId").to_string()
}

// ---------------------------------------------------------------------------
// WS 客户端帧工具（与服务端帧协议同构——测试侧复刻编解码）
// ---------------------------------------------------------------------------

fn ws_frame(frame_type: u8, txid: u64, payload: &[u8]) -> WsMessage {
    let mut v = Vec::with_capacity(15 + payload.len());
    v.extend_from_slice(&FRAME_MAGIC.to_be_bytes());
    v.push(frame_type);
    v.extend_from_slice(&txid.to_be_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    WsMessage::Binary(v.into())
}

/// 解一帧（type, txid, payload JSON）——协议断言内联
fn parse_ws_frame(msg: &WsMessage) -> (u8, u64, Value) {
    let WsMessage::Binary(b) = msg else {
        panic!("期望二进制帧，实得 {msg:?}")
    };
    assert!(b.len() >= 15, "帧截断：{b:?}");
    assert_eq!(
        u16::from_be_bytes([b[0], b[1]]),
        FRAME_MAGIC,
        "帧 magic 合法"
    );
    let t = b[2];
    let txid = u64::from_be_bytes([b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10]]);
    let len = u32::from_be_bytes([b[11], b[12], b[13], b[14]]) as usize;
    assert_eq!(b.len() - 15, len, "帧长度一致");
    let payload = serde_json::from_slice(&b[15..]).unwrap_or(Value::Null);
    (t, txid, payload)
}

/// WS 连接（ws:// 换头 + split 收发半部）
async fn ws_connect(
    base: &str,
) -> (
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        WsMessage,
    >,
    futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) {
    let url = format!(
        "ws://{}/dataset/{DS}/agent/stream",
        &base["http://".len()..]
    );
    let (ws, _resp) = tokio_tungstenite::connect_async(url)
        .await
        .expect("WS 连接升级");
    ws.split()
}

// ---------------------------------------------------------------------------
// INT-220：rmcp 官方 client 全链（握手/list/call 同源深度相等）+ wire 锚
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX2 段 INT-220（initialize peer_info 钉版〔rena-mcp /
// 协商版本 / instructions〕+ tools/list 与 GET /oag/tools name 集相等 +
// inputSchema 最小映射钉版 + tools/call DataTool 与直连深度相等
// 〔structuredContent 承载 + content 文本镜像〕+ wire 级手搓 JSON-RPC 锚
// 〔server/discover 单 JSON 200 + initialize SSE + Mcp-Session-Id〕+ 审计
// toolType="mcp"）
#[tokio::test]
async fn int220_mcp_client_full_chain_and_wire_anchors() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;
    let url = format!("{base}/dataset/{DS}/mcp");

    // —— rmcp 官方 client：initialize 握手（SDK 内部完成）peer_info 钉版 ——
    let mcp = mcp_client(&base).await;
    let info = mcp.peer_info().expect("initialize 后 peer_info 在场");
    let server_info = info.server_info.as_ref().expect("serverInfo 在场");
    assert_eq!(server_info.name, "rena-mcp", "serverInfo.name");
    assert!(!server_info.version.is_empty(), "serverInfo.version 呈现");
    assert_eq!(
        info.protocol_version.as_str(),
        "2025-11-25",
        "协商版本 = client LATEST（server KNOWN_VERSIONS 内回声）：{info:?}"
    );
    assert!(
        info.instructions
            .as_deref()
            .unwrap_or("")
            .contains("dataset=bx"),
        "instructions 呈现 dataset 绑定：{info:?}"
    );

    // —— tools/list 与 GET /oag/tools 同源（name 集相等）——
    let listed = mcp.list_tools(None).await.expect("tools/list");
    let http_list: Value = client
        .get(format!("{base}/dataset/{DS}/oag/tools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mcp_names: HashSet<&str> = listed.tools.iter().map(|t| t.name.as_ref()).collect();
    let http_names: HashSet<&str> = http_list["tools"]
        .as_array()
        .expect("tools 数组")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        mcp_names, http_names,
        "MCP tools/list 与 HTTP 发现端点同源：{http_list}"
    );
    // inputSchema 最小映射钉版（批 BX 口径继承——ADR-BX2-2）
    let lookup_tool = listed
        .tools
        .iter()
        .find(|t| t.name == "lookup")
        .expect("lookup 在列");
    assert_eq!(
        lookup_tool.description.as_deref(),
        Some("按标签查节点"),
        "description 呈现"
    );
    let schema = Value::Object((*lookup_tool.input_schema).clone());
    assert_eq!(schema["type"], json!("object"), "schema 类型：{schema}");
    assert_eq!(
        schema["properties"]["label"]["type"],
        json!("string"),
        "属性映射：{schema}"
    );
    assert_eq!(
        schema["required"],
        json!(["label"]),
        "required 钉版：{schema}"
    );
    // functionIri 工具（无参数）→ 空 properties + 空 required
    let score_fn_tool = listed
        .tools
        .iter()
        .find(|t| t.name == "score_fn")
        .expect("score_fn 在列");
    let schema = Value::Object((*score_fn_tool.input_schema).clone());
    assert_eq!(
        schema["properties"],
        json!({}),
        "functionIri 工具空参数 schema：{schema}"
    );
    assert_eq!(schema["required"], json!([]), "空 required：{schema}");

    // —— tools/call DataTool：MCP 信封结果与直连 /oag/tools/{name} 深度相等 ——
    let direct = call_tool_direct(
        &client,
        &base,
        "lookup",
        r#"{"params": {"label": "alpha"}}"#,
    )
    .await;
    let result = mcp
        .call_tool(
            CallToolRequestParams::new("lookup")
                .with_arguments(mcp_args(json!({ "label": "alpha" }))),
        )
        .await
        .expect("tools/call lookup");
    assert_eq!(result.is_error, Some(false), "成功非 isError：{result:?}");
    let structured = result
        .structured_content
        .as_ref()
        .expect("JSON object 体升 structuredContent 承载");
    assert_eq!(
        structured, &direct,
        "structuredContent 与直连 JSON 深度相等"
    );
    let text_json: Value =
        serde_json::from_str(call_text(&result)).expect("content 文本镜像为结果 JSON");
    assert_eq!(text_json, direct, "content 文本镜像与直连 JSON 深度相等");
    assert_eq!(
        text_json["results"]["bindings"][0]["node"]["value"], "urn:bx:a",
        "查询结果内容：{text_json}"
    );

    // —— wire 锚①：server/discover 手搓 JSON-RPC（SDK 双侧同错盲区防线——
    // json_response:true → 单 JSON 响应；2026-07-28 发现生命周期要求
    // params._meta 双键〔protocolVersion + clientCapabilities〕+
    // MCP-Protocol-Version 头与 _meta 一致 + SEP-2243 Mcp-Method 头与
    // body method 一致，SDK 源码实证）——
    let (code, _, j) = mcp_post(
        &client,
        &url,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": { "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {} } } }),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "server/discover"),
        ],
    )
    .await;
    assert_eq!(code, 200, "discover 200：{j}");
    assert_eq!(j["jsonrpc"], "2.0", "JSON-RPC 信封：{j}");
    assert_eq!(j["id"], 1, "id 回显：{j}");
    let versions = j["result"]["supportedVersions"]
        .as_array()
        .expect("supportedVersions 数组");
    assert!(
        versions.iter().any(|v| v == "2025-11-25"),
        "supportedVersions 含协商版（SDK KNOWN_VERSIONS 全知面）：{j}"
    );
    assert!(
        j["result"]["capabilities"]["tools"].is_object(),
        "capabilities.tools 呈现：{j}"
    );

    // —— wire 锚②：initialize 手搓（SDK legacy 会话路径钉版——恒 SSE 响应
    // + Mcp-Session-Id 头〔uuid 形态，批 BX 手搓 mcp- 前缀面作废〕）——
    let (code, headers, text) = mcp_post_raw(
        &client,
        &url,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize",
                "params": { "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": { "name": "wire-anchor", "version": "0" } } }),
        &[],
    )
    .await;
    assert_eq!(code, 200, "initialize 200：{text}");
    assert!(
        headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.is_empty()),
        "Mcp-Session-Id 头下发"
    );
    let ct = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.starts_with("text/event-stream"),
        "initialize 恒 SSE 响应（legacy 会话路径）：{ct}"
    );
    assert!(
        text.contains("\"protocolVersion\":\"2025-11-25\""),
        "SSE 帧内 protocolVersion 回声：{text}"
    );
    assert!(
        text.contains("\"rena-mcp\""),
        "SSE 帧内 serverInfo.name：{text}"
    );

    // —— 审计：tool=lookup 且 toolType="mcp" 恰 1 条（本锁仅一次 MCP 成功
    // 调用）；HTTP 信封 toolType="data" 独立成条（信封来源可区分）——
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ \
             ?c <{OAG}tool> \"lookup\" ; <{OAG}toolType> \"mcp\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "mcp 档审计恰 1 条（实际 {n}）");
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ \
             ?c <{OAG}tool> \"lookup\" ; <{OAG}toolType> \"data\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "直连审计 toolType=data 恰 1 条");
}

// ---------------------------------------------------------------------------
// INT-221：LogicTool 三形态查询面经 MCP 通道（CONSTRUCT/ASK/SELECT）+
// functionIri-only 明确错误（批 BX 原 INT-223 MCP 信封段归口本锁）
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX2 段 INT-221（CONSTRUCT 模板 → content 文本 Turtle 含
// 期望三元组 + structuredContent None〔非 JSON object 体〕+ 直连原文对照；
// ASK → structuredContent {boolean} true/false；SELECT 与同模板 DataTool
// 直连结果深度相等；functionIri-only 已注册函数 → isError=true 文案指认
// v3 委托 + oag:sparql 替代；审计 toolType="mcp"）
#[tokio::test]
async fn int221_mcp_logic_tool_query_face() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;
    let mcp = mcp_client(&base).await;

    // CONSTRUCT → Turtle 文本（MCP v1 参数面 = 字符串→简单字面量：按标签展开）
    let result = mcp
        .call_tool(
            CallToolRequestParams::new("expand")
                .with_arguments(mcp_args(json!({ "src": "alpha" }))),
        )
        .await
        .expect("tools/call expand");
    assert_eq!(result.is_error, Some(false), "CONSTRUCT 成功：{result:?}");
    let turtle = call_text(&result);
    assert!(
        turtle.contains("<urn:bx:a> <https://ex.dev/ns/known> \"alpha\""),
        "Turtle 文本含期望三元组：{turtle}"
    );
    assert!(
        result.structured_content.is_none(),
        "非 JSON object 体 structuredContent=None（文本镜像唯一载体）：{result:?}"
    );
    // 直连端点同结果（两入口同路径——CONSTRUCT 出口 text/turtle 原文对照）
    let direct =
        call_tool_direct_text(&client, &base, "expand", r#"{"params": {"src": "alpha"}}"#).await;
    assert_eq!(
        direct, turtle,
        "MCP 信封与直连 LogicTool CONSTRUCT 同 Turtle 文本"
    );

    // ASK → structuredContent {boolean}（命中 true / 未命中 false）
    let result = mcp
        .call_tool(
            CallToolRequestParams::new("ask_any")
                .with_arguments(mcp_args(json!({ "label": "alpha" }))),
        )
        .await
        .expect("tools/call ask_any");
    assert_eq!(result.is_error, Some(false), "ASK 成功：{result:?}");
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .expect("ASK structuredContent")["boolean"],
        json!(true),
        "命中 boolean=true：{result:?}"
    );
    let result = mcp
        .call_tool(
            CallToolRequestParams::new("ask_any")
                .with_arguments(mcp_args(json!({ "label": "omega" }))),
        )
        .await
        .expect("tools/call ask_any 未命中");
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .expect("ASK structuredContent")["boolean"],
        json!(false),
        "未命中 boolean=false：{result:?}"
    );

    // SELECT 等价 DataTool 形态（同模板 logic 工具 MCP 结果 = data 工具直连结果）
    let data_result = call_tool_direct(
        &client,
        &base,
        "lookup",
        r#"{"params": {"label": "alpha"}}"#,
    )
    .await;
    let result = mcp
        .call_tool(
            CallToolRequestParams::new("select_nodes")
                .with_arguments(mcp_args(json!({ "label": "alpha" }))),
        )
        .await
        .expect("tools/call select_nodes");
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .expect("SELECT structuredContent"),
        &data_result,
        "LogicTool SELECT（MCP 面）输出与同模板 DataTool（直连面）全等——同一执行链"
    );

    // functionIri-only（函数已注册）：MCP 信封 isError=true——文案指认 v3
    // 写面委托 + oag:sparql 查询面替代（与直连 400 同文案源）
    let base_fn = spawn(bx_app_with_action()).await;
    let mcp_fn = mcp_client(&base_fn).await;
    let result = mcp_fn
        .call_tool(CallToolRequestParams::new("score_fn"))
        .await
        .expect("tools/call score_fn 协议级成功");
    assert_eq!(
        result.is_error,
        Some(true),
        "functionIri 委托 isError：{result:?}"
    );
    let text = call_text(&result);
    assert!(
        text.contains("planned for v3") || text.contains("oag:sparql"),
        "文案指认 v3 委托与 oag:sparql 替代面：{text}"
    );

    // 审计：tool=expand 且 toolType="mcp" ≥ 1（LogicTool 查询面调用入档）
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ \
             ?c <{OAG}tool> \"expand\" ; <{OAG}toolType> \"mcp\" }} }}"
        ),
    )
    .await;
    assert!(n >= 1, "mcp 档审计 ≥1 条（实际 {n}）");
}

// ---------------------------------------------------------------------------
// INT-222：失败面（-32602 / -32002 / 404 / 400 / isError）+ 审计
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX2 段 INT-222（未知工具 → ServiceError::McpError
// -32602；非字符串参数值 → -32602；未装配 registry → list_tools 空表 +
// call_tool -32002〔ADR-BX2-2 两态区分〕；未知 dataset → 404 精确文案；
// 非法 MCP-Protocol-Version 头 → SDK 400 纯文本；工具执行失败 →
// isError=true 非协议 error；审计 toolType="mcp" 执行失败形态）
#[tokio::test]
async fn int222_mcp_failure_faces() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;
    let url = format!("{base}/dataset/{DS}/mcp");
    let mcp = mcp_client(&base).await;

    // 未知工具 → -32602（invalid_params 族）
    let err = mcp
        .call_tool(CallToolRequestParams::new("no_such_tool"))
        .await
        .expect_err("未知工具协议级拒绝");
    let ServiceError::McpError(err) = err else {
        panic!("期望 McpError，实得 {err:?}")
    };
    assert_eq!(
        err.code,
        ErrorCode::INVALID_PARAMS,
        "未知工具 -32602：{err}"
    );
    assert!(err.message.contains("未知工具"), "错误文案：{err}");

    // 非字符串参数值 → -32602（v1 MCP 信封参数面）
    let err = mcp
        .call_tool(
            CallToolRequestParams::new("lookup").with_arguments(mcp_args(json!({ "label": 42 }))),
        )
        .await
        .expect_err("非字符串参数值协议级拒绝");
    let ServiceError::McpError(err) = err else {
        panic!("期望 McpError，实得 {err:?}")
    };
    assert_eq!(
        err.code,
        ErrorCode::INVALID_PARAMS,
        "非字符串参数值 -32602：{err}"
    );

    // 工具执行失败（required 参数缺失）→ isError=true（契约级失败非协议
    // error——批 BX「isError 工具失败」语义逐字保持）
    let result = mcp
        .call_tool(CallToolRequestParams::new("lookup"))
        .await
        .expect("执行失败仍协议级成功");
    assert_eq!(result.is_error, Some(true), "执行失败 isError：{result:?}");
    assert!(
        call_text(&result).contains("参数解析失败"),
        "错误文本呈现：{result:?}"
    );

    // 未装配 registry：list_tools 空表 + call_tool -32002（ADR-BX2-2——
    // 「无工具」与「面禁用」两个运维状态分面呈现）
    let base2 = spawn(bx_app(false)).await;
    let mcp2 = mcp_client(&base2).await;
    let listed = mcp2.list_tools(None).await.expect("未装配 list_tools");
    assert!(listed.tools.is_empty(), "未装配 → 空表：{listed:?}");
    let err = mcp2
        .call_tool(CallToolRequestParams::new("lookup"))
        .await
        .expect_err("未装配 call 协议级拒绝");
    let ServiceError::McpError(err) = err else {
        panic!("期望 McpError，实得 {err:?}")
    };
    assert_eq!(
        err.code,
        ErrorCode::RESOURCE_NOT_FOUND,
        "未装配 -32002（恰同批 BX 码位）：{err}"
    );
    assert_eq!(
        err.message, "oag tools not configured",
        "错误文案钉版：{err}"
    );

    // 未知 dataset → 404 精确文案（路由 handler 先行判定，不建服务）
    let (code, _, text) = mcp_post_raw(
        &client,
        &format!("{base}/dataset/no-such/mcp"),
        json!({ "jsonrpc": "2.0", "id": 9, "method": "server/discover", "params": {} }),
        &[],
    )
    .await;
    assert_eq!(code, 404, "未知 dataset 404");
    assert_eq!(text, "dataset not found: no-such", "404 文案精确：{text}");

    // 非法 MCP-Protocol-Version 头 → SDK 400 纯文本（KNOWN_VERSIONS
    // 〔2024-11-05 ~ 2026-07-28 五版〕外拒；tools/list 体——无 per-request
    // _meta 版本时头校验 allow_unknown=false 生效）
    let (code, _, text) = mcp_post_raw(
        &client,
        &url,
        json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {} }),
        &[("MCP-Protocol-Version", "1999-01-01")],
    )
    .await;
    assert_eq!(code, 400, "非法版本头 400：{text}");
    assert!(
        text.contains("Unsupported MCP-Protocol-Version"),
        "SDK 版本拒绝文案：{text}"
    );

    // initialize 体携带未知协议版本 → MCP 向后兼容协商锚（**非**失败面——
    // 实测钉版：SDK 按「服务端回最近互持版本」语义应答 200 +
    // protocolVersion=LATEST(2025-11-25)；批 BX2 任务书「SDK
    // UnsupportedProtocolVersion 错误面」已由上行「非法版本头 400」锁
    // 覆盖——版本头校验 = 硬拒，握手体内版本 = 协商回落，两语义分层钉版）
    let (code, _, text) = mcp_post_raw(
        &client,
        &url,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "initialize",
            "params": {
                "protocolVersion": "9999-01-01",
                "capabilities": {},
                "clientInfo": {"name": "wire-anchor", "version": "0.0.0"}
            }
        }),
        &[],
    )
    .await;
    assert_eq!(code, 200, "协商回落应答 200：{text}");
    assert!(
        text.contains("\"protocolVersion\":\"2025-11-25\""),
        "回落到 SDK LATEST 版本：{text}"
    );

    // 审计：tool=lookup 且 toolType="mcp" 执行失败 ≥1 条（已解析工具的
    // 调用期失败入档；协议级拒绝〔未知工具/坏参数〕不入——ADR-AP3 触发口径）
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ \
             ?c <{OAG}tool> \"lookup\" ; <{OAG}toolType> \"mcp\" ; \
             <{OAG}callStatus> \"error\" }} }}"
        ),
    )
    .await;
    assert!(n >= 1, "mcp 档执行失败审计 ≥1 条（实际 {n}）");
}

// ---------------------------------------------------------------------------
// INT-223：LogicTool 查询面直连 HTTP 侧（批 BX2 适配：MCP 信封段归口
// INT-221——rmcp SDK 双 mime/会话面下原 mcp_post 裸 JSON-RPC 段不可直放；
// 直连段逐字保留）
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX 段 INT-223 直连面（CONSTRUCT 模板 → Turtle 文本含
// 期望三元组；ASK → boolean；SELECT 等价 DataTool 形态；functionIri-only
// 维持 400 文案更新；无 action 面 404 漂移检查；双声明/零声明注册拒绝）
#[tokio::test]
async fn int223_logic_tool_query_face() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;

    // CONSTRUCT → Turtle 文本（直连面——参数面 = 字符串→简单字面量：按标签展开）
    let direct =
        call_tool_direct_text(&client, &base, "expand", r#"{"params": {"src": "alpha"}}"#).await;
    assert!(
        direct.contains("<urn:bx:a> <https://ex.dev/ns/known> \"alpha\""),
        "Turtle 文本含期望三元组：{direct}"
    );

    // ASK → {boolean}（命中 true / 未命中 false——直连面）
    let j = call_tool_direct(
        &client,
        &base,
        "ask_any",
        r#"{"params": {"label": "alpha"}}"#,
    )
    .await;
    assert_eq!(j["boolean"], true, "命中 boolean=true：{j}");
    let j = call_tool_direct(
        &client,
        &base,
        "ask_any",
        r#"{"params": {"label": "omega"}}"#,
    )
    .await;
    assert_eq!(j["boolean"], false, "未命中 boolean=false：{j}");

    // SELECT 等价 DataTool 形态（同模板 logic 工具结果 = data 工具结果）
    let data_result = call_tool_direct(
        &client,
        &base,
        "lookup",
        r#"{"params": {"label": "alpha"}}"#,
    )
    .await;
    let logic_result = call_tool_direct(
        &client,
        &base,
        "select_nodes",
        r#"{"params": {"label": "alpha"}}"#,
    )
    .await;
    assert_eq!(
        logic_result, data_result,
        "LogicTool SELECT 输出与同模板 DataTool 全等（同一执行链）"
    );

    // functionIri-only（函数已注册）：直连 400 文案更新——指认 v3 写面委托
    // + oag:sparql 查询面替代
    let base_fn = spawn(bx_app_with_action()).await;
    let resp = client
        .post(format!("{base_fn}/dataset/{DS}/oag/tools/score_fn"))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        400,
        "functionIri 已注册函数 400 限化"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "unsupported", "错误类别：{body}");
    let msg = body["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("planned for v3") && msg.contains("oag:sparql"),
        "文案指认 v3 委托与 oag:sparql 替代面：{body}"
    );
    // 无 action 面形态：漂移 404（直连）——文案指认 --actions-file 或 oag:sparql
    let resp = client
        .post(format!("{base}/dataset/{DS}/oag/tools/score_fn"))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        404,
        "无 action 面 404（漂移检查先行）"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "unknown_function", "错误类别：{body}");

    // 双声明 / 零声明 → 注册拒绝（fail-closed 装载即拒）
    let dual = format!(
        "{TOOLS_DOC}\n<https://ex.dev/tool/Expand> \
         oag:functionIri <https://ex.dev/fn/expand> ."
    );
    let err = load_oag_tools_bytes(dual.as_bytes(), "dual").expect_err("双声明拒绝");
    assert!(err.contains("双声明"), "指认双声明：{err}");
    let zero = "PREFIX oag: <https://rena.dev/oag#>\n\
                <https://ex.dev/tool/Bare> a oag:LogicTool ; oag:name \"bare\" .";
    let err = load_oag_tools_bytes(zero.as_bytes(), "zero").expect_err("零声明拒绝");
    assert!(err.contains("零声明"), "指认零声明：{err}");
}

// ---------------------------------------------------------------------------
// INT-224：WS 流（ping/neighborhood≡context/文本帧/坏 magic/超界可续）
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX 段 INT-224（upgrade → ping/pong roundtrip txid 回显；
// neighborhood 单跳与 HTTP context 端点逐字段相等〔同 seed/depth——BFS 单源
// 行为锁〕；文本帧拒 Error+Close 1003；坏 magic 拒；depth 超界 Error 帧不
// close 可续）
#[tokio::test]
async fn int224_ws_stream_protocol() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;
    let sid = open_session(&client, &base).await;

    // —— ping/pong roundtrip（txid 回显）——
    let (mut sink, mut stream) = ws_connect(&base).await;
    sink.send(ws_frame(FRAME_TYPE_REQUEST, 7, br#"{"op":"ping"}"#))
        .await
        .unwrap();
    let msg = stream.next().await.unwrap().expect("pong 帧");
    let (t, txid, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_RESPONSE, "Response 帧：{payload}");
    assert_eq!(txid, 7, "txid 原样回：{payload}");
    assert_eq!(payload["pong"], true, "pong=true：{payload}");
    assert!(
        payload["serverTimeMs"].as_u64().is_some(),
        "serverTimeMs 呈现：{payload}"
    );

    // —— neighborhood ≡ HTTP context（同 seed/depth/limit——单源 BFS 行为锁）——
    let (code, http_ctx) = {
        let resp = client
            .get(format!(
                "{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:bx:a&depth=1&limit=100"
            ))
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.json::<Value>().await.unwrap())
    };
    assert_eq!(code, 200, "HTTP context 200：{http_ctx}");
    sink.send(ws_frame(
        FRAME_TYPE_REQUEST,
        11,
        br#"{"op":"neighborhood","seed":"urn:bx:a","depth":1,"limit":100}"#,
    ))
    .await
    .unwrap();
    let msg = stream.next().await.unwrap().expect("neighborhood 帧");
    let (t, txid, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_RESPONSE);
    assert_eq!(txid, 11, "txid 回显：{payload}");
    assert_eq!(
        payload["nodes"], http_ctx["nodes"],
        "nodes 逐字段相等（BFS 单源）：{payload} vs {http_ctx}"
    );
    assert_eq!(
        payload["edges"], http_ctx["edges"],
        "edges 逐字段相等：{payload} vs {http_ctx}"
    );
    assert_eq!(
        payload["truncated"], http_ctx["truncated"],
        "truncated 相等"
    );
    assert!(
        payload["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == &json!("<urn:bx:b>")),
        "单跳邻域含 urn:bx:b：{payload}"
    );

    // —— depth 超界 → Error 帧不 close（可续请求）——
    sink.send(ws_frame(
        FRAME_TYPE_REQUEST,
        12,
        br#"{"op":"neighborhood","seed":"urn:bx:a","depth":4}"#,
    ))
    .await
    .unwrap();
    let msg = stream.next().await.unwrap().expect("Error 帧");
    let (t, txid, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_ERROR, "Error 帧：{payload}");
    assert_eq!(txid, 12, "Error txid 回显");
    assert_eq!(payload["code"], "invalid_params", "超界 code：{payload}");
    // 可续：后续 ping 仍得 Response
    sink.send(ws_frame(FRAME_TYPE_REQUEST, 13, br#"{"op":"ping"}"#))
        .await
        .unwrap();
    let msg = stream.next().await.unwrap().expect("连接未关闭");
    let (t, _, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_RESPONSE, "超界后可续：{payload}");

    // —— 未知 op → Error 帧不 close ——
    sink.send(ws_frame(FRAME_TYPE_REQUEST, 14, br#"{"op":"bogus"}"#))
        .await
        .unwrap();
    let msg = stream.next().await.unwrap().expect("Error 帧");
    let (t, _, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_ERROR);
    assert_eq!(payload["code"], "unknown_op", "未知 op：{payload}");

    // —— 坏 magic → Error 帧 + close(1003) ——
    let mut bad = Vec::new();
    bad.extend_from_slice(&[0x00, 0x42, FRAME_TYPE_REQUEST]);
    bad.extend_from_slice(&14u64.to_be_bytes());
    bad.extend_from_slice(&0u32.to_be_bytes());
    sink.send(WsMessage::Binary(bad.into())).await.unwrap();
    let msg = stream.next().await.unwrap().expect("Error 帧");
    let (t, _, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_ERROR, "坏 magic Error：{payload}");
    assert_eq!(payload["code"], "protocol", "协议级 code：{payload}");
    let msg = stream.next().await.unwrap().expect("Close 帧");
    match msg {
        WsMessage::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 1003, "close code 1003");
        }
        other => panic!("期望 Close(1003)，实得 {other:?}"),
    }
    drop((sink, stream));

    // —— 文本帧 → Error + Close(1003) ——
    let (mut sink, mut stream) = ws_connect(&base).await;
    sink.send(WsMessage::Text(r#"{"op":"ping"}"#.into()))
        .await
        .unwrap();
    let msg = stream.next().await.unwrap().expect("Error 帧");
    let (t, _, payload) = parse_ws_frame(&msg);
    assert_eq!(t, FRAME_TYPE_ERROR, "文本帧 Error：{payload}");
    assert_eq!(
        payload["message"], "binary frames only",
        "文案钉版：{payload}"
    );
    let msg = stream.next().await.unwrap().expect("Close 帧");
    match msg {
        WsMessage::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 1003, "close 1003"),
        other => panic!("期望 Close(1003)，实得 {other:?}"),
    }

    // —— 未知 dataset：upgrade 前 404（connect 层 HTTP 状态）——
    let url = format!(
        "ws://{}/dataset/no-such/agent/stream",
        &base["http://".len()..]
    );
    let err = tokio_tungstenite::connect_async(url)
        .await
        .expect_err("未知 dataset 拒");
    assert!(
        err.to_string().contains("404"),
        "upgrade 前 404（实得 {err}）"
    );
}

// ---------------------------------------------------------------------------
// INT-225：WS p50 延迟锚（warm 连接 50 次单跳邻域）
// ---------------------------------------------------------------------------

// 覆盖：测试设计批 BX 段 INT-225（warm 连接 50 次单跳 neighborhood，send→recv
// 全程计时 p50 实测 println 报告〔真值口径 <10ms 由报告判读〕+ 断言 <50ms
// 环境宽松上限）
#[tokio::test]
async fn int225_ws_p50_latency_anchor() {
    let base = spawn(bx_app(true)).await;
    let client = reqwest::Client::new();
    seed(&client, &base).await;
    let (mut sink, mut stream) = ws_connect(&base).await;
    // warm：首轮触发代码路径/JIT 化（不计入样本）
    sink.send(ws_frame(
        FRAME_TYPE_REQUEST,
        0,
        br#"{"op":"neighborhood","seed":"urn:bx:a","depth":1,"limit":100}"#,
    ))
    .await
    .unwrap();
    let _ = stream.next().await.unwrap().expect("warm 响应");

    let mut samples_us: Vec<u128> = Vec::with_capacity(50);
    for i in 1..=50u64 {
        let start = Instant::now();
        sink.send(ws_frame(
            FRAME_TYPE_REQUEST,
            i,
            br#"{"op":"neighborhood","seed":"urn:bx:a","depth":1,"limit":100}"#,
        ))
        .await
        .unwrap();
        let msg = stream.next().await.unwrap().expect("响应帧");
        let elapsed = start.elapsed().as_micros();
        let (t, txid, _) = parse_ws_frame(&msg);
        assert_eq!(t, FRAME_TYPE_RESPONSE, "样本 {i} 为 Response");
        assert_eq!(txid, i, "样本 {i} txid 回显");
        samples_us.push(elapsed);
    }
    samples_us.sort();
    let p50 = samples_us[25];
    println!(
        "INT-225 WS 单跳邻域延迟（loopback warm，send→recv）：p50 = {p50} µs / \
         min = {} µs / max = {} µs（真值口径 <10ms 由本报告判读；e2e 断言 <50ms）",
        samples_us[0], samples_us[49]
    );
    assert!(p50 < 50_000, "p50 环境宽松上限 50ms（实测 {p50} µs）");
}
