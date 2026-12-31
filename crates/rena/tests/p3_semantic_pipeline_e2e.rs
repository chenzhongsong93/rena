//! 批 CC：P3 语义流水线真实 E2E（E2E-027~030）。
//!
//! 严格拓扑：正式 `rena` 独立子进程；scorer/embedding fixture 是 Python
//! 标准库独立进程；Rust driver 只经 TCP 与服务交互。embedding 尚无服务端消费
//! 端点，E2E-029 因而明确拆为 CLI 注册 subprocess black-box + 生产
//! `HttpEmbeddingProvider` 对独立 provider 的组件集成；不冒充完整产品 E2E，
//! 也不新增测试专用产品端点。

use rena_neurosym::provider::EmbeddingProvider;
use rena_neurosym::provider_http::HttpEmbeddingProvider;
use rena_neurosym::registry::{ModelEntry, ProviderKind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Once;
use std::time::Duration;

const DATASET: &str = "default";
const PROVIDER_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/p3_provider_server.py"
);

fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("bind temporary port probe")
        .local_addr()
        .expect("temporary port address")
        .port()
}

struct ChildGuard {
    child: Option<Child>,
    pid_file: Option<PathBuf>,
}

struct EnvGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(old) = self.old.take() {
            std::env::set_var(self.key, old);
        } else {
            std::env::remove_var(self.key);
        }
    }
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

impl ChildGuard {
    fn new(mut child: Child, process_type: &str) -> Self {
        let pid_file = std::env::var_os("RENA_E2E_RUN_DIR")
            .or_else(|| std::env::var_os("RENA_E2E_GATE_DIR"))
            .map(PathBuf::from)
            .map(|dir| {
                let result = (|| -> Result<PathBuf, String> {
                    let run_id = std::env::var("RENA_E2E_RUN_ID").map_err(|error| {
                        format!("RENA_E2E_RUN_ID must accompany run dir: {error}")
                    })?;
                    std::fs::create_dir_all(&dir)
                        .map_err(|error| format!("create gate run directory: {error}"))?;
                    let started_marker = process_started_marker(child.id())
                        .ok_or_else(|| "capture child process creation marker".to_string())?;
                    let path = dir.join(format!("p3-semantic-child-{}.owner", child.id()));
                    let temporary =
                        dir.join(format!(".p3-semantic-child-{}.owner.tmp", child.id()));
                    let record = format!(
                        "schemaVersion=1\nrunId={run_id}\npid={}\nstartedMarker={started_marker}\ntype={process_type}\n",
                        child.id()
                    );
                    std::fs::write(&temporary, record)
                        .map_err(|error| format!("write gate owner record: {error}"))?;
                    std::fs::rename(&temporary, &path)
                        .map_err(|error| format!("publish gate owner record atomically: {error}"))?;
                    Ok(path)
                })();
                match result {
                    Ok(path) => path,
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("gate owner registration failed: {error}");
                    }
                }
            });
        Self {
            child: Some(child),
            pid_file,
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = self.pid_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Clone)]
struct PythonCommand {
    program: String,
    prefix: Vec<String>,
}

fn python_command() -> PythonCommand {
    let mut candidates: Vec<PythonCommand> = Vec::new();
    if let Ok(program) = std::env::var("PYTHON") {
        candidates.push(PythonCommand {
            program,
            prefix: Vec::new(),
        });
    }
    candidates.extend([
        PythonCommand {
            program: "python3".to_string(),
            prefix: Vec::new(),
        },
        PythonCommand {
            program: "python".to_string(),
            prefix: Vec::new(),
        },
        PythonCommand {
            program: "py".to_string(),
            prefix: vec!["-3".to_string()],
        },
    ]);
    candidates
        .into_iter()
        .find(|candidate| {
            Command::new(&candidate.program)
                .args(&candidate.prefix)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
        .expect("E2E-028/029 require Python 3 (set PYTHON when not on PATH)")
}

struct ProviderProcess {
    _child: ChildGuard,
    base: String,
    pid: u64,
}

impl ProviderProcess {
    async fn spawn() -> Self {
        ensure_no_proxy();
        assert!(
            Path::new(PROVIDER_FIXTURE).is_file(),
            "provider fixture missing"
        );
        let python = python_command();
        let port = free_port();
        let child = Command::new(&python.program)
            .args(&python.prefix)
            .arg(PROVIDER_FIXTURE)
            .args(["--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn independent Python provider");
        let guard = ChildGuard::new(child, "python-provider");
        let base = format!("http://127.0.0.1:{port}");
        let client = http_client();
        for _ in 0..100 {
            if let Ok(response) = client.get(format!("{base}/stats")).send().await {
                if response.status().is_success() {
                    let stats: serde_json::Value = response.json().await.expect("provider stats");
                    let pid = stats["pid"].as_u64().expect("provider pid");
                    assert_ne!(pid, u64::from(std::process::id()), "provider is a process");
                    return Self {
                        _child: guard,
                        base,
                        pid,
                    };
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("independent Python provider did not start on port {port}");
    }

    async fn control(&self, mode: &str) {
        let response = http_client()
            .post(format!("{}/control", self.base))
            .json(&serde_json::json!({ "mode": mode }))
            .send()
            .await
            .expect("provider control request");
        assert_eq!(response.status(), 200, "provider mode {mode}");
    }

    async fn stats(&self) -> serde_json::Value {
        let response = http_client()
            .get(format!("{}/stats", self.base))
            .send()
            .await
            .expect("provider stats request");
        assert_eq!(response.status(), 200);
        let stats: serde_json::Value = response.json().await.expect("provider stats JSON");
        assert_eq!(stats["pid"].as_u64(), Some(self.pid));
        stats
    }
}

struct RenaProcess {
    _child: ChildGuard,
    base: String,
}

impl RenaProcess {
    async fn spawn(args: &[String], envs: &[(&str, &str)]) -> Self {
        ensure_no_proxy();
        let port = free_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rena"));
        command
            .args(["serve", "--port", &port.to_string()])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        let child = command.spawn().expect("spawn official rena binary");
        let mut guard = ChildGuard::new(child, "rena");
        let base = format!("http://127.0.0.1:{port}");
        let client = http_client();
        for _ in 0..150 {
            if let Some(child) = guard.child.as_mut() {
                if let Some(status) = child.try_wait().expect("poll rena") {
                    panic!("rena exited before readiness: {status} (args={args:?})");
                }
            }
            if client
                .get(format!("{base}/$/health"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return Self {
                    _child: guard,
                    base,
                };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("rena did not start within 15 seconds (args={args:?})");
    }
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("HTTP client")
}

async fn post_update(client: &reqwest::Client, base: &str, update: &str) {
    let response = client
        .post(format!("{base}/dataset/{DATASET}/update"))
        .header("Content-Type", "application/sparql-update")
        .body(update.to_string())
        .send()
        .await
        .expect("SPARQL update request");
    assert_eq!(response.status(), 204, "SPARQL update failed");
}

async fn query_response(client: &reqwest::Client, base: &str, query: &str) -> reqwest::Response {
    client
        .post(format!("{base}/dataset/{DATASET}/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(query.to_string())
        .send()
        .await
        .expect("SPARQL query request")
}

async fn query_json(client: &reqwest::Client, base: &str, query: &str) -> serde_json::Value {
    let response = query_response(client, base, query).await;
    let status = response.status();
    let text = response.text().await.expect("SPARQL response body");
    assert_eq!(status, 200, "SPARQL query failed: {text}");
    serde_json::from_str(&text).expect("SPARQL results JSON")
}

async fn ask(client: &reqwest::Client, base: &str, query: &str) -> bool {
    query_json(client, base, query).await["boolean"]
        .as_bool()
        .expect("ASK boolean")
}

async fn gsp_post(client: &reqwest::Client, base: &str, graph: Option<&str>, turtle: &str) {
    let suffix = graph
        .map(|graph| format!("?graph={graph}"))
        .unwrap_or_else(|| "?default".to_string());
    let response = client
        .post(format!("{base}/dataset/{DATASET}/data{suffix}"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .expect("GSP request");
    assert!(
        response.status().is_success(),
        "GSP failed: {}",
        response.status()
    );
}

fn binding_values(body: &serde_json::Value, var: &str) -> Vec<String> {
    body["results"]["bindings"]
        .as_array()
        .expect("bindings array")
        .iter()
        .map(|binding| {
            binding[var]["value"]
                .as_str()
                .unwrap_or_else(|| panic!("missing binding ?{var}: {binding}"))
                .to_string()
        })
        .collect()
}

fn count_value(body: &serde_json::Value) -> usize {
    body["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .expect("COUNT lexical")
        .parse()
        .expect("COUNT integer")
}

fn prometheus_value(metrics: &str, prefix: &str, labels: &[&str]) -> f64 {
    metrics
        .lines()
        .find(|line| line.starts_with(prefix) && labels.iter().all(|label| line.contains(label)))
        .unwrap_or_else(|| panic!("missing metric {prefix} labels={labels:?}\n{metrics}"))
        .split_whitespace()
        .last()
        .expect("metric value")
        .parse()
        .expect("metric number")
}

fn urlencode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(char::from(byte));
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn run_rena_to_exit(args: &[String], env_remove: &[&str]) -> Output {
    let port = free_port().to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_rena"));
    command
        .args(["serve", "--port", &port])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in env_remove {
        command.env_remove(key);
    }
    let mut child = command.spawn().expect("run fail-fast rena");
    for _ in 0..100 {
        if child.try_wait().expect("probe fail-fast process").is_some() {
            return child.wait_with_output().expect("collect fail-fast output");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let output = child
        .wait_with_output()
        .expect("reap non-fail-fast process");
    panic!(
        "invalid config did not fail fast within 5s: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const ACTIONS: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>

<urn:cc:action:SetTitle>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path <urn:cc:param/title> ; sh:datatype xsd:string ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { <urn:cc:document> <urn:cc:title> ?title } WHERE {}" .
"#;

const TOOLS: &str = r#"PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>

<urn:cc:tool:find-node>
    a oag:DataTool ;
    oag:name "find_node" ;
    oag:sparql "SELECT ?node WHERE { ?node <urn:cc:label> $label }" ;
    oag:param [ oag:pname "label" ; oag:ptype xsd:string ; oag:required true ] ;
    oag:auditLevel oag:calls .

<urn:cc:tool:derive-title>
    a oag:LogicTool ;
    oag:name "derive_title" ;
    oag:sparql "SELECT ?title WHERE { $node <urn:cc:suggestedTitle> ?title }" ;
    oag:param [ oag:pname "node" ; oag:required true ] ;
    oag:auditLevel oag:calls .

<urn:cc:tool:apply-title>
    a oag:ActionTool ;
    oag:name "apply_title" ;
    oag:actionTypeIri <urn:cc:action:SetTitle> ;
    oag:auditLevel oag:calls .
"#;

const TOOL_SEED: &str = r#"<urn:cc:n1> <urn:cc:label> "candidate" ;
    <urn:cc:suggestedTitle> "Pipeline approved" .
<urn:cc:n2> <urn:cc:label> "other" ;
    <urn:cc:suggestedTitle> "Wrong title" .
"#;

// 覆盖:测试设计§4.4 E2E-027（正式进程 actions + OAG 三层串联、业务写入、
// OAG/action 双审计、禁用/未知/装载 fail-fast）
#[tokio::test]
#[ignore = "release-only subprocess black-box E2E"]
async fn e2e027_actions_oag_three_layer_pipeline_and_double_audit() {
    let dir = tempfile::tempdir().expect("fixture tempdir");
    let actions = dir.path().join("actions.ttl");
    let tools = dir.path().join("tools.ttl");
    let seed = dir.path().join("seed.ttl");
    std::fs::write(&actions, ACTIONS).expect("write actions fixture");
    std::fs::write(&tools, TOOLS).expect("write tools fixture");
    std::fs::write(&seed, TOOL_SEED).expect("write seed fixture");
    let server = RenaProcess::spawn(
        &[
            "--actions-file".to_string(),
            actions.to_string_lossy().into_owned(),
            "--oag-tools-file".to_string(),
            tools.to_string_lossy().into_owned(),
            "--load".to_string(),
            seed.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .await;
    let client = http_client();

    let discovery: serde_json::Value = client
        .get(format!("{}/dataset/{DATASET}/oag/tools", server.base))
        .send()
        .await
        .expect("tool discovery")
        .json()
        .await
        .expect("tool discovery JSON");
    let discovered: Vec<(String, String)> = discovery["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().expect("tool name").to_string(),
                tool["type"].as_str().expect("tool type").to_string(),
            )
        })
        .collect();
    assert_eq!(
        discovered,
        vec![
            ("apply_title".to_string(), "action".to_string()),
            ("derive_title".to_string(), "logic".to_string()),
            ("find_node".to_string(), "data".to_string()),
        ]
    );

    let data: serde_json::Value = client
        .post(format!(
            "{}/dataset/{DATASET}/oag/tools/find_node",
            server.base
        ))
        .json(&serde_json::json!({ "params": { "label": "candidate" } }))
        .send()
        .await
        .expect("DataTool call")
        .json()
        .await
        .expect("DataTool JSON");
    let nodes = binding_values(&data, "node");
    assert_eq!(
        nodes,
        vec!["urn:cc:n1"],
        "DataTool 必须唯一命中，不能夹带 n2"
    );
    let node = &nodes[0];

    let logic: serde_json::Value = client
        .post(format!(
            "{}/dataset/{DATASET}/oag/tools/derive_title",
            server.base
        ))
        .json(&serde_json::json!({ "params": { "node": { "@id": node } } }))
        .send()
        .await
        .expect("LogicTool call")
        .json()
        .await
        .expect("LogicTool JSON");
    let titles = binding_values(&logic, "title");
    assert_eq!(
        titles,
        vec!["Pipeline approved"],
        "LogicTool 必须只消费 n1，不能夹带 Wrong title"
    );
    let title = &titles[0];

    let action_response = client
        .post(format!(
            "{}/dataset/{DATASET}/oag/tools/apply_title",
            server.base
        ))
        .json(&serde_json::json!({ "params": { "title": title } }))
        .send()
        .await
        .expect("ActionTool call");
    let action_status = action_response.status();
    let action_text = action_response.text().await.expect("Action response body");
    assert_eq!(action_status, 200, "ActionTool failed: {action_text}");
    let receipt: serde_json::Value =
        serde_json::from_str(&action_text).expect("Action receipt JSON");
    assert_eq!(receipt["status"], "Committed");
    assert_eq!(receipt["edits_applied"], 1);
    let exec_id = receipt["exec_id"].as_str().expect("action exec_id");

    assert!(
        ask(
            &client,
            &server.base,
            "ASK { <urn:cc:document> <urn:cc:title> \"Pipeline approved\" }"
        )
        .await,
        "ActionTool business edit must be visible"
    );
    let oag_count = query_json(
        &client,
        &server.base,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { \
         ?call <https://rena.dev/oag#callStatus> ?status } }",
    )
    .await;
    assert_eq!(
        count_value(&oag_count),
        3,
        "all three tool calls are audited"
    );
    for (tool, kind) in [("find_node", "data"), ("derive_title", "logic")] {
        let count = query_json(
            &client,
            &server.base,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <urn:rena:oag:audit> {{ \
                 ?call <https://rena.dev/oag#tool> \"{tool}\" ; \
                 <https://rena.dev/oag#toolType> \"{kind}\" ; \
                 <https://rena.dev/oag#callStatus> \"ok\" }} }}"
            ),
        )
        .await;
        assert_eq!(count_value(&count), 1, "{tool} 成功审计须恰一条");
    }
    assert!(
        ask(
            &client,
            &server.base,
            &format!(
                "ASK {{ GRAPH <urn:rena:oag:audit> {{ ?call \
                 <https://rena.dev/oag#tool> \"apply_title\" ; \
                 <https://rena.dev/oag#toolType> \"action\" ; \
                 <https://rena.dev/oag#callStatus> \"Committed\" ; \
                 <https://rena.dev/oag#receipt> \"{exec_id}\" }} }}"
            )
        )
        .await,
        "OAG call audit must reference the action receipt"
    );
    assert!(
        ask(
            &client,
            &server.base,
            &format!(
                "PREFIX rena: <https://rena.dev/ns/> ASK {{ GRAPH <urn:rena:sys:audit> {{ \
                 <{exec_id}> a rena:ActionExecution ; \
                 rena:actionType <urn:cc:action:SetTitle> ; \
                 rena:status rena:Committed ; \
                 rena:param <<( <{exec_id}> <urn:cc:param/title> \"Pipeline approved\" )>> ; \
                 rena:edit <<( <urn:cc:document> <urn:cc:title> \"Pipeline approved\" )>> }} }}"
            )
        )
        .await,
        "action transaction audit must record the exact parameter and business edit"
    );

    let unknown = client
        .post(format!(
            "{}/dataset/{DATASET}/oag/tools/not_registered",
            server.base
        ))
        .json(&serde_json::json!({ "params": {} }))
        .send()
        .await
        .expect("unknown tool call");
    assert_eq!(unknown.status(), 404);
    let count_after_unknown = query_json(
        &client,
        &server.base,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <urn:rena:oag:audit> { \
         ?call <https://rena.dev/oag#callStatus> ?status } }",
    )
    .await;
    assert_eq!(
        count_value(&count_after_unknown),
        3,
        "unknown name is not a call"
    );

    let disabled = RenaProcess::spawn(&[], &[]).await;
    assert_eq!(
        client
            .get(format!("{}/dataset/{DATASET}/oag/tools", disabled.base))
            .send()
            .await
            .expect("disabled tools request")
            .status(),
        404
    );
    assert_eq!(
        client
            .get(format!("{}/dataset/{DATASET}/action", disabled.base))
            .send()
            .await
            .expect("disabled action request")
            .status(),
        404
    );

    let bad_tools = dir.path().join("bad-tools.ttl");
    std::fs::write(
        &bad_tools,
        "PREFIX oag: <https://rena.dev/oag#>\n\
         <urn:cc:bad> a oag:DataTool ; oag:name \"bad\" ; \
         oag:sparql \"SELECT ?s WHERE { ?s ?p ?o }\" ; oag:auditLevel oag:full .\n",
    )
    .expect("write invalid tool fixture");
    let output = run_rena_to_exit(
        &[
            "--oag-tools-file".to_string(),
            bad_tools.to_string_lossy().into_owned(),
        ],
        &[],
    );
    assert!(
        !output.status.success(),
        "invalid tool config must fail fast"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--oag-tools-file") && stderr.contains("full"),
        "{stderr}"
    );
}

const SCORE_QUERY: &str = "PREFIX fn: <https://rena.dev/fn#> \
SELECT ?node ?rena_score WHERE { \
?node <urn:cc:kind> <urn:cc:candidate> . ?node fn:score \"cc-score@1\" \
} ORDER BY DESC(?rena_score)";

async fn score_query(client: &reqwest::Client, base: &str) -> Vec<(String, f64)> {
    let body = query_json(client, base, SCORE_QUERY).await;
    body["results"]["bindings"]
        .as_array()
        .expect("score bindings")
        .iter()
        .map(|binding| {
            (
                binding["node"]["value"].as_str().expect("node").to_string(),
                binding["rena_score"]["value"]
                    .as_str()
                    .expect("score")
                    .parse()
                    .expect("score number"),
            )
        })
        .collect()
}

// 覆盖:测试设计§4.4 E2E-028（正式进程→独立 scorer；ScorePipe、cache/TTL、
// 500/count mismatch fail-closed、models/key、metrics/analyze）
#[tokio::test]
#[ignore = "release-only external-provider E2E"]
async fn e2e028_scorepipe_external_scorer_cache_failures_and_observability() {
    let provider = ProviderProcess::spawn().await;
    let spec = format!("cc-score={},MAXBATCH=16,TIMEOUTMS=5000", provider.base);
    let secret = "sk-cc-score-never-expose";
    let server = RenaProcess::spawn(
        &[
            format!("--scorer-provider={spec}"),
            "--score-cache".to_string(),
            "--score-cache-ttl-secs=1".to_string(),
            "--score-cache-entries=64".to_string(),
        ],
        &[("RENA_PROVIDER_KEY_CC_SCORE", secret)],
    )
    .await;
    let client = http_client();
    post_update(
        &client,
        &server.base,
        "INSERT DATA { \
         <urn:cc:n1> <urn:cc:kind> <urn:cc:candidate> . \
         <urn:cc:n2> <urn:cc:kind> <urn:cc:candidate> . \
         <urn:cc:n3> <urn:cc:kind> <urn:cc:candidate> . \
         <urn:cc:decoy> <urn:cc:kind> <urn:cc:not-candidate> . }",
    )
    .await;

    let first = score_query(&client, &server.base).await;
    assert_eq!(
        first.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        vec!["urn:cc:n2", "urn:cc:n3", "urn:cc:n1"],
        "external scores must drive descending ORDER BY"
    );
    assert_eq!(
        first.iter().map(|row| row.1).collect::<Vec<_>>(),
        vec![0.95, 0.55, 0.15]
    );
    let stats = provider.stats().await;
    assert_eq!(stats["score_requests"], 1);
    let candidates: Vec<&str> = stats["last_score"]["body"]["candidates"]
        .as_array()
        .expect("provider candidates")
        .iter()
        .map(|candidate| candidate["text"].as_str().expect("candidate text"))
        .collect();
    assert_eq!(
        candidates.len(),
        3,
        "ScorePipe scores the symbolic subset only"
    );
    assert!(!candidates.contains(&"urn:cc:decoy"));
    assert_eq!(
        stats["last_score"]["authorization"],
        format!("Bearer {secret}")
    );

    let second = score_query(&client, &server.base).await;
    assert_eq!(second, first);
    assert_eq!(
        provider.stats().await["score_requests"],
        1,
        "second identical query must be a cache hit"
    );
    let metrics_after_hit = client
        .get(format!("{}/$/metrics", server.base))
        .send()
        .await
        .expect("metrics after hit")
        .text()
        .await
        .expect("metrics body");
    assert_eq!(
        prometheus_value(
            &metrics_after_hit,
            "rena_neurosym_calls_total",
            &["model=\"cc-score@1\"", "status=\"ok\""]
        ),
        1.0,
        "纯 cache hit 不得冒充真实 provider 请求"
    );
    tokio::time::sleep(Duration::from_millis(1_250)).await;
    assert_eq!(score_query(&client, &server.base).await, first);
    assert_eq!(
        provider.stats().await["score_requests"],
        2,
        "TTL expiry must re-enter the independent provider"
    );

    let models_response = client
        .get(format!("{}/$/neurosym/models", server.base))
        .send()
        .await
        .expect("models request");
    assert_eq!(models_response.status(), 200);
    let models_text = models_response.text().await.expect("models body");
    assert!(models_text.contains("cc-score@1") && models_text.contains("\"key\":\"redacted\""));
    assert!(
        !models_text.contains(secret),
        "secret must stay redacted: {models_text}"
    );

    let analyze_response = client
        .get(format!(
            "{}/dataset/{DATASET}/query?explain=true&analyze=true&query={}",
            server.base,
            urlencode(SCORE_QUERY)
        ))
        .send()
        .await
        .expect("EXPLAIN ANALYZE request");
    assert_eq!(analyze_response.status(), 200);
    let analyze: serde_json::Value = analyze_response.json().await.expect("analyze JSON");
    let plan_text = analyze["plan"].to_string();
    assert!(
        plan_text.contains("OrderBy") && plan_text.contains("ScorePipe"),
        "final plan must preserve ordering over ScorePipe: {analyze}"
    );
    let score_call = analyze["score_calls"][0].clone();
    assert_eq!(score_call["model"], "cc-score@1");
    assert_eq!(score_call["candidates"], 3);

    provider.control("500").await;
    post_update(
        &client,
        &server.base,
        "INSERT DATA { <urn:cc:n4> <urn:cc:kind> <urn:cc:candidate> }",
    )
    .await;
    let failure = query_response(&client, &server.base, SCORE_QUERY).await;
    assert_eq!(failure.status(), 500, "provider 500 must fail closed");
    let failure_text = failure.text().await.expect("500 failure body");
    assert!(
        failure_text.contains("500") || failure_text.contains("provider"),
        "{failure_text}"
    );

    provider.control("count_mismatch").await;
    let mismatch = query_response(&client, &server.base, SCORE_QUERY).await;
    assert_eq!(mismatch.status(), 500, "bad score count must fail closed");
    let mismatch_text = mismatch.text().await.expect("mismatch failure body");
    assert!(
        mismatch_text.contains("count") || mismatch_text.contains("expected"),
        "{mismatch_text}"
    );

    let metrics = client
        .get(format!("{}/$/metrics", server.base))
        .send()
        .await
        .expect("metrics request")
        .text()
        .await
        .expect("metrics body");
    assert_eq!(
        provider.stats().await["score_requests"],
        4,
        "2 次成功 miss + 2 次失败均真实到达独立 provider"
    );
    assert_eq!(
        prometheus_value(
            &metrics,
            "rena_neurosym_calls_total",
            &["model=\"cc-score@1\"", "status=\"ok\""]
        ),
        2.0,
        "ok 指标必须等于真实成功 provider 请求，纯 hit 不计"
    );
    assert_eq!(
        prometheus_value(
            &metrics,
            "rena_neurosym_calls_total",
            &["model=\"cc-score@1\"", "status=\"error\""]
        ),
        2.0,
        "error 指标必须等于真实失败 provider 请求"
    );
    assert_eq!(
        prometheus_value(
            &metrics,
            "rena_neurosym_latency_ms_count",
            &["model=\"cc-score@1\""]
        ),
        4.0,
        "latency 样本须与真实 provider 请求总数一致"
    );

    assert_eq!(
        score_call["cache"],
        serde_json::json!({"hits":6,"misses":6}),
        "隔离进程中 4 次成功查询应精确为首/TTL miss 各3、二/ANALYZE hit 各3"
    );
}

// 覆盖:测试设计§4.4 E2E-029（CLI embedding 注册 subprocess black-box +
// HttpEmbeddingProvider→独立 provider 组件集成；服务内消费 N/A）
#[tokio::test]
#[ignore = "release checkpoint: subprocess registration + external adapter integration"]
async fn e2e029_embedding_cli_and_openai_adapter_contract() {
    let provider = ProviderProcess::spawn().await;
    let spec = format!("cc-embed={},DIM=3,MAXBATCH=7,TIMEOUTMS=5000", provider.base);
    let secret = "sk-cc-embed-never-expose";
    let server = RenaProcess::spawn(
        &[format!("--embedding-provider={spec}")],
        &[("RENA_PROVIDER_KEY_CC_EMBED", secret)],
    )
    .await;
    let client = http_client();

    let response = client
        .get(format!("{}/$/neurosym/models", server.base))
        .send()
        .await
        .expect("embedding model discovery");
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("models text");
    assert!(!text.contains(secret), "embedding key leaked: {text}");
    let models: serde_json::Value = serde_json::from_str(&text).expect("models JSON");
    let model = &models["models"][0];
    assert_eq!(model["model_id"], "cc-embed@1");
    assert_eq!(model["kind"], "http");
    assert_eq!(model["endpoint"], provider.base);
    assert_eq!(model["dim"], 3);
    assert_eq!(model["max_batch"], 7);
    assert_eq!(model["timeout_ms"], 5_000);
    assert_eq!(model["key"], "redacted");
    assert_eq!(
        provider.stats().await["embedding_requests"],
        0,
        "discovery/dimension metadata must not probe the provider"
    );

    let missing_dim = run_rena_to_exit(
        &[format!("--embedding-provider=missing={}", provider.base)],
        &["RENA_PROVIDER_KEY_MISSING"],
    );
    assert!(!missing_dim.status.success(), "DIM omission must fail fast");
    assert!(String::from_utf8_lossy(&missing_dim.stderr).contains("DIM"));
    let invalid_endpoint = run_rena_to_exit(
        &["--embedding-provider=bad=file:///tmp/model,DIM=3".to_string()],
        &["RENA_PROVIDER_KEY_BAD"],
    );
    assert!(
        !invalid_endpoint.status.success(),
        "non-HTTP endpoint must fail fast"
    );
    assert!(
        String::from_utf8_lossy(&invalid_endpoint.stderr).contains("invalid endpoint"),
        "{}",
        String::from_utf8_lossy(&invalid_endpoint.stderr)
    );

    let entry = ModelEntry {
        name: "cc-embed".to_string(),
        kind: ProviderKind::Http,
        endpoint: provider.base.clone(),
        dim: Some(3),
        max_batch: 7,
        timeout_ms: 5_000,
        version: 1,
    };
    let _key_guard = EnvGuard::set("RENA_PROVIDER_KEY_CC_EMBED", secret);
    let adapter = HttpEmbeddingProvider::new(entry, None);
    let texts = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
    let embedded = adapter
        .embed_batch(&texts)
        .expect("normal embedding response");
    assert_eq!(embedded.model_id, "cc-embed@1");
    assert_eq!(embedded.token_usage, Some(17));
    assert_eq!(
        embedded.vectors,
        vec![
            vec![0.1, 0.2, 0.3],
            vec![1.1, 1.2, 1.3],
            vec![2.1, 2.2, 2.3],
        ],
        "production adapter must restore deliberately reversed OpenAI index order"
    );
    let stats = provider.stats().await;
    assert_eq!(stats["last_embedding"]["body"]["model"], "cc-embed");
    assert_eq!(
        stats["last_embedding"]["body"]["input"],
        serde_json::json!(texts)
    );
    assert_eq!(
        stats["last_embedding"]["authorization"],
        format!("Bearer {secret}")
    );

    provider.control("500").await;
    let error = adapter.embed_batch(&["one".to_string()]);
    assert!(
        error.is_err_and(|error| error.to_string().contains("500")),
        "provider HTTP 500 must fail closed"
    );
    provider.control("count_mismatch").await;
    let error = adapter.embed_batch(&["one".to_string(), "two".to_string()]);
    assert!(
        error.is_err_and(|error| error.to_string().contains("count contract")),
        "count mismatch must fail closed"
    );
    provider.control("bad_index").await;
    let error = adapter.embed_batch(&["one".to_string(), "two".to_string()]);
    assert!(
        error.is_err_and(|error| error.to_string().contains("index")),
        "duplicate/missing index must fail closed"
    );
    provider.control("bad_dim").await;
    let error = adapter.embed_batch(&["one".to_string()]);
    assert!(
        error.is_err_and(|error| error.to_string().contains("dimension mismatch")),
        "wrong vector dimension must fail closed"
    );
    provider.control("bad_json").await;
    let error = adapter.embed_batch(&["one".to_string()]);
    assert!(
        error.is_err_and(|error| error.to_string().contains("JSON")),
        "malformed provider response must fail closed"
    );
}

const EC_DEFAULT: &str = r#"@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:cc:ec:> .

ex:e1 ec:happensAt "2026-01-01T00:00:00Z"^^xsd:dateTime ; ec:initiates ex:f1 .
ex:e2 ec:happensAt "2026-01-02T00:00:00Z"^^xsd:dateTime ; ec:terminates ex:f1 .
ex:f1 ec:fluentOf ex:alice ; ec:prop ex:at ; ec:value ex:loc1 .
ex:e3 ec:happensAt "2026-01-03T00:00:00Z"^^xsd:dateTime ; ec:initiates ex:f2 .
ex:f2 ec:fluentOf ex:bob ; ec:prop ex:at ; ec:value ex:loc2 .
ex:e5 ec:happensAt "2026-01-05T00:00:00Z"^^xsd:dateTime ; ec:initiates ex:f3 .
ex:f3 ec:fluentOf ex:carol ; ec:prop ex:mood ; ec:value ex:happy .
"#;

const EC_NAMED: &str = r#"@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:cc:ec:g:> .

ex:e1 ec:happensAt "2027-01-01T00:00:00Z"^^xsd:dateTime ; ec:initiates ex:f1 .
ex:f1 ec:fluentOf ex:carol ; ec:prop ex:at ; ec:value ex:loc3 .
"#;

async fn intervals(client: &reqwest::Client, base: &str, suffix: &str) -> serde_json::Value {
    let response = client
        .get(format!("{base}/dataset/{DATASET}/ec/intervals{suffix}"))
        .send()
        .await
        .expect("EC intervals request");
    let status = response.status();
    let text = response.text().await.expect("EC intervals body");
    assert_eq!(status, 200, "EC intervals failed: {text}");
    serde_json::from_str(&text).expect("EC intervals JSON")
}

// 覆盖:测试设计§4.4 E2E-030（正式 disk 服务；EC 三函数、intervals 全过滤/
// 开区间/404、写后世代刷新）
#[tokio::test]
#[ignore = "release-only subprocess disk E2E"]
async fn e2e030_event_calculus_functions_intervals_and_generation_refresh() {
    let dir = tempfile::tempdir().expect("disk tempdir");
    let server = RenaProcess::spawn(
        &[
            "--storage=disk".to_string(),
            format!("--dir={}", dir.path().to_string_lossy()),
        ],
        &[],
    )
    .await;
    let client = http_client();
    gsp_post(&client, &server.base, None, EC_DEFAULT).await;
    gsp_post(&client, &server.base, Some("urn:cc:ec:graph"), EC_NAMED).await;

    assert!(
        ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:holdsAt(<urn:cc:ec:alice>, <urn:cc:ec:at>, <urn:cc:ec:loc1>, \
             \"2026-01-01T12:00:00Z\"^^xsd:dateTime)) }"
        )
        .await
    );
    assert!(
        ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> \
             ASK { FILTER(rena:happenedBefore(<urn:cc:ec:e1>, <urn:cc:ec:e2>)) }"
        )
        .await
    );
    assert!(
        ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:intervalOverlap(\"2026-01-01T00:00:00Z\"^^xsd:dateTime, \
             \"2026-01-01T12:00:00Z\"^^xsd:dateTime, \"2026-01-01T06:00:00Z\"^^xsd:dateTime, \
             \"2026-01-02T00:00:00Z\"^^xsd:dateTime)) }"
        )
        .await
    );
    assert!(
        !ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:intervalOverlap(\"2026-01-01T00:00:00Z\"^^xsd:dateTime, \
             \"2026-01-01T12:00:00Z\"^^xsd:dateTime, \"2026-01-01T12:00:00Z\"^^xsd:dateTime, \
             \"2026-01-02T00:00:00Z\"^^xsd:dateTime)) }"
        )
        .await,
        "touching half-open intervals do not overlap"
    );

    let all = intervals(&client, &server.base, "").await;
    assert_eq!(all["fluents"].as_array().unwrap().len(), 3);
    let open = all["fluents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fluent| fluent["s"] == "urn:cc:ec:bob")
        .expect("open fluent");
    assert_eq!(
        open["intervals"],
        serde_json::json!([["2026-01-03T00:00:00Z", null]])
    );

    let by_s = intervals(&client, &server.base, "?s=urn:cc:ec:alice").await;
    assert_eq!(by_s["fluents"].as_array().unwrap().len(), 1);
    let by_p = intervals(&client, &server.base, "?p=urn:cc:ec:at").await;
    let by_p_items = by_p["fluents"].as_array().expect("p-filter fluents");
    assert_eq!(by_p_items.len(), 2, "p 过滤必须排除 mood fluent");
    assert!(by_p_items
        .iter()
        .all(|fluent| fluent["p"] == "urn:cc:ec:at"));
    let no_p = intervals(&client, &server.base, "?p=urn:cc:ec:missing").await;
    assert!(
        no_p["fluents"].as_array().is_some_and(Vec::is_empty),
        "无匹配 predicate 必须为空"
    );
    let by_v = intervals(&client, &server.base, "?v=urn:cc:ec:loc2").await;
    assert_eq!(by_v["fluents"].as_array().unwrap().len(), 1);
    assert_eq!(by_v["fluents"][0]["s"], "urn:cc:ec:bob");
    let named = intervals(&client, &server.base, "?graph=urn:cc:ec:graph").await;
    assert_eq!(named["fluents"].as_array().unwrap().len(), 1);
    assert_eq!(named["fluents"][0]["s"], "urn:cc:ec:g:carol");

    let not_found = client
        .get(format!("{}/dataset/missing/ec/intervals", server.base))
        .send()
        .await
        .expect("missing dataset EC request");
    assert_eq!(not_found.status(), 404);

    assert!(
        !ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:holdsAt(<urn:cc:ec:alice>, <urn:cc:ec:at>, <urn:cc:ec:loc1>, \
             \"2026-01-04T00:00:00Z\"^^xsd:dateTime)) }"
        )
        .await,
        "first read builds a cache without the future interval"
    );
    gsp_post(
        &client,
        &server.base,
        None,
        "@prefix ec: <https://rena.dev/ec#> . \
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> . \
         <urn:cc:ec:e4> ec:happensAt \"2026-01-03T00:00:00Z\"^^xsd:dateTime ; \
         ec:initiates <urn:cc:ec:f1> .",
    )
    .await;
    assert!(
        ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:holdsAt(<urn:cc:ec:alice>, <urn:cc:ec:at>, <urn:cc:ec:loc1>, \
             \"2026-01-04T00:00:00Z\"^^xsd:dateTime)) }"
        )
        .await,
        "write must advance EC generation and refresh the cache"
    );
    let refreshed = intervals(&client, &server.base, "?s=urn:cc:ec:alice").await;
    assert_eq!(
        refreshed["fluents"][0]["intervals"],
        serde_json::json!([
            ["2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"],
            ["2026-01-03T00:00:00Z", null]
        ])
    );

    // 同计数替换：旧 happensAt-count 世代会假命中并返回陈旧区间。
    post_update(
        &client,
        &server.base,
        "PREFIX ec: <https://rena.dev/ec#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
         DELETE { <urn:cc:ec:e4> ec:happensAt ?old } \
         INSERT { <urn:cc:ec:e4> ec:happensAt \"2026-01-04T00:00:00Z\"^^xsd:dateTime } \
         WHERE { <urn:cc:ec:e4> ec:happensAt ?old }",
    )
    .await;
    assert!(
        !ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:holdsAt(<urn:cc:ec:alice>, <urn:cc:ec:at>, <urn:cc:ec:loc1>, \
             \"2026-01-03T12:00:00Z\"^^xsd:dateTime)) }"
        )
        .await,
        "一删一增同 happensAt 数量仍必须刷新 EC cache"
    );
    assert!(
        ask(
            &client,
            &server.base,
            "PREFIX rena: <https://rena.dev/fn#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK { FILTER(rena:holdsAt(<urn:cc:ec:alice>, <urn:cc:ec:at>, <urn:cc:ec:loc1>, \
             \"2026-01-04T12:00:00Z\"^^xsd:dateTime)) }"
        )
        .await,
        "替换后的新事件时间必须立即可见"
    );

    // 不改 happensAt：只替换 fluent value，也必须让 intervals 结果失效。
    post_update(
        &client,
        &server.base,
        "PREFIX ec: <https://rena.dev/ec#> \
         DELETE { <urn:cc:ec:f2> ec:value <urn:cc:ec:loc2> } \
         INSERT { <urn:cc:ec:f2> ec:value <urn:cc:ec:loc2b> } WHERE {}",
    )
    .await;
    let old_value = intervals(&client, &server.base, "?v=urn:cc:ec:loc2").await;
    assert!(old_value["fluents"].as_array().is_some_and(Vec::is_empty));
    let new_value = intervals(&client, &server.base, "?v=urn:cc:ec:loc2b").await;
    assert_eq!(new_value["fluents"].as_array().map(Vec::len), Some(1));
    assert_eq!(new_value["fluents"][0]["s"], "urn:cc:ec:bob");
}
