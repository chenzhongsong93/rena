//! 批 CC：P3 Agent HTTP 真实端到端验收（E2E-023/024）。
//!
//! 服务端只由 `CARGO_BIN_EXE_rena` 正式二进制的独立 disk 子进程承载；
//! 驱动只经 TCP/HTTP 公开端点访问。测试均为 release gate 的 ignored 用例，
//! 按测试设计要求使用 `--test-threads=1` 串行运行。

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Once;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const DS: &str = "cc";
const AGENT: &str = "https://rena.dev/agent#";
const OAG: &str = "https://rena.dev/oag#";
const SEMANTIC_GRAPH: &str = "urn:rena:agent:cc:semantic";
const TEMPORAL_GRAPH: &str = "urn:rena:agent:cc:temporal";
const AGENT_AUDIT_GRAPH: &str = "urn:rena:agent:cc:audit";
const OAG_AUDIT_GRAPH: &str = "urn:rena:oag:audit";

const PROMOTE_TURTLE: &str = "<urn:cc:subject> <urn:cc:knows> <urn:cc:one> .\n\
                                      <urn:cc:subject> <urn:cc:knows> <urn:cc:two> .\n\
                                      <urn:cc:subject> <urn:cc:name> \"batch-cc\" .";

fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("动态端口探针绑定");
    listener.local_addr().expect("动态端口探针地址").port()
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

fn register_gate_pid(child: &mut Child, prefix: &str) -> Option<PathBuf> {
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
        let path = dir.join(format!("{prefix}-{}.owner", child.id()));
        let temporary = dir.join(format!(".{prefix}-{}.owner.tmp", child.id()));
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

struct ServeProcess {
    child: Option<Child>,
    port: u16,
    pid_file: Option<PathBuf>,
}

impl ServeProcess {
    async fn spawn(dir: &Path, extra_args: &[String]) -> Self {
        ensure_no_proxy();
        let port = free_port();
        let mut args = vec![
            "serve".to_string(),
            "--storage".to_string(),
            "disk".to_string(),
            "--dir".to_string(),
            dir.to_str().expect("disk tempdir UTF-8").to_string(),
            "--dataset-name".to_string(),
            DS.to_string(),
            "--port".to_string(),
            port.to_string(),
        ];
        args.extend(extra_args.iter().cloned());
        let mut child = Command::new(env!("CARGO_BIN_EXE_rena"))
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动正式 rena disk 子进程");
        let pid_file = register_gate_pid(&mut child, "p3-agent-rena");
        let mut process = Self {
            child: Some(child),
            port,
            pid_file,
        };
        let client = http_client();
        for _ in 0..200 {
            if process
                .child
                .as_mut()
                .expect("子进程句柄")
                .try_wait()
                .expect("探测子进程状态")
                .is_some()
            {
                panic!("rena serve 在就绪前退出（args={args:?}）");
            }
            if client
                .get(format!("{}/$/health", process.base()))
                .send()
                .await
                .is_ok_and(|response| response.status() == StatusCode::OK)
            {
                return process;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("rena serve 未在 10 秒内就绪（args={args:?}）");
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = self.pid_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("HTTP client")
}

async fn response_json(response: reqwest::Response) -> (StatusCode, Value, String) {
    let status = response.status();
    let text = response.text().await.expect("读取 HTTP 响应体");
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, text)
}

async fn post_json(
    client: &reqwest::Client,
    url: String,
    body: Value,
) -> (StatusCode, Value, String) {
    response_json(
        client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("POST JSON"),
    )
    .await
}

async fn get_json(client: &reqwest::Client, url: String) -> (StatusCode, Value, String) {
    response_json(client.get(url).send().await.expect("GET JSON")).await
}

async fn open_session(client: &reqwest::Client, base: &str, agent_id: &str) -> Value {
    let (status, value, text) = post_json(
        client,
        format!("{base}/dataset/{DS}/agent/sessions"),
        json!({ "agentId": agent_id }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "开启会话失败：{text}");
    value
}

async fn gsp_post(client: &reqwest::Client, base: &str, turtle: &str) {
    let response = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .expect("GSP POST");
    let status = response.status();
    let text = response.text().await.expect("读取 GSP 响应");
    assert!(status.is_success(), "GSP POST 失败（{status}）：{text}");
}

async fn context(client: &reqwest::Client, base: &str, session_id: &str, seed: &str) -> Value {
    let (status, value, text) = get_json(
        client,
        format!(
            "{base}/dataset/{DS}/agent/memory/context?sessionId={session_id}&seed={seed}&depth=1&limit=100"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "context 失败：{text}");
    value
}

async fn committed_version(client: &reqwest::Client, base: &str) -> u64 {
    let (status, value, text) = get_json(client, format!("{base}/dataset/{DS}/version")).await;
    assert_eq!(status, StatusCode::OK, "version 失败：{text}");
    value["committedVersion"]
        .as_u64()
        .unwrap_or_else(|| panic!("响应缺 committedVersion：{value}"))
}

async fn sparql_count(client: &reqwest::Client, base: &str, query: &str) -> u64 {
    let response = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(query.to_string())
        .send()
        .await
        .expect("SPARQL COUNT");
    let (status, value, text) = response_json(response).await;
    assert_eq!(status, StatusCode::OK, "SPARQL COUNT 失败：{text}");
    value["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("COUNT 响应缺 n.value：{value}"))
        .parse()
        .expect("COUNT 数值")
}

fn contains_node(value: &Value, node: &str) -> bool {
    value["nodes"]
        .as_array()
        .expect("context.nodes 数组")
        .iter()
        .any(|item| item == node)
}

fn ws_request(txid: u64, payload: &Value) -> WsMessage {
    let payload = serde_json::to_vec(payload).expect("WS payload");
    let mut frame = Vec::with_capacity(15 + payload.len());
    frame.extend_from_slice(&0x524Eu16.to_be_bytes());
    frame.push(0x01);
    frame.extend_from_slice(&txid.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    WsMessage::Binary(frame.into())
}

fn ws_payload(message: WsMessage) -> Value {
    let WsMessage::Binary(bytes) = message else {
        panic!("期望 WS 二进制帧：{message:?}")
    };
    assert!(bytes.len() >= 15, "WS 帧头完整");
    assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]), 0x524E);
    assert_eq!(bytes[2], 0x02, "须为 Response 帧");
    let len = u32::from_be_bytes([bytes[11], bytes[12], bytes[13], bytes[14]]) as usize;
    assert_eq!(bytes.len() - 15, len);
    serde_json::from_slice(&bytes[15..]).expect("WS payload JSON")
}

fn normalize_context(value: &Value) -> (Vec<String>, Vec<String>, bool) {
    let mut nodes: Vec<String> = value["nodes"]
        .as_array()
        .expect("nodes array")
        .iter()
        .map(Value::to_string)
        .collect();
    nodes.sort();
    let mut edges: Vec<String> = value["edges"]
        .as_array()
        .expect("edges array")
        .iter()
        .map(Value::to_string)
        .collect();
    edges.sort();
    (
        nodes,
        edges,
        value["truncated"].as_bool().expect("truncated bool"),
    )
}

async fn websocket_context(base: &str, seed: &str) -> Value {
    let url = format!(
        "ws://{}/dataset/{DS}/agent/stream",
        &base["http://".len()..]
    );
    let (mut websocket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("WS upgrade");
    websocket
        .send(ws_request(
            23,
            &json!({"op":"neighborhood","seed":seed,"depth":1,"limit":100}),
        ))
        .await
        .expect("WS request");
    let message = tokio::time::timeout(Duration::from_secs(5), websocket.next())
        .await
        .expect("WS response timeout")
        .expect("WS response")
        .expect("WS frame");
    ws_payload(message)
}

fn run_fail_fast(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rena"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 fail-fast 探针");
    for _ in 0..100 {
        if child.try_wait().expect("探测 fail-fast 子进程").is_some() {
            return child.wait_with_output().expect("读取 fail-fast 输出");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let output = child.wait_with_output().expect("回收超时探针");
    panic!(
        "非法配置 5s 内未 fail-fast：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// 覆盖：测试设计 §4.4 E2E-023（正式 disk 子进程：session open/get/context/
// refresh/close；钉扎视图；kill/restart 后 resume 的 drift=null 与精确 drift）。
#[tokio::test(flavor = "current_thread")]
#[ignore = "L3 release 子进程 gate；须 --ignored --test-threads=1"]
async fn e2e023_agent_session_context_and_restart_resume() {
    let dir = tempfile::tempdir().expect("disk tempdir");
    let client = http_client();
    let mut server = ServeProcess::spawn(dir.path(), &[]).await;
    let base = server.base();

    gsp_post(
        &client,
        &base,
        "<urn:cc:before> <urn:cc:edge> <urn:cc:visible> .",
    )
    .await;
    let opened = open_session(&client, &base, "session-agent").await;
    let session_id = opened["sessionId"].as_str().expect("sessionId").to_string();
    let recorded = opened["snapshotVersion"].as_u64().expect("snapshotVersion");

    let (status, meta, text) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{session_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET session 失败：{text}");
    assert_eq!(meta["agentId"], "session-agent");
    assert_eq!(meta["dataset"], DS);
    assert_eq!(meta["snapshotVersion"], recorded);

    let initial = context(&client, &base, &session_id, "urn:cc:before").await;
    assert!(
        contains_node(&initial, "<urn:cc:visible>"),
        "会话初始上下文应看到开启前数据：{initial}"
    );
    gsp_post(
        &client,
        &base,
        "<urn:cc:after> <urn:cc:edge> <urn:cc:hidden-until-refresh> .",
    )
    .await;
    let frozen = context(&client, &base, &session_id, "urn:cc:after").await;
    assert!(
        !contains_node(&frozen, "<urn:cc:hidden-until-refresh>"),
        "disk 会话必须冻结在开启时快照：{frozen}"
    );

    let (status, refreshed, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{session_id}/refresh"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "refresh 失败：{text}");
    assert!(
        refreshed["snapshotVersion"].as_u64().expect("刷新版本") > recorded,
        "refresh 后版本必须推进：{refreshed}"
    );
    let current = context(&client, &base, &session_id, "urn:cc:after").await;
    assert!(
        contains_node(&current, "<urn:cc:hidden-until-refresh>"),
        "refresh 后上下文应看到外部写：{current}"
    );
    let ws_current = websocket_context(&base, "urn:cc:after").await;
    assert_eq!(
        normalize_context(&current),
        normalize_context(&ws_current),
        "同一正式 disk 进程中 HTTP context 与 WS neighborhood 必须逐字段同源"
    );

    let resume_opened = open_session(&client, &base, "restart-agent").await;
    let resume_id = resume_opened["sessionId"]
        .as_str()
        .expect("restart sessionId")
        .to_string();
    let resume_recorded = resume_opened["snapshotVersion"]
        .as_u64()
        .expect("restart snapshotVersion");
    server.stop();

    let mut restarted = ServeProcess::spawn(dir.path(), &[]).await;
    let base = restarted.base();
    let (status, resumed, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{resume_id}/resume"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "重启后 resume 失败：{text}");
    assert_eq!(resumed["resumed"], true, "须从持久记录重建：{resumed}");
    assert_eq!(resumed["snapshotVersion"], resume_recorded);
    assert_eq!(
        resumed["drift"],
        Value::Null,
        "无外部写 drift=null：{resumed}"
    );

    gsp_post(
        &client,
        &base,
        "<urn:cc:drift> <urn:cc:edge> <urn:cc:new-world> .",
    )
    .await;
    let expected_current = committed_version(&client, &base).await;
    restarted.stop();

    let mut drift_restart = ServeProcess::spawn(dir.path(), &[]).await;
    let base = drift_restart.base();
    let (status, drifted, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{resume_id}/resume"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "漂移后 resume 失败：{text}");
    assert_eq!(drifted["resumed"], true, "第二次重启仍须重建：{drifted}");
    assert_eq!(drifted["drift"]["recorded"], resume_recorded);
    assert_eq!(drifted["drift"]["current"], expected_current);
    assert!(
        expected_current > resume_recorded.saturating_add(1),
        "外部写必须越过会话簿记吸收窗：{drifted}"
    );

    let response = client
        .delete(format!("{base}/dataset/{DS}/agent/sessions/{resume_id}"))
        .send()
        .await
        .expect("DELETE session");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, _, _) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{resume_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "close 后 GET 必须 404");
    drift_restart.stop();
}

// 覆盖：测试设计 §4.4 E2E-024（真实 --agent-permissions 文件：403；draft→
// submit→approve；semantic/temporal/agent+OAG audit；终决冲突；重启持久；
// 非法 scope 启动 fail-fast）。
#[tokio::test(flavor = "current_thread")]
#[ignore = "L3 release 子进程 gate；须 --ignored --test-threads=1"]
async fn e2e024_agent_permissions_promote_audit_and_persistence() {
    let dir = tempfile::tempdir().expect("disk tempdir");
    let permissions = dir.path().join("agent-permissions.rules");
    std::fs::write(&permissions, "restricted=ReadMemory\n").expect("写 permissions fixture");
    let args = vec![
        "--agent-permissions".to_string(),
        permissions
            .to_str()
            .expect("permissions path UTF-8")
            .to_string(),
    ];
    let client = http_client();
    let mut server = ServeProcess::spawn(dir.path(), &args).await;
    let base = server.base();

    let restricted = open_session(&client, &base, "restricted").await;
    let restricted_id = restricted["sessionId"].as_str().expect("sessionId");
    let (status, _, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({
            "sessionId": restricted_id,
            "commandId": "forbidden",
            "turtle": PROMOTE_TURTLE
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "WriteDraft 未授予须 403：{text}"
    );

    let writer = open_session(&client, &base, "writer").await;
    let writer_id = writer["sessionId"].as_str().expect("writer sessionId");

    let empty_graph = "urn:rena:agent:cc:draft:writer:empty-024";
    let (status, _, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({
            "sessionId": writer_id,
            "draftGraph": empty_graph,
            "summary": "empty draft must fail"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "空 draft 须 400：{text}");
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_GRAPH}> {{ ?s ?p ?o }} }}")
        )
        .await,
        0,
        "空 draft 失败不能写 semantic"
    );
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AGENT_AUDIT_GRAPH}> {{ ?r a <{AGENT}CommitRecord> }} }}")
        )
        .await,
        0,
        "空 draft 失败不能写 CommitRecord"
    );

    let (status, draft, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({
            "sessionId": writer_id,
            "commandId": "promote-024",
            "turtle": PROMOTE_TURTLE
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "draft 失败：{text}");
    assert_eq!(draft["count"], 3);
    let draft_graph = draft["draftGraph"].as_str().expect("draftGraph");
    assert_eq!(
        draft_graph, "urn:rena:agent:cc:draft:writer:promote-024",
        "draft 图 owner/command 布局必须精确"
    );

    let (status, proposal, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({
            "sessionId": writer_id,
            "draftGraph": draft_graph,
            "summary": "E2E-024 promotion"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "promote submit 失败：{text}");
    assert_eq!(proposal["state"], "pending");
    let proposal_id = proposal["proposalId"]
        .as_str()
        .expect("proposalId")
        .to_string();

    let (status, _, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{proposal_id}/review"),
        json!({
            "decision": "modify",
            "removeTurtle": "<urn:cc:subject> <urn:cc:knows> <urn:cc:two> ."
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "modify 已移除须 400：{text}"
    );
    assert!(
        text.contains("modify 已移除：打回修改 = reject + 修改 draft + 重新 submit"),
        "modify 文案须指认等价工作流：{text}"
    );
    let (status, pending, text) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=pending"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pending 查询失败：{text}");
    assert!(
        pending["proposals"]
            .as_array()
            .is_some_and(|items| items.iter().any(|p| p["proposalId"] == proposal_id)),
        "modify 400 后 proposal 必须仍 pending：{pending}"
    );
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_GRAPH}> {{ ?s ?p ?o }} }}")
        )
        .await,
        0,
        "modify 失败不能写 semantic"
    );
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{TEMPORAL_GRAPH}> {{ ?s ?p ?o }} }}")
        )
        .await,
        0,
        "modify 失败不能写 temporal"
    );
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AGENT_AUDIT_GRAPH}> {{ ?r a <{AGENT}CommitRecord> }} }}")
        )
        .await,
        0,
        "modify 失败不能写 CommitRecord"
    );

    let (status, reviewed, text) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{proposal_id}/review"),
        json!({ "decision": "approve", "by": "cc-reviewer" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "approve 失败：{text}");
    assert_eq!(reviewed["state"], "Executed");
    assert_eq!(reviewed["tripleCount"], 3);

    let semantic = sparql_count(
        &client,
        &base,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_GRAPH}> {{ ?s ?p ?o }} }}"),
    )
    .await;
    assert_eq!(semantic, 3, "semantic 图须完整接收 draft");
    let temporal = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{TEMPORAL_GRAPH}> {{ ?s <{AGENT}recordedAt> ?t }} }}"
        ),
    )
    .await;
    assert_eq!(temporal, 3, "temporal 图须逐三元组记录 recordedAt");
    let commit_records = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AGENT_AUDIT_GRAPH}> {{ ?r a <{AGENT}CommitRecord> ; <{AGENT}proposal> <{proposal_id}> }} }}"
        ),
    )
    .await;
    assert_eq!(commit_records, 1, "agent audit 须有唯一 CommitRecord");
    for tool in [
        "agent-draft",
        "agent-promote-submit",
        "agent-promote-review",
    ] {
        let count = sparql_count(
            &client,
            &base,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ ?c <{OAG}tool> \"{tool}\" ; <{OAG}callStatus> \"ok\" }} }}"
            ),
        )
        .await;
        assert_eq!(count, 1, "OAG audit 成功流水须唯一 tool={tool}");
    }

    let (status, _, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{proposal_id}/review"),
        json!({ "decision": "approve" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "已决 proposal 再 review 须 409"
    );
    server.stop();

    let mut restarted = ServeProcess::spawn(dir.path(), &args).await;
    let base = restarted.base();
    let (status, proposals, text) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=all"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "重启后 proposals 查询失败：{text}");
    let persisted = proposals["proposals"]
        .as_array()
        .expect("proposals 数组")
        .iter()
        .find(|item| item["proposalId"] == proposal_id)
        .unwrap_or_else(|| panic!("重启后 proposal 缺失：{proposals}"));
    assert_eq!(persisted["state"], "executed");
    assert_eq!(persisted["tripleCount"], 3);
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_GRAPH}> {{ ?s ?p ?o }} }}"),
        )
        .await,
        3,
        "重启后 semantic 图必须持久"
    );
    assert_eq!(
        sparql_count(
            &client,
            &base,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AGENT_AUDIT_GRAPH}> {{ ?r a <{AGENT}CommitRecord> }} }}"
            ),
        )
        .await,
        1,
        "重启后 CommitRecord 必须持久"
    );
    restarted.stop();

    let bad_dir = tempfile::tempdir().expect("bad-config tempdir");
    let bad_permissions = bad_dir.path().join("bad-agent-permissions.rules");
    std::fs::write(&bad_permissions, "writer=DirectWriteSemantic\n")
        .expect("写非法 permissions fixture");
    let bad_port = free_port().to_string();
    let output = run_fail_fast(&[
        "serve",
        "--storage",
        "disk",
        "--dir",
        bad_dir.path().to_str().expect("bad tempdir UTF-8"),
        "--dataset-name",
        DS,
        "--port",
        &bad_port,
        "--agent-permissions",
        bad_permissions
            .to_str()
            .expect("bad permissions path UTF-8"),
    ]);
    assert!(!output.status.success(), "非法 scope 必须启动 fail-fast");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--agent-permissions") && stderr.contains("DirectWriteSemantic"),
        "fail-fast 文案须指认参数与非法 scope：{stderr}"
    );
}
