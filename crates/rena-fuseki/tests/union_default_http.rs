//! 批 I T2：unionDefaultGraph HTTP 级开关分派 + `/$/ping` 别名集成测试。
//!
//! 覆盖:ADR-I1 HTTP 分派 + ADR-I4 /$/ping——
//!   数据集级开关经 `build_router_with_options` 注入（AppState 为 SSOT，
//!   CLI `--union-default-graph` 仅透传）：开关集内数据集（uon）无 GRAPH 的
//!   BGP 在「默认图 ∪ 全命名图」匹配；集外（uoff）保持标准默认图语义；
//!   GRAPH 子句与 /update 写语义不受开关影响。
//!   `/$/ping` 为 `/$/health` 别名（ADR-I4），响应 200 + `{"status":"ok"}`，
//!   指标标签登记为 endpoint="ping"。
//!
//! 夹具（与库级 union_default.rs 同一形态，p = http://e/p）：
//!   默认图 = { D, N1 } / urn:t2:g1 = { N1 } / urn:t2:g2 = { N2, N1 }
//! 两数据集 uon（入开关集）/ uoff（不入）各持一份同构夹具。
//!
//! 运行前置（评审 B M-4，Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost
//! cargo test -p rena-fuseki --test union_default_http`——缺省 NO_PROXY 时
//! reqwest 走系统代理，127.0.0.1 进程内服务请求被劫持返 502。
//!
//! 指标断言说明：Prometheus 注册表为进程级 OnceLock 共享（observability.rs），
//! 本用例只断言「访问 /$/ping 后 /$/metrics 文本含 endpoint="ping" 样本行」，
//! 为标签存在性断言，与用例间并行执行顺序无关。
//!
//! TDD 红/绿证据（命令：`NO_PROXY=127.0.0.1,localhost cargo test -p rena-fuseki
//! --test union_default_http`）：
//!   红（2026-08-03，实现前）：编译期 E0432——
//!     unresolved import `rena_fuseki::build_router_with_options`：
//!     no `build_router_with_options` in the root
//!     （tests/union_default_http.rs:31:5，help: a similar name exists
//!     `build_router_with_config`；error: could not compile `rena-fuseki`
//!     (test "union_default_http")）
//!   绿（2026-08-03，build_router_with_options + AppState 开关集 + /$/ping
//!   路由 + endpoint_of ping 标签落地后）：6 用例全 ok——
//!     test result: ok. 6 passed; 0 failed; 0 ignored;
//!     0 measured; 0 filtered out; finished in 0.22s
//!
//! 评审修复 M-1 变异杀伤证据（2026-08-03，/tmp 副本复现评审 B 变异 3——
//! physical.rs GraphName::Variable 分支 push_scan_row 图变量绑定实参改 None）：
//!   红：union_http_graph_clause_unaffected + union_http_update_write_unaffected
//!   双双 FAILED（panic「GRAPH ?g 每行须绑定图变量为 IRI（named node 形态）」，
//!   5 passed; 2 failed）；绿：正仓 7 用例全 ok（0.22s）

mod common;

use common::spawn;
use rena_fuseki::build_router_with_options;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{BTreeSet, HashMap, HashSet};

/// 开关集内数据集名
const UON: &str = "uon";
/// 开关集外数据集名
const UOFF: &str = "uoff";

const P: &str = "http://e/p";
const D_S: &str = "http://e/d";
const D_O: &str = "http://e/od";
const N1_S: &str = "http://e/n1";
const N1_O: &str = "http://e/on1";
const N2_S: &str = "http://e/n2";
const N2_O: &str = "http://e/on2";
const G1: &str = "urn:t2:g1";
const G2: &str = "urn:t2:g2";

const BARE: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn t(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 夹具装配（同库级）：默认图 {D,N1} / g1 {N1} / g2 {N2,N1}
fn fixture() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let p = nn(P);
        for (s, o) in [(D_S, D_O), (N1_S, N1_O)] {
            tx.insert(&Quad {
                s: t(s),
                p: p.clone(),
                o: t(o),
                g: None,
            })
            .unwrap();
        }
        tx.insert(&Quad {
            s: t(N1_S),
            p: p.clone(),
            o: t(N1_O),
            g: Some(nn(G1)),
        })
        .unwrap();
        for (s, o) in [(N2_S, N2_O), (N1_S, N1_O)] {
            tx.insert(&Quad {
                s: t(s),
                p: p.clone(),
                o: t(o),
                g: Some(nn(G2)),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds
}

/// 双数据集装配：uon 入开关集，uoff 不入（AppState 开关集为 SSOT）
fn union_app() -> axum::Router {
    let mut datasets: HashMap<String, MemoryDataset> = HashMap::new();
    datasets.insert(UON.to_string(), fixture());
    datasets.insert(UOFF.to_string(), fixture());
    let union: HashSet<String> = [UON.to_string()].into_iter().collect();
    build_router_with_options(datasets, Vec::new(), union)
}

/// SELECT 求值：POST application/sparql-query，取 results.bindings 数组
async fn select_bindings(
    client: &reqwest::Client,
    base: &str,
    ds: &str,
    sparql: &str,
) -> Vec<serde_json::Value> {
    let resp = client
        .post(format!("{base}/dataset/{ds}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "查询非 200：{sparql}\n{body}");
    body["results"]["bindings"]
        .as_array()
        .unwrap_or_else(|| panic!("响应缺 results.bindings：{body}"))
        .clone()
}

/// 绑定行 → (s,p,o) 字符串三元组集合（排序无关比较）
fn spo_set(bindings: &[serde_json::Value]) -> BTreeSet<(String, String, String)> {
    bindings
        .iter()
        .map(|b| {
            (
                b["s"]["value"].as_str().unwrap().to_string(),
                b["p"]["value"].as_str().unwrap().to_string(),
                b["o"]["value"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn triple(s: &str, o: &str) -> (String, String, String) {
    (s.to_string(), P.to_string(), o.to_string())
}

fn expected_all() -> BTreeSet<(String, String, String)> {
    BTreeSet::from([triple(D_S, D_O), triple(N1_S, N1_O), triple(N2_S, N2_O)])
}

// 覆盖:ADR-I1 HTTP 分派——开关集内数据集 uon：无 GRAPH 的 BGP 命中
// 「默认图 ∪ 全命名图」（去重 3 行）；红：build_router_with_options API 不存在
#[tokio::test]
async fn union_http_on_dataset_matches_named() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let rows = select_bindings(&client, &base, UON, BARE).await;
    assert_eq!(rows.len(), 3, "uon 裸 BGP 应为并集去重后 3 行");
    assert_eq!(spo_set(&rows), expected_all(), "uon 应命中默认图+命名图");
}

// 覆盖:ADR-I1 HTTP 分派——开关集外数据集 uoff：裸 BGP 只匹默认图（2 行），
// 同进程同路由仅开关集归属不同（钉死开关为数据集级而非进程级）
#[tokio::test]
async fn union_http_off_dataset_default_only() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let rows = select_bindings(&client, &base, UOFF, BARE).await;
    assert_eq!(rows.len(), 2, "uoff 裸 BGP 应只匹默认图 2 行");
    assert_eq!(
        spo_set(&rows),
        BTreeSet::from([triple(D_S, D_O), triple(N1_S, N1_O)]),
        "uoff 不得见命名图三元组"
    );
}

// 覆盖:ADR-I1 HTTP 分派——uon 上 GRAPH 子句语义不变：GRAPH <g1> 只扫 g1，
// GRAPH ?g 逐图枚举命名图 3 行且不出默认图 D 行
#[tokio::test]
async fn union_http_graph_clause_unaffected() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let g1_rows = select_bindings(
        &client,
        &base,
        UON,
        "SELECT ?s ?p ?o WHERE { GRAPH <urn:t2:g1> { ?s ?p ?o } }",
    )
    .await;
    assert_eq!(g1_rows.len(), 1, "uon GRAPH <g1> 应只匹 g1 内 1 三元组");
    assert_eq!(spo_set(&g1_rows), BTreeSet::from([triple(N1_S, N1_O)]));

    let gv_rows = select_bindings(
        &client,
        &base,
        UON,
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
    )
    .await;
    assert_eq!(gv_rows.len(), 3, "uon GRAPH ?g 应枚举命名图得 3 行");
    // 行级图变量绑定断言（批 I T2 评审修复 M-1，对齐库级
    // union_default_graph_variable_unaffected 写法）：每行 ?g 均绑定为
    // IRI（SPARQL results JSON named node 形态：type="uri" 且 value 非空），
    // 且按图逐行绑定 g1/g2——缺此断言时「GRAPH ?g 不绑定图变量」变异在
    // HTTP 层存活（仅行数与 s 列断言均无法捕获）
    assert!(
        gv_rows
            .iter()
            .all(|b| b["g"]["type"].as_str() == Some("uri")
                && b["g"]["value"].as_str().is_some_and(|v| !v.is_empty())),
        "GRAPH ?g 每行须绑定图变量为 IRI（named node 形态）"
    );
    let g1_rows = gv_rows
        .iter()
        .filter(|b| b["g"]["value"].as_str() == Some(G1))
        .count();
    let g2_rows = gv_rows
        .iter()
        .filter(|b| b["g"]["value"].as_str() == Some(G2))
        .count();
    assert_eq!((g1_rows, g2_rows), (1, 2), "?g 应按图逐行绑定 g1/g2");
    assert!(
        !gv_rows
            .iter()
            .any(|b| b["s"]["value"].as_str() == Some(D_S)),
        "GRAPH ?g 不得出默认图行（D 仅存于默认图）"
    );
}

// 覆盖:ADR-I1 HTTP 分派——写语义不变：uon 上 /update INSERT DATA 不带 GRAPH
// 仍落默认图（钉法：写后 uoff 式关态读不可复现于 uon，改以「GRAPH ?g 枚举不变
// + 裸读见新三元组」双向钉：W 进默认图、不串任何命名图）
#[tokio::test]
async fn union_http_update_write_unaffected() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{UON}/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://e/w> <http://e/p> <http://e/ow> }")
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    assert!(
        status == 200 || status == 204,
        "INSERT DATA 应成功（200/204），实际 {status}"
    );

    // 写后裸读：并集 4 行（W 落默认图，经并集可见）
    let rows = select_bindings(&client, &base, UON, BARE).await;
    let mut expected = expected_all();
    expected.insert(triple("http://e/w", "http://e/ow"));
    assert_eq!(rows.len(), 4, "INSERT 后 uon 裸 BGP 应为 4 行");
    assert_eq!(spo_set(&rows), expected, "W 应落默认图（经并集可见）");

    // 命名图枚举不变：W 不串图（GRAPH ?g 仍 3 行）
    let gv_rows = select_bindings(
        &client,
        &base,
        UON,
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
    )
    .await;
    assert_eq!(gv_rows.len(), 3, "W 不得串入命名图（GRAPH ?g 仍 3 行）");
    // 行级图变量绑定断言（同 M-1 口径）：写后 GRAPH ?g 枚举每行 ?g
    // 仍绑定为 IRI——钉死写路径不破坏图变量绑定形态
    assert!(
        gv_rows
            .iter()
            .all(|b| b["g"]["type"].as_str() == Some("uri")
                && b["g"]["value"].as_str().is_some_and(|v| !v.is_empty())),
        "写后 GRAPH ?g 每行须绑定图变量为 IRI（named node 形态）"
    );
    // 对照：uoff（关态）写后裸读见 3 行——证明 INSERT 落点为默认图
    let resp = client
        .post(format!("{base}/dataset/{UOFF}/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://e/w> <http://e/p> <http://e/ow> }")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "uoff INSERT DATA 应成功");
    let off_rows = select_bindings(&client, &base, UOFF, BARE).await;
    assert_eq!(off_rows.len(), 3, "uoff INSERT 后裸 BGP 应为默认图 3 行");
}

// 覆盖:ADR-I4——/$/ping 别名：GET 200 + 响应体与 /$/health 一致 {"status":"ok"}
// （红：路由不存在 404）
#[tokio::test]
async fn ping_alias_returns_200_ok() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/$/ping")).send().await.unwrap();
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        status, 200,
        "GET /$/ping 应 200（/$/health 别名），实际 {status}"
    );
    assert_eq!(body["status"], "ok", "/$/ping 响应体应与 /$/health 一致");

    // 与 /$/health 逐字等价（别名而非近似实现）
    let health: serde_json::Value = client
        .get(format!("{base}/$/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body, health, "/$/ping 响应应与 /$/health 逐字一致");
}

// 覆盖:ADR-I4——/$/ping 指标标签登记：访问后 /$/metrics 文本含
// endpoint="ping" 样本行（observability endpoint_of 映射；进程级注册表
// 共享，标签存在性断言与并行顺序无关）
#[tokio::test]
async fn ping_metrics_label_registered() {
    let base = spawn(union_app()).await;
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/$/ping")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "前置：/$/ping 可访问");

    let metrics = client
        .get(format!("{base}/$/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metrics.contains("endpoint=\"ping\""),
        "/$/metrics 应含 endpoint=\"ping\" 样本行（endpoint_of 映射缺失）\n\
         --- metrics 片段 ---\n{}",
        &metrics[..metrics.len().min(2000)]
    );
}

// 覆盖:ADR-I1 边界（批 I T2 评审修复 M-2 行为锁定）：开关集含未注册名
// （"defualt"，拼错位）/空串时服务正常构建、不 panic，且语义不受影响——
// 未匹配名不命中任何数据集（AppState 按名命中），uon 保持标准默认图语义
// （裸 BGP 2 行），装配期对账告警为 CLI 侧职责（rena serve 打 warn），
// 库内行为为 silently ignore（本用例钉死该行为不劣化为 panic/语义污染）
#[tokio::test]
async fn union_http_unknown_switch_names_ignored() {
    let mut datasets: HashMap<String, MemoryDataset> = HashMap::new();
    datasets.insert(UON.to_string(), fixture());
    let union: HashSet<String> = ["defualt".to_string(), String::new()].into_iter().collect();
    let base = spawn(build_router_with_options(datasets, Vec::new(), union)).await;
    let client = reqwest::Client::new();
    let rows = select_bindings(&client, &base, UON, BARE).await;
    assert_eq!(
        rows.len(),
        2,
        "开关集仅含未注册名/空串时应保持标准默认图语义（2 行）"
    );
    assert_eq!(
        spo_set(&rows),
        BTreeSet::from([triple(D_S, D_O), triple(N1_S, N1_O)]),
        "未匹配开关名不得污染任何数据集的默认图语义"
    );
}
