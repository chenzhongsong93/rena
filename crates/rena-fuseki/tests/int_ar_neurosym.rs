//! 批 AR（ADR-AR2/AR4）：neurosym HTTP 挂载面 e2e 集成锁：INT-168~170。
//!
//! 装配链（生产单源）：HttpScorer/HttpEmbeddingProvider（rena-neurosym
//! provider_http）→ NeurosymRegistry → NeurosymMount（fuseki
//! neurosym_http——score 注入随挂载物化 + ADR-AQ4 承诺的 metrics 包装）→
//! AppState.with_neurosym → routes → HTTP。
//!
//! - **INT-168** GET /$/neurosym/models：模型只读列表（name/version/kind/
//!   endpoint/dim/max_batch/timeout_ms + key redacted|unset——key 本体永不
//!   上端点）+ Admin 档过 ACL + 未挂载 404；
//! - **INT-169** rena:score 查询经 HTTP scorer 全链（mock scorer server——
//!   std TcpListener 手写最小 HTTP 响应；provider 侧 no_proxy 客户端 +
//!   std 线程垫片 → tokio worker 线程调用面结构性安全）；
//! - **INT-170** Prometheus 上报：score 查询后 /$/metrics 刮取含
//!   rena_neurosym_calls_total{model,kind,status} + rena_neurosym_latency_ms。
//!
//! 运行前置（Windows 系统代理）：测试进程 reqwest 客户端面 NO_PROXY
//!（本文件 spawn 内已设；provider 客户端恒 no_proxy——ADR-AR1 裁决，
//! 与环境无关）。

use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser};
use rena_fuseki::neurosym_http::NeurosymMount;
use rena_fuseki::routes::router;
use rena_fuseki::state::AppState;
use rena_neurosym::provider_http::{HttpEmbeddingProvider, HttpScorer};
use rena_neurosym::registry::{ModelEntry, NeurosymRegistry, ProviderKind};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, Once};

static ONCE: Once = Once::new();

fn ensure_no_proxy() {
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

const DS: &str = "ar";
const SCORE_QUERY: &str = "PREFIX fn: <https://rena.dev/fn#> \
     SELECT ?node ?rena_score WHERE { ?node fn:score \"ar-sc@1\" }";

// ---------------------------------------------------------------------------
// mock scorer server（std TcpListener 手写最小 HTTP——任务口径，不引依赖）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Recorded {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct MockScorer {
    base: String,
    hits: Arc<Mutex<Vec<Recorded>>>,
}

impl MockScorer {
    /// 位置分数 responder：candidates 数 n → scores[i] = 1.0/2^i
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
                    let scores: Vec<String> = (0..n)
                        .map(|i| format!("{}", 1.0_f64 / (1u32 << i.min(6)) as f64))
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
    let mut headers = HashMap::new();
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

// ---------------------------------------------------------------------------
// 装配样板
// ---------------------------------------------------------------------------

fn http_entry(name: &str, base: &str, dim: Option<u16>) -> ModelEntry {
    ModelEntry {
        name: name.to_string(),
        kind: ProviderKind::Http,
        endpoint: base.to_string(),
        dim,
        max_batch: 8,
        timeout_ms: 5000,
        version: 1,
    }
}

/// 播种：3 主语节点（urn:ar:n1..n3）
fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for i in 1..=3 {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("urn:ar:n{i}"))),
            NamedNode::new("urn:ar:kind".to_string()),
            Term::NamedNode(NamedNode::new(format!("urn:ar:k{i}"))),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

/// 挂载装配：scorer（无 key）+ embedding provider（显式 key——redacted 面）
fn mount_with(mock_base: &str) -> Arc<NeurosymMount> {
    let mut reg = NeurosymRegistry::new();
    let scorer_entry = http_entry("ar-sc", mock_base, None);
    reg.register_scorer(
        scorer_entry,
        Arc::new(HttpScorer::new(http_entry("ar-sc", mock_base, None), None)),
    )
    .expect("register scorer");
    let emb_entry = http_entry("ar-emb", mock_base, Some(1536));
    let emb = HttpEmbeddingProvider::new(emb_entry.clone(), Some("sk-ar-test-secret".to_string()));
    reg.register_provider(emb_entry, Arc::new(emb))
        .expect("register provider");
    // key_configured 回填（CLI 装配同口径——has_key 布尔状态）
    let mut keys = HashSet::new();
    keys.insert("ar-emb@1".to_string());
    Arc::new(NeurosymMount::new(Arc::new(reg)).with_key_configured(keys))
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// rena:score 查询 → (状态码, 行 [(node, score 词法)])
async fn score_query(base: &str) -> (u16, Vec<(String, String)>) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("Content-Type", "application/sparql-query")
        .body(SCORE_QUERY.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    if status != 200 {
        let body = resp.text().await.unwrap_or_default();
        return (status, vec![(body, String::new())]);
    }
    let json: serde_json::Value = resp.json().await.unwrap();
    let rows = json["results"]["bindings"]
        .as_array()
        .expect("bindings 数组")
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
    (status, rows)
}

// 覆盖:测试设计批 AR 段 INT-168（GET /$/neurosym/models 列表 redacted +
// Admin 档过 ACL + 未挂载 404）
#[tokio::test]
async fn int168_neurosym_models_endpoint() {
    let mock = MockScorer::start();
    let mount = mount_with(&mock.base);

    // ① 挂载态：列表含两模型（emb 带显式 key → redacted；scorer 无 key →
    // unset）；key 本体永不上端点（不变量 7）
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let st = AppState::new(datasets, Vec::new()).with_neurosym(Some(mount));
    let base = spawn(router(st)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/$/neurosym/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        !text.contains("sk-ar-test-secret"),
        "key 明文不得出现在响应：{text}"
    );
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let models = json["models"].as_array().expect("models 数组");
    assert_eq!(models.len(), 2, "scorer + embedding 各一：{text}");
    let by_id: HashMap<&str, &serde_json::Value> = models
        .iter()
        .map(|m| (m["model_id"].as_str().expect("model_id"), m))
        .collect();
    let emb = by_id["ar-emb@1"];
    assert_eq!(emb["kind"], "http");
    assert_eq!(emb["endpoint"], mock.base);
    assert_eq!(emb["dim"], 1536, "dim 注册声明上端点（部署期配置可见性）");
    assert_eq!(emb["max_batch"], 8);
    assert_eq!(emb["timeout_ms"], 5000);
    assert_eq!(
        emb["key"], "redacted",
        "已配置 key = redacted（布尔状态，无本体）"
    );
    let sc = by_id["ar-sc@1"];
    assert_eq!(sc["key"], "unset");
    assert_eq!(sc["dim"], serde_json::Value::Null, "scorer dim 不适用");

    // ② 未挂载：404（不静默回空列表——无 provider 与禁用是两个运维状态）
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let base2 = spawn(router(AppState::new(datasets, Vec::new()))).await;
    let resp = client
        .get(format!("{base2}/$/neurosym/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未挂载 = 404");

    // ③ Admin 档过 ACL：reader（Read 档）→ 403；admin（Admin 档）→ 200；
    // 未认证 → 401（x-user 头测试策略——auth 层 trait 通用性，basic 解析
    // 面归批 AB/AI 测试）
    struct HeaderAuth;
    impl AuthPolicy for HeaderAuth {
        fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
            headers
                .get("x-user")
                .map(|_| ())
                .ok_or_else(|| "缺 x-user".to_string())
        }
        fn authenticate(&self, headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
            let u = headers
                .get("x-user")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if u.is_empty() {
                return Err("缺 x-user".to_string());
            }
            Ok(VerifiedUser {
                tenant: "default".to_string(),
                user: u.to_string(),
            })
        }
    }
    struct RoleAcl;
    impl AclPolicy for RoleAcl {
        fn authorize(&self, _t: &str, user: &str, _ds: &str, op: Op) -> bool {
            matches!((user, op), ("admin", _) | ("reader", Op::Read))
        }
    }
    let mock3 = MockScorer::start();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let st = AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        Some(Arc::new(HeaderAuth)),
    )
    .with_acl(Some(Arc::new(RoleAcl)))
    .with_neurosym(Some(mount_with(&mock3.base)));
    let base3 = spawn(router(st)).await;
    let resp = client
        .get(format!("{base3}/$/neurosym/models"))
        .header("x-user", "reader")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "Read 档用户访问 Admin 面被拒");
    let resp = client
        .get(format!("{base3}/$/neurosym/models"))
        .header("x-user", "admin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "Admin 档用户放行");
    let resp = client
        .get(format!("{base3}/$/neurosym/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "未认证 401（探活豁免面不含本端点）");
}

// 覆盖:测试设计批 AR 段 INT-169（rena:score 查询经 HTTP scorer 全链——
// mock server 协议对拍 + 降序 + 跨查询确定性）
#[tokio::test]
async fn int169_score_query_http_scorer_full_chain() {
    let mock = MockScorer::start();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let st = AppState::new(datasets, Vec::new()).with_neurosym(Some(mount_with(&mock.base)));
    let base = spawn(router(st)).await;

    let (status, rows) = score_query(&base).await;
    assert_eq!(
        status, 200,
        "HTTP scorer 全链 200（tokio worker 线程调用面经 provider 内 std 线程垫片）"
    );
    assert_eq!(rows.len(), 3, "图内 3 主语节点各一行");
    // 位置分数 [1.0, 0.5, 0.25]（候选首见序 n1/n2/n3）→ 降序输出 n1,n2,n3
    let expect = vec![
        ("urn:ar:n1".to_string(), "1.000000".to_string()),
        ("urn:ar:n2".to_string(), "0.500000".to_string()),
        ("urn:ar:n3".to_string(), "0.250000".to_string()),
    ];
    assert_eq!(rows, expect, "分数按 mock 位置序 + 查询降序输出");

    // mock 侧协议对拍：POST /score、JSON 体 candidates[].text + context.tenant
    let hits = mock.hits();
    assert_eq!(hits.len(), 1, "3 候选 max_batch=8 → 单批单调用");
    let hit = &hits[0];
    assert_eq!(hit.path, "/score");
    assert_eq!(
        hit.header("authorization"),
        None,
        "scorer 无 key → 无 Authorization"
    );
    let body: serde_json::Value = serde_json::from_str(&hit.body).unwrap();
    let texts: Vec<&str> = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        vec!["urn:ar:n1", "urn:ar:n2", "urn:ar:n3"],
        "候选 text = IRI 原串（首见序）"
    );
    assert_eq!(body["context"]["tenant"], "default", "v2 单租户口径");

    // 跨查询确定性：同查询同分同序（mock responder 确定）
    let (_, rows2) = score_query(&base).await;
    assert_eq!(rows, rows2);
}

// 覆盖:测试设计批 AR 段 INT-170（Prometheus 上报：/$/metrics 刮取含
// rena_neurosym_calls_total{model,kind,status} + rena_neurosym_latency_ms）
#[tokio::test]
async fn int170_neurosym_prometheus_metrics() {
    // 先刮基线（进程级共享 recorder——同进程并行测试只增不减，基线相对
    // 断言口径同 metrics.rs）
    let mock = MockScorer::start();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let st = AppState::new(datasets, Vec::new()).with_neurosym(Some(mount_with(&mock.base)));
    let base = spawn(router(st)).await;
    let client = reqwest::Client::new();

    let scrape = || async {
        let resp = client
            .get(format!("{base}/$/metrics"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        resp
    };
    let before = scrape().await;
    let baseline_calls = metric_value(&before, "rena_neurosym_calls_total");

    // score 查询 → 真实 scorer 调用一次 → 指标记账（ADR-AR4 包装层）
    let (status, _) = score_query(&base).await;
    assert_eq!(status, 200);

    let after = scrape().await;
    // calls_total：ok 档 +1（基线相对——并行测试只增不减）
    let ok_line = after
        .lines()
        .find(|l| {
            l.starts_with("rena_neurosym_calls_total")
                && l.contains("model=\"ar-sc@1\"")
                && l.contains("status=\"ok\"")
        })
        .expect("calls_total{model=ar-sc@1,kind=scorer,status=ok} 序列存在");
    let now_val: f64 = ok_line
        .split_whitespace()
        .next_back()
        .unwrap()
        .parse()
        .expect("计数值可解析");
    assert!(
        now_val >= baseline_calls + 1.0,
        "ok 计数 ≥ 基线+1（基线 {baseline_calls}，实得 {now_val}）\n{after}"
    );
    // latency 直方图（毫秒制 + 专用 bucket）
    assert!(
        after
            .lines()
            .any(|l| l.starts_with("rena_neurosym_latency_ms_bucket")
                && l.contains("model=\"ar-sc@1\"")),
        "latency_ms_bucket(model=ar-sc@1,kind=scorer) 存在\n{after}"
    );
    assert!(
        after
            .lines()
            .any(|l| l.starts_with("rena_neurosym_latency_ms_count")),
        "latency_ms_count 存在"
    );
    // kind 静态枚举（scorer）——embedding kind 无查询通路不出现（v2 口径）
    assert!(
        !after.lines().any(|l| l.contains("kind=\"embedding\"")),
        "v2 仅 scorer 面有查询通路"
    );
}

/// 从 exposition 文本取指标当前值（找 model="ar-sc@1" 且 status=ok 的行；
/// 缺席 = 0）
fn metric_value(body: &str, name: &str) -> f64 {
    body.lines()
        .find(|l| {
            l.starts_with(name) && l.contains("model=\"ar-sc@1\"") && l.contains("status=\"ok\"")
        })
        .and_then(|l| {
            l.split_whitespace()
                .next_back()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0.0)
}
