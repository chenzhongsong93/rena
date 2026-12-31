//! 批 CC：P3 MCP/WebSocket 真实外部链 E2E。
//!
//! 与 `rena-fuseki/tests/int_bx_mcp_ws.rs` 的 InProc 行为锁分层：本文件
//! 只启动 `CARGO_BIN_EXE_rena` 独立正式二进制，测试进程仅经 TCP；
//! MCP 正向链使用 rmcp 官方客户端，WS 使用 tokio-tungstenite。

use futures_util::{SinkExt, StreamExt};
use rmcp::model::{CallToolRequestParams, ClientConfig, ErrorCode};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ServiceError, ServiceExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DS: &str = "cc-protocol";
const FRAME_MAGIC: u16 = 0x524E;
const FRAME_TYPE_REQUEST: u8 = 0x01;
const FRAME_TYPE_RESPONSE: u8 = 0x02;
const FRAME_TYPE_ERROR: u8 = 0x03;

const TOOLS_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Lookup>
    a oag:DataTool ;
    oag:name "lookup" ;
    oag:description "按标签查节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] ;
    oag:auditLevel oag:calls .

<https://ex.dev/tool/Expand>
    a oag:LogicTool ;
    oag:name "expand" ;
    oag:sparql "CONSTRUCT { ?n <https://ex.dev/ns/known> $src } WHERE { ?n <https://ex.dev/ns/label> $src }" ;
    oag:param [ oag:pname "src" ; oag:required true ] .
"#;

const SEED: &str = "<urn:cc:a> <https://ex.dev/ns/label> \"alpha\" .\n\
                    <urn:cc:a> <https://ex.dev/ns/next> <urn:cc:b> .\n\
                    <urn:cc:b> <https://ex.dev/ns/next> <urn:cc:c> .\n\
                    <urn:cc:c> <https://ex.dev/ns/label> \"charlie\" .\n";

fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    probe.local_addr().expect("local_addr").port()
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("HTTP client")
}

#[cfg(windows)]
fn process_started_marker(pid: u32) -> Option<String> {
    let script = format!(
        "$p=Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\"; \
         if ($null -ne $p) {{ \
         $p.CreationDate.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss.fffffffZ') }}"
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    let marker = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !marker.is_empty()).then_some(marker)
}

#[cfg(not(windows))]
fn process_started_marker(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(") ")?.1;
    fields
        .split_whitespace()
        .nth(19)
        .map(|ticks| format!("proc:{ticks}"))
}

fn register_gate_pid(child: &mut Child) -> Option<PathBuf> {
    let dir = std::env::var_os("RENA_E2E_RUN_DIR")
        .or_else(|| std::env::var_os("RENA_E2E_GATE_DIR"))
        .map(PathBuf::from)?;
    let result = (|| -> Result<PathBuf, String> {
        let run_id = std::env::var("RENA_E2E_RUN_ID")
            .map_err(|error| format!("RENA_E2E_RUN_ID must accompany run dir: {error}"))?;
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("create gate run directory: {error}"))?;
        let started_marker = process_started_marker(child.id())
            .ok_or_else(|| "capture rena process creation marker".to_string())?;
        let path = dir.join(format!("p3-mcp-ws-rena-{}.owner", child.id()));
        let temporary = dir.join(format!(".p3-mcp-ws-rena-{}.owner.tmp", child.id()));
        let record = format!(
            "schemaVersion=1\nrunId={run_id}\npid={}\nstartedMarker={started_marker}\ntype=rena\n",
            child.id()
        );
        std::fs::write(&temporary, record)
            .map_err(|error| format!("write gate owner record: {error}"))?;
        std::fs::rename(&temporary, &path)
            .map_err(|error| format!("publish gate owner record atomically: {error}"))?;
        Ok(path)
    })();
    match result {
        Ok(path) => Some(path),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("gate owner registration failed: {error}");
        }
    }
}

struct Server {
    child: Child,
    base: String,
    pid_file: Option<PathBuf>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = self.pid_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn start_server(args: &[String]) -> Server {
    ensure_no_proxy();
    let port = free_port();
    let mut full = vec![
        "serve".to_string(),
        "--port".to_string(),
        port.to_string(),
        "--storage".to_string(),
        "memory".to_string(),
        "--dataset-name".to_string(),
        DS.to_string(),
    ];
    full.extend(args.iter().cloned());
    let mut child = Command::new(env!("CARGO_BIN_EXE_rena"))
        .args(&full)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena");
    let pid_file = register_gate_pid(&mut child);
    let mut server = Server {
        child,
        base: format!("http://127.0.0.1:{port}"),
        pid_file,
    };
    let client = http_client();
    for _ in 0..150 {
        if server.child.try_wait().expect("探测 rena 子进程").is_some() {
            panic!("rena 正式子进程在就绪前退出（args={full:?}）");
        }
        if client
            .get(format!("{}/$/health", server.base))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("rena 正式子进程未在 15s 内就绪（args={full:?}）");
}

async fn mcp_client(base: &str) -> RunningService<RoleClient, ClientConfig> {
    let transport = StreamableHttpClientTransport::from_uri(format!("{base}/dataset/{DS}/mcp"));
    tokio::time::timeout(
        Duration::from_secs(10),
        ClientConfig::default().serve(transport),
    )
    .await
    .expect("rmcp initialize timeout")
    .expect("rmcp 官方客户端 initialize")
}

fn mcp_args(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().expect("arguments object").clone()
}

fn call_text(result: &rmcp::model::CallToolResult) -> &str {
    result.content[0]
        .as_text()
        .expect("text content")
        .text
        .as_str()
}

async fn mcp_initialize_raw(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/dataset/{DS}/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc":"2.0", "id":77, "method":"initialize",
            "params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"cc-raw","version":"1"}
            }
        }))
        .send()
        .await
        .expect("raw initialize");
    assert_eq!(response.status().as_u16(), 200, "raw initialize 200");
    response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .expect("Mcp-Session-Id")
        .to_string()
}

async fn mcp_discover(
    client: &reqwest::Client,
    base: &str,
    configure: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> reqwest::Response {
    let request = client
        .post(format!("{base}/dataset/{DS}/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "server/discover")
        .json(&json!({
            "jsonrpc":"2.0", "id":1, "method":"server/discover",
            "params":{"_meta":{
                "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientCapabilities":{}
            }}
        }));
    configure(request).send().await.expect("discover request")
}

async fn sparql_count(client: &reqwest::Client, base: &str, query: &str) -> u64 {
    let response = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(query.to_string())
        .send()
        .await
        .expect("SPARQL request");
    let code = response.status();
    let body: Value = response.json().await.expect("SPARQL JSON");
    assert_eq!(code.as_u16(), 200, "SPARQL 200: {body}");
    body["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .expect("n.value")
        .parse()
        .expect("u64")
}

fn ws_frame(frame_type: u8, txid: u64, payload: &Value) -> WsMessage {
    let payload = serde_json::to_vec(payload).expect("payload encode");
    let mut frame = Vec::with_capacity(15 + payload.len());
    frame.extend_from_slice(&FRAME_MAGIC.to_be_bytes());
    frame.push(frame_type);
    frame.extend_from_slice(&txid.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    WsMessage::Binary(frame.into())
}

fn parse_ws_frame(message: WsMessage) -> (u8, u64, Value) {
    let WsMessage::Binary(bytes) = message else {
        panic!("期望二进制帧，实得 {message:?}")
    };
    assert!(bytes.len() >= 15, "帧头完整");
    assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]), FRAME_MAGIC);
    let frame_type = bytes[2];
    let txid = u64::from_be_bytes([
        bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10],
    ]);
    let len = u32::from_be_bytes([bytes[11], bytes[12], bytes[13], bytes[14]]) as usize;
    assert_eq!(bytes.len() - 15, len, "payload len");
    let payload = serde_json::from_slice(&bytes[15..]).expect("payload JSON");
    (frame_type, txid, payload)
}

async fn ws_connect(
    base: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let url = format!(
        "ws://{}/dataset/{DS}/agent/stream",
        &base["http://".len()..]
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(url),
    )
    .await
    .expect("WS upgrade timeout")
    .expect("WS upgrade")
    .0
}

async fn ws_next(
    websocket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    what: &str,
) -> WsMessage {
    tokio::time::timeout(Duration::from_secs(5), websocket.next())
        .await
        .unwrap_or_else(|_| panic!("{what} timeout"))
        .unwrap_or_else(|| panic!("{what} stream ended"))
        .unwrap_or_else(|error| panic!("{what} WS error: {error}"))
}

// 覆盖:测试设计§4.4 E2E-025（正式 rena 子进程 + rmcp 官方 client +
// raw wire，MCP/OAG 同源、审计、session close、Host/auth/协议失败面）。
#[tokio::test]
#[ignore = "P3 真实外部链；由 make p3-e2e-gate 串行执行"]
async fn e2e_025_mcp_official_client_and_boundaries() {
    ensure_no_proxy();
    let temp = tempfile::tempdir().expect("tempdir");
    let tools = temp.path().join("tools.ttl");
    let seed = temp.path().join("seed.ttl");
    std::fs::write(&tools, TOOLS_DOC).expect("tools fixture");
    std::fs::write(&seed, SEED).expect("seed fixture");
    let server = start_server(&[
        "--oag-tools-file".into(),
        tools.display().to_string(),
        "--load".into(),
        seed.display().to_string(),
    ])
    .await;
    let http = http_client();

    let mcp = mcp_client(&server.base).await;
    let peer = mcp.peer_info().expect("peer info");
    assert_eq!(
        peer.server_info.as_ref().expect("server info").name,
        "rena-mcp"
    );
    let tools_list = mcp.list_tools(None).await.expect("tools/list");
    let names: HashSet<&str> = tools_list.tools.iter().map(|t| t.name.as_ref()).collect();
    let direct_list: Value = http
        .get(format!("{}/dataset/{DS}/oag/tools", server.base))
        .send()
        .await
        .expect("OAG tools list")
        .json()
        .await
        .expect("OAG tools JSON");
    let direct_names: HashSet<&str> = direct_list["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, direct_names, "MCP 与 OAG 公开发现端点必须同源");

    let result = mcp
        .call_tool(
            CallToolRequestParams::new("lookup").with_arguments(mcp_args(json!({"label":"alpha"}))),
        )
        .await
        .expect("tools/call lookup");
    assert_eq!(result.is_error, Some(false));
    let mcp_json: Value = serde_json::from_str(call_text(&result)).expect("MCP result JSON");
    let direct_json: Value = http
        .post(format!("{}/dataset/{DS}/oag/tools/lookup", server.base))
        .json(&json!({"params":{"label":"alpha"}}))
        .send()
        .await
        .expect("direct OAG call")
        .json()
        .await
        .expect("direct OAG JSON");
    assert_eq!(mcp_json, direct_json, "MCP 与 OAG 公开调用结果必须深度同源");
    assert_eq!(
        mcp_json["results"]["bindings"][0]["node"]["value"],
        "urn:cc:a"
    );
    let err = mcp
        .call_tool(CallToolRequestParams::new("no_such_tool"))
        .await
        .expect_err("未知工具必须拒绝");
    let ServiceError::McpError(err) = err else {
        panic!("期望 MCP error，实得 {err:?}")
    };
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    let err = mcp
        .call_tool(
            CallToolRequestParams::new("lookup").with_arguments(mcp_args(json!({"label":42}))),
        )
        .await
        .expect_err("非字符串 MCP 参数必须拒绝");
    let ServiceError::McpError(err) = err else {
        panic!("期望 MCP error，实得 {err:?}")
    };
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    let audit = sparql_count(
        &http,
        &server.base,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { ?c <https://rena.dev/oag#tool> \"lookup\" ; <https://rena.dev/oag#toolType> \"mcp\" } }",
    )
    .await;
    assert_eq!(audit, 1, "成功 MCP 调用审计唯一，协议级失败不入档");
    let missing = mcp
        .call_tool(CallToolRequestParams::new("lookup"))
        .await
        .expect("缺 required 参数属于工具失败，不是协议失败");
    assert_eq!(missing.is_error, Some(true));
    assert!(call_text(&missing).contains("参数解析失败"));
    tokio::time::timeout(Duration::from_secs(10), mcp.cancel())
        .await
        .expect("rmcp cancel timeout")
        .expect("rmcp client close");

    let raw_session = mcp_initialize_raw(&http, &server.base).await;
    let deleted = http
        .delete(format!("{}/dataset/{DS}/mcp", server.base))
        .header("Mcp-Session-Id", &raw_session)
        .header("MCP-Protocol-Version", "2025-11-25")
        .send()
        .await
        .expect("DELETE MCP session");
    assert_eq!(
        deleted.status().as_u16(),
        202,
        "DELETE session 必须 Accepted"
    );
    let expired = http
        .post(format!("{}/dataset/{DS}/mcp", server.base))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Session-Id", &raw_session)
        .header("MCP-Protocol-Version", "2025-11-25")
        .json(&json!({"jsonrpc":"2.0","id":78,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("old MCP session request");
    assert_eq!(expired.status().as_u16(), 404, "删除后旧 session 必须 404");

    let forbidden = mcp_discover(&http, &server.base, |r| r.header("Host", "evil.test")).await;
    assert_eq!(forbidden.status().as_u16(), 403, "default loopback-only");

    let missing_accept = http
        .post(format!("{}/dataset/{DS}/mcp", server.base))
        .header("Content-Type", "application/json")
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("missing accept");
    assert_eq!(missing_accept.status().as_u16(), 406);
    let bad_content = http
        .post(format!("{}/dataset/{DS}/mcp", server.base))
        .header("Content-Type", "text/plain")
        .header("Accept", "application/json, text/event-stream")
        .body("{}")
        .send()
        .await
        .expect("bad content type");
    assert_eq!(bad_content.status().as_u16(), 415);
    let bad_version = http
        .post(format!("{}/dataset/{DS}/mcp", server.base))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "1999-01-01")
        .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}))
        .send()
        .await
        .expect("bad protocol version");
    assert_eq!(bad_version.status().as_u16(), 400);

    let allow = start_server(&[
        "--oag-tools-file".into(),
        tools.display().to_string(),
        "--mcp-allowed-hosts".into(),
        "127.0.0.1,localhost,allowed.test".into(),
    ])
    .await;
    let allowed = mcp_discover(&http, &allow.base, |r| r.header("Host", "allowed.test")).await;
    assert_eq!(allowed.status().as_u16(), 200, "explicit Host allowlist");

    let auth = start_server(&[
        "--oag-tools-file".into(),
        tools.display().to_string(),
        "--auth".into(),
        "cc:secret".into(),
    ])
    .await;
    let unauthorized = mcp_discover(&http, &auth.base, |r| r).await;
    assert_eq!(unauthorized.status().as_u16(), 401);
    let authorized = mcp_discover(&http, &auth.base, |r| r.basic_auth("cc", Some("secret"))).await;
    assert_eq!(authorized.status().as_u16(), 200);
}

// 覆盖:测试设计§4.4 E2E-026（正式 rena 子进程 + 外部 WebSocket
// client，二进制协议/错误续航/关闭码/auth/p50<10ms）。
#[tokio::test]
#[ignore = "P3 真实外部链；由 make p3-e2e-gate 串行执行"]
async fn e2e_026_websocket_protocol_auth_and_latency() {
    ensure_no_proxy();
    let temp = tempfile::tempdir().expect("tempdir");
    let seed = temp.path().join("seed.ttl");
    std::fs::write(&seed, SEED).expect("seed fixture");
    let server = start_server(&["--load".into(), seed.display().to_string()]).await;

    let mut ws = ws_connect(&server.base).await;
    ws.send(ws_frame(FRAME_TYPE_REQUEST, 1, &json!({"op":"ping"})))
        .await
        .expect("send ping");
    let (kind, txid, payload) = parse_ws_frame(ws_next(&mut ws, "ping response").await);
    assert_eq!((kind, txid), (FRAME_TYPE_RESPONSE, 1));
    assert_eq!(payload["pong"], true);

    ws.send(ws_frame(FRAME_TYPE_REQUEST, 2, &json!({"op":"unknown"})))
        .await
        .expect("send unknown op");
    let (kind, txid, payload) = parse_ws_frame(ws_next(&mut ws, "payload error response").await);
    assert_eq!((kind, txid), (FRAME_TYPE_ERROR, 2));
    assert_eq!(payload["code"], "unknown_op");
    ws.send(ws_frame(FRAME_TYPE_REQUEST, 3, &json!({"op":"ping"})))
        .await
        .expect("ping after payload error");
    let (kind, txid, _) = parse_ws_frame(ws_next(&mut ws, "continued response").await);
    assert_eq!((kind, txid), (FRAME_TYPE_RESPONSE, 3), "payload 错不断链");

    let mut samples = Vec::with_capacity(50);
    for i in 0..50u64 {
        let started = Instant::now();
        ws.send(ws_frame(
            FRAME_TYPE_REQUEST,
            100 + i,
            &json!({"op":"neighborhood","seed":"urn:cc:a","depth":1,"limit":100}),
        ))
        .await
        .expect("send neighborhood");
        let (kind, txid, payload) = parse_ws_frame(ws_next(&mut ws, "neighborhood response").await);
        samples.push(started.elapsed());
        assert_eq!((kind, txid), (FRAME_TYPE_RESPONSE, 100 + i));
        let nodes: HashSet<&str> = payload["nodes"]
            .as_array()
            .expect("neighborhood nodes")
            .iter()
            .map(|node| node.as_str().expect("node term"))
            .collect();
        assert_eq!(
            nodes,
            HashSet::from(["<urn:cc:a>", "<urn:cc:b>", "\"alpha\""]),
            "depth=1 节点集合必须精确且不能越界到 c"
        );
        let edges = payload["edges"].as_array().expect("neighborhood edges");
        assert_eq!(edges.len(), 2, "depth=1 边集合必须精确");
        assert!(edges.contains(&json!([
            "<urn:cc:a>",
            "<https://ex.dev/ns/label>",
            "\"alpha\""
        ])));
        assert!(edges.contains(&json!([
            "<urn:cc:a>",
            "<https://ex.dev/ns/next>",
            "<urn:cc:b>"
        ])));
        assert_eq!(payload["truncated"], false);
    }
    samples.sort_unstable();
    let p50 = samples[(samples.len() - 1) / 2];
    println!(
        "E2E-026 release-binary WS 单跳 RTT p50={}µs",
        p50.as_micros()
    );
    assert!(p50 < Duration::from_millis(10), "p50={p50:?} 须 <10ms");
    ws.close(None).await.expect("close normal");

    let mut bad_magic = ws_connect(&server.base).await;
    let mut frame = match ws_frame(FRAME_TYPE_REQUEST, 9, &json!({"op":"ping"})) {
        WsMessage::Binary(v) => v.to_vec(),
        _ => unreachable!(),
    };
    frame[0] = 0;
    bad_magic
        .send(WsMessage::Binary(frame.into()))
        .await
        .expect("send bad magic");
    let (kind, _, payload) = parse_ws_frame(ws_next(&mut bad_magic, "bad-magic error").await);
    assert_eq!(kind, FRAME_TYPE_ERROR);
    assert_eq!(payload["code"], "protocol");
    let close = ws_next(&mut bad_magic, "bad-magic close").await;
    assert!(matches!(close, WsMessage::Close(Some(ref f)) if u16::from(f.code) == 1003));

    let mut text = ws_connect(&server.base).await;
    text.send(WsMessage::Text("not-binary".into()))
        .await
        .expect("send text");
    let (kind, _, payload) = parse_ws_frame(ws_next(&mut text, "text error").await);
    assert_eq!(kind, FRAME_TYPE_ERROR);
    assert!(payload["message"]
        .as_str()
        .is_some_and(|s| s.contains("binary frames only")));
    let close = ws_next(&mut text, "text close").await;
    assert!(matches!(close, WsMessage::Close(Some(ref f)) if u16::from(f.code) == 1003));

    let auth = start_server(&[
        "--load".into(),
        seed.display().to_string(),
        "--auth".into(),
        "cc:secret".into(),
    ])
    .await;
    let ws_url = format!(
        "ws://{}/dataset/{DS}/agent/stream",
        &auth.base["http://".len()..]
    );
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(ws_url.clone()),
    )
    .await
    .expect("无认证 upgrade timeout")
    .expect_err("无认证 upgrade 必须 401");
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status().as_u16() == 401)
    );

    let mut request = ws_url.into_client_request().expect("ws request");
    request.headers_mut().insert(
        "Authorization",
        "Basic Y2M6c2VjcmV0".parse().expect("auth header"),
    );
    let (mut authenticated, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .expect("有认证 WS upgrade timeout")
    .expect("有认证 WS upgrade");
    authenticated
        .send(ws_frame(FRAME_TYPE_REQUEST, 88, &json!({"op":"ping"})))
        .await
        .expect("authenticated ping");
    let (kind, txid, payload) =
        parse_ws_frame(ws_next(&mut authenticated, "authenticated response").await);
    assert_eq!((kind, txid), (FRAME_TYPE_RESPONSE, 88));
    assert_eq!(payload["pong"], true);
}
