//! 批 AR（ADR-AR3）CLI 装配 e2e 锁：--scorer-provider/--embedding-provider
//! 真实二进制全链。
//!
//! - **ar_cli_scorer_provider_full_chain**：--scorer-provider 装配 → rena:score
//!   查询经真实 HTTP scorer（测试进程内 std TcpListener mock server）→ 200
//!   降序 + GET /$/neurosym/models 列表（key unset）；
//! - **ar_cli_embedding_provider_missing_dim_fails**：--embedding-provider 缺
//!   DIM → 启动期 fail-fast 退出（dim 部署期配置铁律——禁止运行时探测）；
//! - **ar_cli_provider_key_env_channel**：env `RENA_PROVIDER_KEY_{NAME}` 兜底
//!   通道全链（CLI 不传 key 参数——env 逻辑单源在 provider）+ key 永不出
//!   现在 /$/neurosym/models 响应（redacted）。
//!
//! 经 `env!("CARGO_BIN_EXE_rena")` 起真实二进制（aq_score_cli.rs 同型：
//! 临时端口 bind :0 取号；NO_PROXY 进程内置一次——测试客户端面；provider
//! 客户端恒 no_proxy 与环境无关）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Once};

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

struct KillGuard(std::process::Child);

impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------
// mock scorer server（std TcpListener 手写最小 HTTP——任务口径）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Recorded {
    path: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
}

struct MockScorer {
    base: String,
    hits: Arc<Mutex<Vec<Recorded>>>,
}

impl MockScorer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock bind");
        let addr = listener.local_addr().expect("mock addr");
        let hits: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
        let hits2 = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(rec) = read_request(&mut stream) else {
                    continue;
                };
                let body = {
                    let v: serde_json::Value = serde_json::from_str(&rec.body).unwrap_or_default();
                    let n = v["candidates"].as_array().map(Vec::len).unwrap_or(0);
                    // 位置分数：index 0 最高（0.9 降序梯度）
                    let scores: Vec<String> = (0..n)
                        .map(|i| format!("{}", 0.9 - 0.3 * i as f64))
                        .collect();
                    format!(r#"{{"scores":[{}]}}"#, scores.join(","))
                };
                hits2.lock().unwrap().push(rec);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        Self {
            base: format!("http://{addr}"),
            hits,
        }
    }

    fn hits(&self) -> Vec<Recorded> {
        self.hits.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < head_end + 4 + content_length {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[head_end + 4..]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let mut headers = std::collections::HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(Recorded {
        path,
        headers,
        body,
    })
}

/// 起真实二进制并轮询健康端点（返回 base URL + KillGuard）
async fn start_server(args: &[String]) -> (String, KillGuard) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let port_s = port.to_string();
    let mut cmd = Command::new(bin);
    cmd.args(["serve", "--port", &port_s])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn().unwrap();
    let guard = KillGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    for _ in 0..80 {
        if client.get(format!("{base}/$/health")).send().await.is_ok() {
            return (base, guard);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("server did not start（args={args:?}）");
}

const SCORE_QUERY: &str = "PREFIX fn: <https://rena.dev/fn#> \
     SELECT ?node ?rena_score WHERE { ?node fn:score \"ar-cli-sc@1\" }";

// 覆盖:测试设计批 AR 段（CLI 装配全链：--scorer-provider → rena:score 经
// 真实 HTTP scorer + 管理端点只读发现）
#[tokio::test]
async fn ar_cli_scorer_provider_full_chain() {
    let mock = MockScorer::start();
    let spec = format!("ar-cli-sc={},TIMEOUTMS=8000", mock.base);
    let (base, _guard) = start_server(&[format!("--scorer-provider={spec}")]).await;
    let client = reqwest::Client::new();

    // 载入 3 节点数据（update INSERT DATA）
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("PREFIX : <urn:ar:> INSERT DATA { :n1 :kind :k1 . :n2 :kind :k2 . :n3 :kind :k3 . }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "播种 3 节点");

    // rena:score 查询经真实 HTTP scorer（CLI 子进程 → mock server）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(SCORE_QUERY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    let rows: Vec<(String, String)> = json["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["node"]["value"].as_str().unwrap_or_default().to_string(),
                b["rena_score"]["value"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    // mock 位置分数 [0.9, 0.6, 0.3]（首见序 n1/n2/n3）→ 降序输出同序
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, "urn:ar:n1");
    assert_eq!(rows[0].1, "0.900000", "score 词法六位小数（批 AQ 口径）");
    assert_eq!(rows[1].0, "urn:ar:n2");
    assert_eq!(rows[2].0, "urn:ar:n3");

    // mock 侧协议对拍：POST /score + 3 候选 text
    let hits = mock.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "/score");
    let body: serde_json::Value = serde_json::from_str(&hits[0].body).unwrap();
    assert_eq!(
        body["candidates"].as_array().map(Vec::len),
        Some(3),
        "CLI 子进程全链到达 mock scorer"
    );

    // 管理端点：--scorer-provider 注册可见（key unset——env 未设）
    let resp = client
        .get(format!("{base}/$/neurosym/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("ar-cli-sc@1"), "模型可见：{text}");
    assert!(
        text.contains("\"key\":\"unset\""),
        "无 env key = unset：{text}"
    );
}

// 覆盖:测试设计批 AR 段（DIM 必填 fail-fast：embedding provider 缺 DIM →
// 启动报错退出——dim 部署期配置铁律，禁止运行时探测）
#[tokio::test]
async fn ar_cli_embedding_provider_missing_dim_fails() {
    let mock = MockScorer::start();
    let spec = format!("ar-cli-emb={}", mock.base);
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let port_s = port.to_string();
    // output() 等待退出（fail-fast 路径不监听端口）
    let out = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port_s,
            &format!("--embedding-provider={spec}"),
        ])
        .env_remove("RENA_PROVIDER_KEY_AR_CLI_EMB")
        .output()
        .expect("子进程执行");
    assert!(
        !out.status.success(),
        "缺 DIM 必须启动失败（实得 {:?}）",
        out.status
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("DIM"), "错误消息指明 DIM 必填：{stderr}");
}

// 覆盖:测试设计批 AR 段（secret 双通道 env 兜底臂全链 + key redacted 端点：
// RENA_PROVIDER_KEY_{NAME} → Authorization: Bearer → 管理端点 redacted）
#[tokio::test]
async fn ar_cli_provider_key_env_channel() {
    let mock = MockScorer::start();
    let spec = format!("ar-cli-sc={},TIMEOUTMS=8000", mock.base);
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let port_s = port.to_string();
    let child = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port_s,
            &format!("--scorer-provider={spec}"),
        ])
        .env("RENA_PROVIDER_KEY_AR_CLI_SC", "sk-cli-env-secret-42")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = KillGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    for _ in 0..80 {
        if client.get(format!("{base}/$/health")).send().await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // 管理端点：key 配置状态 = redacted（env 命中 has_key）；key 本体不上端点
    let resp = client
        .get(format!("{base}/$/neurosym/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("\"key\":\"redacted\""),
        "env key 命中 = redacted：{text}"
    );
    assert!(
        !text.contains("sk-cli-env-secret-42"),
        "key 明文不得出现在管理端点（不变量 7）：{text}"
    );

    // 播种 1 节点 + 触发 score 调用 → mock 侧断言 Authorization 头
    //（env 兜底通道全链；空图短路不调用 scorer——批 AQ 语义，故先播种）
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("PREFIX : <urn:ar:> INSERT DATA { :n1 :kind :k1 . }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "播种 1 节点");
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(SCORE_QUERY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let hits = mock.hits();
    assert!(!hits.is_empty(), "score 调用已到达 mock scorer");
    let last = hits.last().unwrap();
    assert_eq!(
        last.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-cli-env-secret-42"),
        "env 通道凭证到达端点"
    );
}
