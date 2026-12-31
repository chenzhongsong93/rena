//! 批 AQ（ADR-AQ3）：rena:score 注入装配 e2e 集成锁：INT-165~167。
//!
//! 装配链：rena-neurosym NeurosymRegistry + MockScorer（确定性测试基座）
//! → 适配闭包（NeuralScorer → rena-sparql ScoreHandle——v2 测试装配单源，
//! HTTP provider 批升生产装配）→ AppState.with_score_registry →
//! build_exec_config → ExecConfig.score_registry → ScoreScan 算子。
//!
//! - **INT-165** 注入装配全链：mock scorer 查询含 ?rena_score + 降序 +
//!   确定性（两次查询同分）；
//! - **INT-166** 降级 degrade_to_symbolic：失败 scorer + 降级策略 →
//!   200 原序行 + ?rena_score unbound（对照：error 策略 → 500）；
//! - **INT-167** 无挂载 fail-closed：AppState 不装 score_registry →
//!   rena:score 查询 400 报错不静默（= CLI 无参数装配语义——v2 CLI 不加
//!   参数，注册表注入仅编程面/测试装配，ADR-AQ3 裁决）。
//!
//! 运行前置（Windows 系统代理）：`NO_PROXY=127.0.0.1,localhost`（本文件
//! spawn 内已设）。

use rena_fuseki::routes::router;
use rena_fuseki::state::AppState;
use rena_neurosym::circuit::ScoreFailurePolicy as NsFailurePolicy;
use rena_neurosym::mock::{mock_entry, MockScorer};
use rena_neurosym::registry::NeurosymRegistry;
use rena_neurosym::scorer::{Candidate, ScoreContext, ScoreOptions, ScoreRequest};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::exec::physical::{ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Once;

static ONCE: Once = Once::new();

fn ensure_no_proxy() {
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

const DS: &str = "aq";
const QUERY: &str = "PREFIX fn: <https://rena.dev/fn#> \
     SELECT ?node ?rena_score WHERE { ?node fn:score \"mock@1\" }";

/// 播种：3 主语节点（:n1..:n3 各挂一条 kind 三元组）
fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for i in 1..=3 {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("urn:aq:n{i}"))),
            NamedNode::new("urn:aq:kind".to_string()),
            Term::NamedNode(NamedNode::new(format!("urn:aq:k{i}"))),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

/// 批 AQ（ADR-AQ3）：rena-neurosym NeuralScorer → rena-sparql ScoreHandle
/// 适配闭包（装配层单源——v2 测试装配；HTTP provider 批升生产装配）。
/// 策略变体映射（两 crate 无依赖边——同语义镜像，ADR-AQ4 台账在册）
fn neurosym_resolver(
    registry: Arc<NeurosymRegistry>,
    policy: NsFailurePolicy,
) -> Arc<ScoreResolver> {
    Arc::new(move |name: &str| {
        let scorer = registry.resolve_scorer(name)?;
        let entry = scorer.metadata().clone();
        let s = Arc::clone(&scorer);
        let spq_policy = match policy {
            NsFailurePolicy::Error => ScoreFailurePolicy::Error,
            NsFailurePolicy::DegradeToSymbolic => ScoreFailurePolicy::DegradeToSymbolic,
        };
        Some(Arc::new(ScoreHandle {
            call: Arc::new(move |nodes: &[Term]| {
                let req = ScoreRequest {
                    candidates: nodes
                        .iter()
                        .map(|t| Candidate {
                            node: t.clone(),
                            triple_pattern: None,
                            temporal: None,
                        })
                        .collect(),
                    context: ScoreContext {
                        tenant: "aq-test".to_string(),
                    },
                    options: ScoreOptions::default(),
                };
                match s.score_batch(req) {
                    Ok(b) => Ok(b.scores),
                    Err(e) => Err(e.to_string()),
                }
            }),
            on_failure: spq_policy,
            timeout_ms: u64::from(entry.timeout_ms),
            max_batch: usize::from(entry.max_batch),
            max_candidates: 1000,
        }))
    })
}

/// mock 注册表（mock@1 = 指定模式的 MockScorer）
fn mock_registry(
    mode: fn(rena_neurosym::registry::ModelEntry) -> MockScorer,
) -> Arc<NeurosymRegistry> {
    let mut reg = NeurosymRegistry::new();
    let entry = mock_entry("mock", 1, None, 8, 5000);
    reg.register_scorer(entry.clone(), Arc::new(mode(entry)))
        .expect("register");
    Arc::new(reg)
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// 执行 rena:score 查询 → (状态码, 行 [(node, score_lexical_or_empty)])
async fn query(base: &str) -> (u16, Vec<(String, String)>) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("Content-Type", "application/sparql-query")
        .body(QUERY.to_string())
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
            let node = b["node"]["value"].as_str().unwrap_or_default().to_string();
            // rena_score 未绑定（降级）→ 缺席
            let score = b["rena_score"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            (node, score)
        })
        .collect();
    (status, rows)
}

// 覆盖:测试设计批 AQ 段 INT-165（注入装配全链：mock scorer 查询含
// ?rena_score + 降序 + 确定性）
#[tokio::test]
async fn int165_full_chain_mock_scorer() {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let st = AppState::new(datasets, Vec::new()).with_score_registry(Some(neurosym_resolver(
        mock_registry(MockScorer::new),
        NsFailurePolicy::Error,
    )));
    let base = spawn(router(st)).await;

    let (status, rows) = query(&base).await;
    assert_eq!(status, 200, "注入装配全链 200");
    assert_eq!(rows.len(), 3, "图内全部主语节点各一行");
    assert!(
        rows.iter().all(|(_, s)| !s.is_empty()),
        "每行 rena_score 已绑定：{rows:?}"
    );
    // 降序：score 高=好（ADR-AQ3）
    let scores: Vec<f64> = rows
        .iter()
        .map(|(_, s)| s.parse::<f64>().expect("score 词法 f64"))
        .collect();
    let mut sorted = scores.clone();
    sorted.sort_by(|a, b| b.partial_cmp(a).unwrap());
    assert_eq!(scores, sorted, "降序输出");
    // 确定性（mock 同输入同输出）：两次查询同分同序
    let (_, rows2) = query(&base).await;
    assert_eq!(rows, rows2, "跨查询确定性（mock 基座契约）");
}

// 覆盖:测试设计批 AQ 段 INT-166（降级 degrade_to_symbolic 响应：失败
// scorer + 降级策略 → 200 原序 + ?rena_score unbound；对照 error → 500）
#[tokio::test]
async fn int166_degrade_to_symbolic_response() {
    // 对照臂：error 策略 → 500（Eval 通道——显式失败不静默）
    let mut ds_err = HashMap::new();
    ds_err.insert(DS.to_string(), seed());
    let st_err = AppState::new(ds_err, Vec::new()).with_score_registry(Some(neurosym_resolver(
        mock_registry(MockScorer::failing),
        NsFailurePolicy::Error,
    )));
    let base_err = spawn(router(st_err)).await;
    let (status, rows) = query(&base_err).await;
    assert_eq!(status, 500, "Error 策略 = 显式失败（Eval → 500）");
    assert!(
        rows[0].0.contains("scorer failure"),
        "失败语义可见：{}",
        rows[0].0
    );

    // 降级臂：DegradeToSymbolic → 200 + 原序行 + rena_score unbound
    let mut ds_deg = HashMap::new();
    ds_deg.insert(DS.to_string(), seed());
    let st_deg = AppState::new(ds_deg, Vec::new()).with_score_registry(Some(neurosym_resolver(
        mock_registry(MockScorer::failing),
        NsFailurePolicy::DegradeToSymbolic,
    )));
    let base_deg = spawn(router(st_deg)).await;
    let (status, rows) = query(&base_deg).await;
    assert_eq!(status, 200, "降级路径 200（不静默换语义——显式降级）");
    assert_eq!(
        rows,
        vec![
            ("urn:aq:n1".to_string(), String::new()),
            ("urn:aq:n2".to_string(), String::new()),
            ("urn:aq:n3".to_string(), String::new()),
        ],
        "候选原序（BTreeMap 首见序）+ ?rena_score unbound"
    );
}

// 覆盖:测试设计批 AQ 段 INT-167（无挂载 fail-closed：不装 score_registry
// → 400 报错不静默——与 CLI 无参数装配同语义，v2 CLI 不加参数）
#[tokio::test]
async fn int167_no_mount_fail_closed() {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    // 常规装配（AppState::new——与 CLI serve 装配同路径，无 score 挂载）
    let st = AppState::new(datasets, Vec::new());
    let base = spawn(router(st)).await;

    let (status, rows) = query(&base).await;
    assert_eq!(status, 400, "无注入 = ScorerNotFound 400（fail-closed）");
    assert!(
        rows[0].0.contains("scorer"),
        "报错可见（不静默空结果）：{}",
        rows[0].0
    );

    // 对照：常规查询不受影响（既有部署零行为变化）
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("Content-Type", "application/sparql-query")
        .body("PREFIX ns: <urn:aq:> SELECT ?s WHERE { ?s ns:kind ?k }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "非 score 查询零退化");
}

// 覆盖:批 CC 终审——库级 with_neurosym 必须同时接 score registry 与 cache probe，
// 不能依赖 rena 二次手工桥接。
#[test]
fn int167b_neurosym_mount_carries_cache_probe() {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed());
    let mount = rena_fuseki::neurosym_http::NeurosymMount::new(mock_registry(MockScorer::new))
        .with_cache_probe(Arc::new(|| vec![("mock@1".to_string(), 7, 3)]));
    let st = AppState::new(datasets, Vec::new()).with_neurosym(Some(Arc::new(mount)));
    let probe = st
        .score_cache_probe
        .expect("with_neurosym 透传 cache probe");
    assert_eq!(probe(), vec![("mock@1".to_string(), 7, 3)]);
}
