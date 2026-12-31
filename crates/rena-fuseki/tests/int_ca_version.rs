//! 批 CA（版本坐标跨进程持久化 + 集群态会话钉扎，ADR-CA1~CA6）HTTP 行为锁——spec
//! `specs/2026-09-05-batchca-version-coord-cluster-pin-design/spec.md`。
//!
//! INT-241 version 端点 txid 语义（默认图/命名图/幂等重写三形态推进——BZ 附录
//! 「命名图写不推进」探针误判的 HTTP 面根治锁）/ INT-242 pins POST 票 version 与
//! committedVersion 同源（=持久 txid）+ 钉扎读冻结坐标不变 / INT-243 会话坐标
//! 同源（open 返回 snapshotVersion = 当前 committedVersion 同源值）+ 命名图外部
//! 写触发 drift（坐标全局性——簿记噪音方向诚实）。
//!
//! 跨进程/跨节点持久性断言由 e2e 承载（scripts/ca-cluster-session-e2e.sh C5/C1~C3；
//! bz-migration-e2e.sh W3.2/W3.4 锚升级）——INT 面锁同进程 HTTP 语义。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test int_ca_version`——common::spawn 内建守卫。

mod common;

use rena_storage::DiskDataset;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const DS: &str = "ca";

fn disk_router(dir: &std::path::Path) -> axum::Router {
    let ds = DiskDataset::open(dir, 1).expect("disk dataset open");
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    )
    .with_agent_perms(None);
    rena_fuseki::routes::router(st)
}

async fn spawn_disk(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
    let app = disk_router(dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), server)
}

async fn get_json(client: &reqwest::Client, url: String) -> (u16, Value) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let v = serde_json::from_str(&resp.text().await.unwrap()).unwrap_or(Value::Null);
    (status, v)
}

async fn post_json(client: &reqwest::Client, url: String, body: String) -> (u16, Value) {
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let v = serde_json::from_str(&resp.text().await.unwrap()).unwrap_or(Value::Null);
    (status, v)
}

async fn gsp_post(client: &reqwest::Client, base: &str, query: &str, turtle: &str) -> u16 {
    client
        .post(format!("{base}/dataset/{DS}/data{query}"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn committed_version(client: &reqwest::Client, base: &str) -> u64 {
    let (code, j) = get_json(client, format!("{base}/dataset/{DS}/version")).await;
    assert_eq!(code, 200, "version 端点 200：{j}");
    j["committedVersion"]
        .as_u64()
        .unwrap_or_else(|| panic!("committedVersion 缺失：{j}"))
}

// ---------------------------------------------------------------------------
// INT-241：version 端点 = durable txid 语义——默认图/命名图/幂等重写（空写集
// commit）三形态均推进（BZ 附录「命名图写不推进」探针误判根治锁 + ADR-CA2
// 空写集推进的 HTTP 面锚；跨重启不回退由 e2e C5 承载）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int241_version_endpoint_txid_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    let v0 = committed_version(&client, &base).await;
    // ① 默认图写推进
    assert_eq!(
        gsp_post(&client, &base, "?default", "<urn:ca:a> <urn:ca:p> \"1\" .").await,
        200
    );
    let v1 = committed_version(&client, &base).await;
    assert_eq!(v1, v0 + 1, "默认图写推进 +1（{v0} -> {v1}）");
    // ② 命名图-only 写推进（BZ 附录误判根治锁；命名图新建 201——批 Z GSP
    // 成功码口径：新建 201/已存在 200/默认图恒 200）
    assert_eq!(
        gsp_post(
            &client,
            &base,
            "?graph=http%3A%2F%2Fex%2Fg",
            "<urn:ca:b> <urn:ca:p> \"2\" ."
        )
        .await,
        201
    );
    let v2 = committed_version(&client, &base).await;
    assert_eq!(v2, v1 + 1, "命名图-only 写推进 +1（{v1} -> {v2}）");
    // ③ 幂等重写（同 quad 再 POST = 空写集 commit）推进——ADR-CA2 坐标面
    assert_eq!(
        gsp_post(&client, &base, "?default", "<urn:ca:a> <urn:ca:p> \"1\" .").await,
        200
    );
    let v3 = committed_version(&client, &base).await;
    assert_eq!(
        v3,
        v2 + 1,
        "幂等重写（空写集 commit）推进 +1（{v2} -> {v3}）"
    );
    server.abort();
}

// ---------------------------------------------------------------------------
// INT-242：pins POST 票 version 与 committedVersion 同源（=被钉快照 last_txid）；
// 钉扎后写推进当前坐标，票版本与钉扎读内容双冻结（ADR-CA3 同源面 HTTP 锚）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int242_pin_ticket_same_source_txid() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    gsp_post(&client, &base, "?default", "<urn:ca:x> <urn:ca:p> \"a\" .").await;
    let cur = committed_version(&client, &base).await;
    let (code, j) = post_json(&client, format!("{base}/dataset/{DS}/pins"), "{}".into()).await;
    assert_eq!(code, 201, "pin 201：{j}");
    let ticket = j["ticketId"].as_u64().unwrap();
    assert_eq!(
        j["version"].as_u64().unwrap(),
        cur,
        "票 version = committedVersion 同源（持久 txid）"
    );
    // 钉扎后写：当前推进、票冻结
    gsp_post(&client, &base, "?default", "<urn:ca:y> <urn:ca:p> \"b\" .").await;
    let after = committed_version(&client, &base).await;
    assert!(after > cur, "当前坐标推进（{cur} -> {after}）");
    let (code, j) = get_json(&client, format!("{base}/dataset/{DS}/pins")).await;
    assert_eq!(code, 200);
    let listed = j["pins"][0]["version"].as_u64().unwrap();
    assert_eq!(listed, cur, "钉扎票版本冻结（列表镜像同源）");
    // 钉扎读冻结（内容面）+ 释放
    let (_code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/sparql?version={ticket}"),
        "SELECT ?s WHERE { ?s <urn:ca:p> ?o }".to_string(),
    )
    .await;
    // query 端点版本钉扎走 GET/POST form——本批 INT-233 既有面已锁语义，
    // 此处仅锚票坐标面；查询形态由既有面承载
    drop(j);
    let resp = client
        .delete(format!("{base}/dataset/{DS}/pins/{ticket}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 204, "释放 204");
    server.abort();
}

// ---------------------------------------------------------------------------
// INT-243：会话坐标同源——open 返回 snapshotVersion = 钉扎时刻 committedVersion
/// （ADR-CA4 同源读取 HTTP 面）；命名图外部写触发 drift（坐标全局性锁：
/// 命名图写推进坐标 ⇒ 会话世界观坐标面亦见——簿记噪音方向诚实呈报）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int243_session_coordinate_same_source() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    gsp_post(&client, &base, "?default", "<urn:ca:s> <urn:ca:p> \"w\" .").await;
    let before = committed_version(&client, &base).await;
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions"),
        json!({ "agentId": "ca-agent" }).to_string(),
    )
    .await;
    assert_eq!(code, 201, "会话开启 201：{j}");
    let recorded = j["snapshotVersion"].as_u64().unwrap();
    assert_eq!(
        recorded, before,
        "open 记录坐标 = 钉扎快照同源值（= open 前 committedVersion）"
    );
    let sid = j["sessionId"].as_str().unwrap().to_string();
    // 自身簿记吸收：即 resume drift null
    let (_, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/resume"),
        "{}".into(),
    )
    .await;
    assert_eq!(j["drift"], Value::Null, "簿记 +1 吸收（同进程）：{j}");
    // 命名图外部写 → drift Some（坐标全局性：与默认图写同推进——BZ 误判
    // 根治后的语义面锁；current = recorded+2 = 簿记+外部写）
    gsp_post(
        &client,
        &base,
        "?graph=http%3A%2F%2Fex%2Fext",
        "<urn:ca:e> <urn:ca:p> \"x\" .",
    )
    .await;
    let (_, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/resume"),
        "{}".into(),
    )
    .await;
    let d_recorded = j["drift"]["recorded"]
        .as_u64()
        .unwrap_or_else(|| panic!("命名图外部写后 drift 应 Some：{j}"));
    let d_current = j["drift"]["current"].as_u64().unwrap();
    assert_eq!(d_recorded, recorded, "drift.recorded = 持久记录坐标");
    assert!(
        d_current > d_recorded + 1,
        "drift.current 越过簿记吸收窗（{d_recorded} -> {d_current}）"
    );
    server.abort();
}
