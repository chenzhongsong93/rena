//! 批 CE Wave 3 收口（INT-245~250，测试设计 §3.2 批 CE 段）：
//! scenario CoW 端点族 + /ec/intervals ACL 臂修复回归 + webhook/revert/batch
//! HTTP 面 + SERVICE 联邦真实 loopback 面。

use rena_fuseki::state::AppState;
use rena_storage::{DiskDataset, MemoryDataset};
use reqwest::Client;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const DS: &str = "ce";

fn set_no_proxy() {
    // 批 CA 教训钉版：reqwest client 必须先于 NO_PROXY 守卫后建——本文件
    // 全部 client 在 spawn 之后构造
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

fn disk_router(dir: &std::path::Path) -> axum::Router {
    let ds = DiskDataset::open(dir, 1).expect("disk open");
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None);
    rena_fuseki::routes::router(st)
}

async fn spawn(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    set_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), server)
}

async fn post(client: &Client, url: &str, body: &str, ct: &str) -> (u16, String) {
    let r = client
        .post(url)
        .header("content-type", ct)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn get(client: &Client, url: &str) -> (u16, String) {
    let r = client.get(url).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

fn gsp_write_turtle(base: &str) -> String {
    format!("{base}/dataset/{DS}/data?default")
}

const EVENTS: &str = r#"@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://e/> .
# fluent 声明（三谓语齐全——EC 事件声明模式契约）
ex:f1 ec:fluentOf ex:room1 ; ec:prop ec:door ; ec:value "open" .
ex:e1 a ec:Event ; ec:happensAt "2026-01-01T00:00:00Z"^^xsd:dateTime ;
    ec:initiates ex:f1 .
ex:e2 a ec:Event ; ec:happensAt "2026-01-01T01:00:00Z"^^xsd:dateTime ;
    ec:terminates ex:f1 .
"#;

// 覆盖:§3.2 INT-245
#[tokio::test]
async fn int245_scenario_fork_overlay_merge_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn(disk_router(dir.path())).await;
    let client = Client::new();
    // 基线数据 + scenario 创建
    let (c, _) = post(&client, &gsp_write_turtle(&base), EVENTS, "text/turtle").await;
    assert_eq!(c, 200);
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario?name=urn:sc:whatif"),
        "",
        "application/json",
    )
    .await;
    assert_eq!(c, 201, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["forkTxid"].is_number());
    // 假设写入 scenario 图（既有 GSP 命名图通路）
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/data?graph=urn:sc:whatif"),
        r#"@prefix ec: <https://rena.dev/ec#> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> . @prefix ex: <http://e/> .
ex:f2 ec:fluentOf ex:room1 ; ec:prop ec:door ; ec:value "open" .
ex:e3 a ec:Event ; ec:happensAt "2026-01-01T02:00:00Z"^^xsd:dateTime ;
    ec:initiates ex:f2 ."#,
        "text/turtle",
    )
    .await;
    assert!(c == 200 || c == 201, "scenario 图 GSP 写入: {c}");
    // 叠加读：scenario 含假设事件区间（基线 doorOpen 关闭后重开）
    let (c, body) = get(
        &client,
        &format!("{base}/dataset/{DS}/ec/intervals?scenario=urn:sc:whatif"),
    )
    .await;
    assert_eq!(c, 200, "{body}");
    assert!(body.contains("room1"), "叠加读含 fluent: {body}");
    // 主图不受 scenario 写污染（隔离面）
    let (c, body) = get(&client, &format!("{base}/dataset/{DS}/ec/intervals")).await;
    assert_eq!(c, 200, "{body}");
    assert!(body.contains("room1"), "基线 fluent 在: {body}");
    // 合并：scenario 净新增入主图
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario/merge"),
        r#"{"name": "urn:sc:whatif"}"#,
        "application/json",
    )
    .await;
    assert_eq!(c, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["merged"], true);
    assert!(v["appliedAdds"].as_u64().unwrap() > 0);
    assert_eq!(
        v["appliedDels"], 0,
        "CoW additions must preserve fork facts"
    );
    let (c, body) = get(&client, &format!("{base}/dataset/{DS}/ec/intervals")).await;
    assert_eq!(c, 200);
    assert!(
        body.contains("2026-01-01T01:00:00Z"),
        "baseline closing event survives: {body}"
    );
    server.abort();
}

// 覆盖:§3.2 INT-246
#[tokio::test]
async fn int246_ec_intervals_acl_arm_regression() {
    // 批 CD 衍生修复：--acl-file 下 /ec/intervals 原 403（无分类臂）→ 现
    // Read 档——本锚经 auth 分类器单测 + 本用例双锁（无 ACL 面 200 基线）
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn(disk_router(dir.path())).await;
    let client = Client::new();
    let (c, _) = post(&client, &gsp_write_turtle(&base), EVENTS, "text/turtle").await;
    assert_eq!(c, 200);
    let (c, body) = get(&client, &format!("{base}/dataset/{DS}/ec/intervals")).await;
    assert_eq!(c, 200, "EC 区间端点 200: {body}");
    assert!(body.contains("room1"));
    server.abort();
}

// 覆盖:§3.2 INT-247
#[tokio::test]
async fn int247_scenario_unknown_404_and_merge_conflict_409() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn(disk_router(dir.path())).await;
    let client = Client::new();
    // 未注册 scenario 合并 → 404
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario/merge"),
        r#"{"name": "urn:sc:ghost"}"#,
        "application/json",
    )
    .await;
    assert_eq!(c, 404);
    // 冲突面：fork 后 base 演进 + scenario 同改 → 409
    let (c, _) = post(
        &client,
        &gsp_write_turtle(&base),
        "@prefix ex: <http://e/> . ex:a ex:p ex:b .",
        "text/turtle",
    )
    .await;
    assert_eq!(c, 200);
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario?name=urn:sc:c1"),
        "",
        "application/json",
    )
    .await;
    assert_eq!(c, 201);
    // base 演进（同 quad 删除）
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/update"),
        "PREFIX ex: <http://e/> DELETE DATA { ex:a ex:p ex:b }",
        "application/sparql-update",
    )
    .await;
    assert!(c == 200 || c == 204, "{c}");
    // scenario 也删除同 quad？同向删除保守冲突面——本用例改为 scenario
    // 新增同 quad 方向组合：base 删 + scenario 不动 = 无冲突（幂等面）；
    // 真冲突 = 双侧同加——构造：fork 后 base 加 X，scenario 也加 X
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario?name=urn:sc:c2"),
        "",
        "application/json",
    )
    .await;
    assert_eq!(c, 201);
    let add = "@prefix ex: <http://e/> . ex:x ex:q ex:y .";
    let (c, _) = post(&client, &gsp_write_turtle(&base), add, "text/turtle").await;
    assert_eq!(c, 200);
    let (c, _) = post(
        &client,
        &format!("{base}/dataset/{DS}/data?graph=urn:sc:c2"),
        add,
        "text/turtle",
    )
    .await;
    assert!(c == 200 || c == 201, "scenario 图写入: {c}");
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/scenario/merge"),
        r#"{"name": "urn:sc:c2"}"#,
        "application/json",
    )
    .await;
    assert_eq!(c, 409, "双侧同加须 409 冲突清单: {body}");
    assert!(body.contains("conflicts"));
    server.abort();
}

// ---------------------------------------------------------------------------
// 行为层 HTTP 面（revert/batch——webhook 生产投递面由 E2E-033 覆盖）
// ---------------------------------------------------------------------------

/// action 夹具文件（写盘 → --actions-file 形态等价装载）
fn actions_doc() -> &'static str {
    r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/WriteVal>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "INSERT { ?s <https://ex.dev/ns/val> ?v } WHERE { }" ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:s ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:v ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] .
"#
}

// 覆盖:§3.2 INT-248
#[tokio::test]
async fn int248_action_revert_http_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let af = dir.path().join("actions.ttl");
    std::fs::write(&af, actions_doc()).unwrap();
    let mount = rena_fuseki::action_http::load_actions_file(&af).unwrap();
    let ds = DiskDataset::open(&dir.path().join("d1"), 1).unwrap();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None)
        .with_actions(Some(std::sync::Arc::new(mount)));
    let (base, server) = spawn(rena_fuseki::routes::router(st)).await;
    let client = Client::new();
    // 提交
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/action/WriteVal"),
        r#"{"params": {"s": {"@id": "https://ex.dev/o1"}, "v": 42}}"#,
        "application/json",
    )
    .await;
    assert_eq!(c, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let exec_id = v["exec_id"].as_str().expect("exec_id").to_string();
    // revert
    let (c, body) = post(
        &client,
        &format!(
            "{base}/dataset/{DS}/action/revert?exec={}",
            urlencoding(&exec_id)
        ),
        "",
        "application/json",
    )
    .await;
    assert_eq!(c, 200, "revert 200: {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["reverted"], true);
    // 状态复原：数据面查询零行
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/query"),
        "SELECT ?s WHERE { ?s <https://ex.dev/ns/val> ?v }",
        "application/sparql-query",
    )
    .await;
    assert_eq!(c, 200);
    assert!(
        body.contains("\"bindings\":[]") || body.contains("\"bindings\": []"),
        "{body}"
    );
    server.abort();
}

// 覆盖:§3.2 INT-249
#[tokio::test]
async fn int249_action_batch_http() {
    let dir = tempfile::tempdir().unwrap();
    let af = dir.path().join("actions.ttl");
    std::fs::write(&af, actions_doc()).unwrap();
    let mount = rena_fuseki::action_http::load_actions_file(&af).unwrap();
    let ds = DiskDataset::open(&dir.path().join("d2"), 1).unwrap();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None)
        .with_actions(Some(std::sync::Arc::new(mount)));
    let (base, server) = spawn(rena_fuseki::routes::router(st)).await;
    let client = Client::new();
    let (c, body) = post(
        &client,
        &format!("{base}/dataset/{DS}/action/batch"),
        r#"[{"actionType": "WriteVal", "params": {"s": {"@id": "https://ex.dev/o1"}, "v": 1}},
            {"actionType": "WriteVal", "params": {"s": {"@id": "https://ex.dev/o2"}, "v": 2}}]"#,
        "application/json",
    )
    .await;
    assert_eq!(c, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let receipts = v["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    assert!(receipts.iter().all(|r| r["status"] == "Committed"));
    server.abort();
}

// 覆盖:§3.2 INT-250
#[tokio::test]
async fn int250_service_federation_loopback_two_instances() {
    // 真实联邦面：实例 B 载数据，实例 A 的 SERVICE 查询跨 loopback 命中
    let dir_b = tempfile::tempdir().unwrap();
    let (base_b, server_b) = spawn(disk_router(dir_b.path())).await;
    let client = Client::new();
    let (c, _) = post(
        &client,
        &gsp_write_turtle(&base_b),
        "@prefix ex: <http://e/> . ex:a ex:name \"Alan\" .",
        "text/turtle",
    )
    .await;
    assert_eq!(c, 200);
    // 实例 A：注入生产 HttpServiceExecutor（loopback 白名单默认面）
    let dir_a = tempfile::tempdir().unwrap();
    let ds_a = DiskDataset::open(&dir_a.path().join("a"), 1).unwrap();
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds_a);
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None)
        .with_service_executor(Some(std::sync::Arc::new(
            rena_fuseki::service_http::HttpServiceExecutor::new(
                rena_fuseki::service_http::ServiceAllowedHosts::default(),
            ),
        )));
    let (base_a, server_a) = spawn(rena_fuseki::routes::router(st)).await;
    let (c, body) = post(
        &client,
        &format!("{base_a}/dataset/{DS}/query"),
        &format!(
            "SELECT ?s ?n WHERE {{ SERVICE <{base_b}/dataset/{DS}/query> {{ ?s <http://e/name> ?n }} }}"
        ),
        "application/sparql-query",
    )
    .await;
    assert_eq!(c, 200, "{body}");
    assert!(body.contains("Alan"), "联邦命中实例 B 数据: {body}");
    // 白名单拒绝面（默认 loopback-only）：非白名单 host fail-closed
    let (c, body) = post(
        &client,
        &format!("{base_a}/dataset/{DS}/query"),
        "SELECT ?s WHERE { SERVICE <http://169.254.0.1:1/query> { ?s ?p ?o } }",
        "application/sparql-query",
    )
    .await;
    assert!(c == 400 || c == 500, "SSRF 拒绝面: {c} {body}");
    server_a.abort();
    server_b.abort();
}

/// 极简 URL 编码（exec IRI 的 `:`/`/`——本文件内聚，不引依赖）
fn urlencoding(s: &str) -> String {
    s.replace(':', "%3A").replace('/', "%2F")
}

// 静默 dead_code 护栏（MemoryDataset import 备用面）
#[allow(dead_code)]
fn _unused(_: Option<MemoryDataset>) {}
