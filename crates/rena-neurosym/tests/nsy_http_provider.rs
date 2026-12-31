//! 批 AR（rena-neurosym HTTP provider 实化，ADR-AR1）行为锁：NSY-007~011。
//!
//! - **NSY-007** HttpEmbeddingProvider 全链：OpenAI 兼容 mock server 上
//!   embed_batch（请求体 model/input + Bearer + **index 乱序重排** + token
//!   usage 回填）；
//! - **NSY-008** 失败面不静默：条数不等 CountMismatch + 坏 JSON
//!   ProviderFailure + 非 2xx ProviderFailure + 维度不符 DimensionMismatch
//!   + 超时消费（timeout_ms 元数据 → reqwest 硬截止）；
//! - **NSY-009** key redacted：Debug 输出无 key 明文（不变量 7——secret
//!   不进日志）；
//! - **NSY-010** secret 双通道优先级：构造器参数 > env
//!   `RENA_PROVIDER_KEY_{NAME}` > 无凭证（不发 Authorization）；
//! - **NSY-011** HttpScorer 协议对拍：POST {endpoint}/score 请求体
//!   （candidates[].text + context.tenant）+ 响应 scores + token_usage 透传
//!   + 条数契约/非 2xx 显式失败。
//!
//! mock server 形态：测试内 std TcpListener 手写最小 HTTP 响应（任务口径
//! ——不引 mock server 依赖）；provider 侧 client `.no_proxy()`（ADR-AR1
//! egress 显式性裁决）→ Windows 系统代理劫持 127.0.0.1 对本文件结构性免疫。

use rena_neurosym::provider::{validate_embed_response, EmbeddingProvider};
use rena_neurosym::provider_http::{provider_key_env_name, HttpEmbeddingProvider, HttpScorer};
use rena_neurosym::registry::{ModelEntry, ProviderKind};
use rena_neurosym::scorer::{Candidate, NeuralScorer, ScoreContext, ScoreOptions, ScoreRequest};
use rena_neurosym::NeurosymError;
use rena_rdf::term::{NamedNode, Term};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// mock responder 形态（clippy type_complexity 收口——类型别名）
type MockResponder = Arc<dyn Fn(&Recorded) -> (u16, String) + Send + Sync>;

/// 请求记录（mock server 捕获面——断言请求协议形态）
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    /// 小写头名 → 值
    headers: HashMap<String, String>,
    body: String,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// 最小 HTTP mock server：每连接一请求一响应（Connection: close），响应由
/// responder 闭包按请求产出。后台线程随进程退出回收（accept 阻塞——测试
/// 生命周期内常驻）。
struct MockHttp {
    base: String,
    hits: Arc<Mutex<Vec<Recorded>>>,
}

impl MockHttp {
    /// responder：请求 → (状态码, JSON 响应体)
    fn start(responder: MockResponder) -> Self {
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
                let (status, body) = responder(&rec);
                hits2.lock().unwrap().push(rec);
                let reason = if status == 200 { "OK" } else { "Err" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

    fn last(&self) -> Recorded {
        self.hits().last().expect("至少一请求已被记录").clone()
    }
}

/// 读单请求（头 + Content-Length 定长体；连接关闭/半包 = None）
fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    // 读到头部终止符
    let head_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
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
    // 读满 body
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
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(Recorded {
        method,
        path,
        headers,
        body,
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// HTTP provider 条目便捷构造（kind = Http）
fn http_entry(name: &str, base: &str, dim: Option<u16>, timeout_ms: u32) -> ModelEntry {
    ModelEntry {
        name: name.to_string(),
        kind: ProviderKind::Http,
        endpoint: base.to_string(),
        dim,
        max_batch: 8,
        timeout_ms,
        version: 1,
    }
}

/// 良构 OpenAI 兼容响应（index 乱序——data 数组序与请求 input 序故意错开，
/// 锁「按 index 重排非依赖响应序」）
fn openai_body_shuffled() -> String {
    r#"{"data":[{"embedding":[0.3,0.4],"index":1},{"embedding":[0.1,0.2],"index":0}],"usage":{"prompt_tokens":5,"total_tokens":7}}"#.to_string()
}

// 覆盖:测试设计批 AR 段 NSY-007（HttpEmbeddingProvider 全链：OpenAI 兼容
// 协议 + index 乱序重排 + token_usage 回填 + Bearer 头）
#[test]
fn nsy007_http_embedding_full_chain() {
    let mock = MockHttp::start(Arc::new(|_r| (200, openai_body_shuffled())));
    let entry = http_entry("nsy-emb", &mock.base, Some(2), 5000);
    let p = HttpEmbeddingProvider::new(entry.clone(), None);

    let resp = p
        .embed_batch(&["alpha".to_string(), "beta".to_string()])
        .expect("embed_batch 全链成功");
    // index 序对齐：index=0（[0.1,0.2]）对首个输入——尽管响应数组序相反
    assert_eq!(
        resp.vectors,
        vec![vec![0.1, 0.2], vec![0.3, 0.4]],
        "按 index 重排（非响应序）"
    );
    assert_eq!(
        resp.token_usage,
        Some(7),
        "usage.total_tokens 回填（计费观测进类型系统）"
    );
    assert_eq!(resp.model_id, "nsy-emb@1");
    validate_embed_response(&entry, 2, &resp).expect("包装层三契约全过");

    // 请求协议形态断言
    let rec = mock.last();
    assert_eq!(rec.method, "POST");
    assert_eq!(
        rec.path, "/v1/embeddings",
        "endpoint 基地址 + /v1/embeddings 拼接"
    );
    let body: serde_json::Value = serde_json::from_str(&rec.body).unwrap();
    assert_eq!(
        body["model"], "nsy-emb",
        "body.model = 注册名（非 model_id）"
    );
    assert_eq!(
        body["input"],
        serde_json::json!(["alpha", "beta"]),
        "body.input = 请求序文本数组"
    );
    assert!(
        rec.header("content-type")
            .unwrap_or_default()
            .contains("json"),
        "JSON 请求体：{:?}",
        rec.header("content-type")
    );
    assert!(
        rec.header("authorization").is_none(),
        "无 key 构造（env 缺席）→ 不发 Authorization"
    );
}

// 覆盖:测试设计批 AR 段 NSY-008（失败面不静默：条数不等/坏 JSON/非 2xx/
// 维度不符/超时消费——深查 §6.1「可报错不静默」）
#[test]
fn nsy008_http_embedding_failures() {
    // ① 条数不等：2 请求 1 响应 → CountMismatch
    let short = r#"{"data":[{"embedding":[0.1,0.2],"index":0}],"usage":{}}"#;
    let mock = MockHttp::start(Arc::new(move |_r| (200, short.to_string())));
    let p = HttpEmbeddingProvider::new(http_entry("nsy-short", &mock.base, Some(2), 5000), None);
    assert!(
        matches!(
            p.embed_batch(&["a".to_string(), "b".to_string()]),
            Err(NeurosymError::CountMismatch {
                expected: 2,
                got: 1
            })
        ),
        "条数不等 = CountMismatch（不静默截断/补齐）"
    );

    // ② 坏 JSON：200 + 非 JSON 体 → ProviderFailure
    let mock = MockHttp::start(Arc::new(|_r| (200, "not-json{{".to_string())));
    let p = HttpEmbeddingProvider::new(http_entry("nsy-bad", &mock.base, Some(2), 5000), None);
    match p.embed_batch(&["a".to_string()]) {
        Err(NeurosymError::ProviderFailure(msg)) => {
            assert!(msg.contains("JSON"), "解析失败语义可见：{msg}");
        }
        other => panic!("坏 JSON 必须 ProviderFailure，实得 {other:?}"),
    }

    // ③ 非 2xx：500 + 错误体 → ProviderFailure（状态码进消息）
    let mock = MockHttp::start(Arc::new(|_r| (500, r#"{"error":"boom"}"#.to_string())));
    let p = HttpEmbeddingProvider::new(http_entry("nsy-500", &mock.base, Some(2), 5000), None);
    match p.embed_batch(&["a".to_string()]) {
        Err(NeurosymError::ProviderFailure(msg)) => {
            assert!(msg.contains("500"), "状态码可见：{msg}");
            assert!(msg.contains("boom"), "错误体（截断）可见：{msg}");
        }
        other => panic!("非 2xx 必须 ProviderFailure，实得 {other:?}"),
    }

    // ④ 维度不符：声明 dim=2 响应 3 维 → DimensionMismatch（计划期校验原则）
    let wide = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}],"usage":{}}"#;
    let mock = MockHttp::start(Arc::new(move |_r| (200, wide.to_string())));
    let p = HttpEmbeddingProvider::new(http_entry("nsy-wide", &mock.base, Some(2), 5000), None);
    assert!(
        matches!(
            p.embed_batch(&["a".to_string()]),
            Err(NeurosymError::DimensionMismatch {
                expected: 2,
                got: 3
            })
        ),
        "维度不符 = DimensionMismatch（dim 注册声明铁律）"
    );

    // ⑤ 超时消费：timeout_ms=50 元数据 → reqwest 硬截止（慢响应 500ms）
    // ——测试完成本身即证明未挂起等待全程
    let mock = MockHttp::start(Arc::new(|_r| {
        std::thread::sleep(std::time::Duration::from_millis(500));
        (
            200,
            r#"{"data":[{"embedding":[0.1,0.2],"index":0}],"usage":{}}"#.to_string(),
        )
    }));
    let p = HttpEmbeddingProvider::new(http_entry("nsy-slow", &mock.base, Some(2), 50), None);
    let start = std::time::Instant::now();
    let out = p.embed_batch(&["a".to_string()]);
    assert!(out.is_err(), "超预算响应 = 显式失败（软限语义的硬截止面）");
    assert!(
        start.elapsed() < std::time::Duration::from_millis(400),
        "reqwest 超时生效（实测 {:?} < 400ms——非慢响应全程）",
        start.elapsed()
    );
}

// 覆盖:测试设计批 AR 段 NSY-009（key redacted：Debug 输出无 key 明文——
// 不变量 7 secret 不进日志）
#[test]
fn nsy009_key_redacted_debug() {
    let mock = MockHttp::start(Arc::new(|_r| (200, openai_body_shuffled())));
    const SECRET: &str = "sk-nsy-very-secret-999";
    let p = HttpEmbeddingProvider::new(
        http_entry("nsy-emb-red", &mock.base, Some(2), 5000),
        Some(SECRET.to_string()),
    );
    let dbg = format!("{p:?}");
    assert!(!dbg.contains(SECRET), "Debug 输出不得含 key 明文：{dbg}");
    assert!(dbg.contains("<redacted>"), "redacted 占位可见：{dbg}");
    let dbg_pretty = format!("{p:#?}");
    assert!(!dbg_pretty.contains(SECRET), "pretty Debug 同口径");

    let s = HttpScorer::new(
        http_entry("nsy-sc-red", &mock.base, None, 5000),
        Some(SECRET.to_string()),
    );
    let dbg = format!("{s:?}");
    assert!(
        !dbg.contains(SECRET),
        "HttpScorer Debug 同 redacted 口径：{dbg}"
    );
    assert!(dbg.contains("<redacted>"));
}

// 覆盖:测试设计批 AR 段 NSY-010（secret 双通道优先级：构造器参数 >
// env RENA_PROVIDER_KEY_{NAME} > 无凭证）
#[test]
fn nsy010_key_dual_channel_priority() {
    // 良构 echo responder：按请求 input 条数回同数向量（index 请求序）
    let mock = MockHttp::start(Arc::new(|r| {
        let n = r.body.matches("\"").count().min(64); // 仅占位防 0
        let _ = n;
        // 解析 input 数组长度
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
        let k = v["input"].as_array().map(|a| a.len()).unwrap_or(1);
        let data: Vec<String> = (0..k)
            .map(|i| format!(r#"{{"embedding":[{},0.5],"index":{}}}"#, i, i))
            .collect();
        (
            200,
            format!(r#"{{"data":[{}],"usage":{{}}}}"#, data.join(",")),
        )
    }));
    let name = "nsy-emb-env";
    let env = provider_key_env_name(name);
    assert_eq!(
        env, "RENA_PROVIDER_KEY_NSY_EMB_ENV",
        "name 大写化 + 分隔折叠下划线"
    );
    // 环境干净基线（防本进程他测试残留）
    std::env::remove_var(&env);

    // ① 构造器参数（env 缺席）：Bearer {ctor key}
    let p = HttpEmbeddingProvider::new(
        http_entry(name, &mock.base, Some(2), 5000),
        Some("k-ctor".to_string()),
    );
    p.embed_batch(&["a".to_string()]).expect("① 调用成功");
    assert_eq!(
        mock.last().header("authorization"),
        Some("Bearer k-ctor"),
        "构造器参数通道"
    );

    // ② env 兜底（构造器 None + env 已设）
    std::env::set_var(&env, "k-env");
    let p = HttpEmbeddingProvider::new(http_entry(name, &mock.base, Some(2), 5000), None);
    assert!(p.has_key(), "env 命中 = key 已配置");
    p.embed_batch(&["b".to_string()]).expect("② 调用成功");
    assert_eq!(
        mock.last().header("authorization"),
        Some("Bearer k-env"),
        "env 兜底通道"
    );

    // ③ 优先级：构造器参数 > env（两者皆在）
    let p = HttpEmbeddingProvider::new(
        http_entry(name, &mock.base, Some(2), 5000),
        Some("k-ctor2".to_string()),
    );
    p.embed_batch(&["c".to_string()]).expect("③ 调用成功");
    assert_eq!(
        mock.last().header("authorization"),
        Some("Bearer k-ctor2"),
        "构造器参数优先"
    );

    // ④ 双缺席：无 Authorization 头（本地/免鉴权端点合法形态）
    std::env::remove_var(&env);
    let p = HttpEmbeddingProvider::new(http_entry(name, &mock.base, Some(2), 5000), None);
    assert!(!p.has_key());
    p.embed_batch(&["d".to_string()]).expect("④ 调用成功");
    assert!(
        mock.last().header("authorization").is_none(),
        "双缺席 = 无凭证头"
    );
}

fn node(name: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("urn:nsy:{name}")))
}

fn score_req(nodes: &[Term]) -> ScoreRequest {
    ScoreRequest {
        candidates: nodes
            .iter()
            .map(|n| Candidate {
                node: n.clone(),
                triple_pattern: None,
                temporal: None,
            })
            .collect(),
        context: ScoreContext {
            tenant: "nsy".to_string(),
        },
        options: ScoreOptions::default(),
    }
}

// 覆盖:测试设计批 AR 段 NSY-011（HttpScorer 对拍 mock 协议：请求体
// candidates[].text + context.tenant、响应 scores/token_usage、条数契约
// 与非 2xx 显式失败）
#[test]
fn nsy011_http_scorer_protocol() {
    // 良构 scorer responder：位置分数 1.0/0.5/0.25... + token_usage 42
    let mock = MockHttp::start(Arc::new(|r| {
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
        let k = v["candidates"].as_array().map(|a| a.len()).unwrap_or(0);
        let scores: Vec<String> = (0..k)
            .map(|i| format!("{}", 1.0_f64 / (1u32 << i.min(6)) as f64))
            .collect();
        (
            200,
            format!(r#"{{"scores":[{}],"token_usage":42}}"#, scores.join(",")),
        )
    }));
    let entry = http_entry("nsy-sc", &mock.base, None, 5000);
    let s = HttpScorer::new(entry, None);

    let nodes = [node("a"), node("b"), node("c")];
    let batch = s
        .score_batch(score_req(&nodes))
        .expect("score_batch 协议对拍成功");
    // 响应分值：位置序 [1.0, 0.5, 0.25]
    let expect: Vec<f64> = vec![1.0, 0.5, 0.25];
    assert_eq!(batch.scores, expect, "scores 响应序透传（协议不重排）");
    assert_eq!(batch.nodes, nodes.to_vec(), "nodes 与候选同序");
    assert_eq!(batch.model_id, "nsy-sc@1");
    assert_eq!(
        batch.stats.token_usage,
        Some(42),
        "token_usage 协议透传（计费观测）"
    );

    // 请求协议形态断言
    let rec = mock.last();
    assert_eq!(rec.method, "POST");
    assert_eq!(rec.path, "/score", "endpoint 基地址 + /score 拼接");
    let body: serde_json::Value = serde_json::from_str(&rec.body).unwrap();
    assert_eq!(
        body["candidates"][0]["text"], "urn:nsy:a",
        "candidates[].text = term 文本形态（IRI 原串）"
    );
    assert_eq!(body["candidates"].as_array().map(Vec::len), Some(3));
    assert_eq!(body["context"]["tenant"], "nsy", "context.tenant 透传");
    assert!(
        body["candidates"][0].get("triple_pattern").is_none(),
        "None 字段不序列化（最小协议不铺空字段）"
    );

    // 条数契约：3 候选 2 分 → CountMismatch
    let short = MockHttp::start(Arc::new(|_r| (200, r#"{"scores":[0.9,0.1]}"#.to_string())));
    let s = HttpScorer::new(http_entry("nsy-sc-short", &short.base, None, 5000), None);
    assert!(
        matches!(
            s.score_batch(score_req(&nodes)),
            Err(NeurosymError::CountMismatch {
                expected: 3,
                got: 2
            })
        ),
        "条数不等 = CountMismatch"
    );

    // 非 2xx → ProviderFailure（可报错不静默）
    let err = MockHttp::start(Arc::new(|_r| {
        (503, r#"{"error":"overloaded"}"#.to_string())
    }));
    let s = HttpScorer::new(http_entry("nsy-sc-503", &err.base, None, 5000), None);
    match s.score_batch(score_req(&nodes)) {
        Err(NeurosymError::ProviderFailure(msg)) => {
            assert!(msg.contains("503"), "状态码可见：{msg}");
        }
        other => panic!("非 2xx 必须 ProviderFailure，实得 {other:?}"),
    }
}
