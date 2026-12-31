//! 批 AB（rena-server 骨架·其一：auth 面，ADR-AB1/AB2）集成锁。
//!
//! INT-112~117：启用态 401/WWW-Authenticate、对凭证放行（query/GSP/admin 三面）、
//! 探活豁免（双拼写）、多用户、禁用态全开放（回归面）。策略 = rena-server
//! BasicAuthUsers（常量时间比较单元锁在 rena-server 内）。

use rena_fuseki::build_router_with_auth_options;
use rena_server::BasicAuthUsers;
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Arc;

/// 进程内 HTTP 服务（rena-fuseki tests/common::spawn 同款——NO_PROXY 内建守卫：
/// Windows 系统代理劫持 127.0.0.1 → 502，批 S2 收口形态）
async fn spawn(app: axum::Router) -> String {
    if std::env::var("NO_PROXY").is_err() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn auth_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let policy = BasicAuthUsers::from_pairs(&[
        ("admin".to_string(), "s3cret".to_string()),
        ("reader".to_string(), "r1".to_string()),
    ]);
    build_router_with_auth_options(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        Some(Arc::new(policy)),
    )
}

fn bare_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router(datasets)
}

async fn seeded_auth_base() -> String {
    // 认证态 + 一条数据（query 断言用）
    let base = spawn(auth_app()).await;
    let client = reqwest::Client::new();
    client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("admin", Some("s3cret"))
        .header("Content-Type", "text/turtle")
        .body("<urn:a:1> <urn:b:1> <urn:c:1> .")
        .send()
        .await
        .unwrap();
    base
}

// 覆盖：测试设计批 AB 段 INT-112（无凭证 401 + WWW-Authenticate 挑战头）
#[tokio::test]
async fn int112_auth_missing_401_with_challenge() {
    let base = seeded_auth_base().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT * WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "无 Authorization 头 → 401");
    let www = resp
        .headers()
        .get("WWW-Authenticate")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(www.starts_with("Basic realm="), "RFC 7617 挑战头：{www}");
}

// 覆盖：测试设计批 AB 段 INT-113（对凭证放行三面：query / GSP / admin）
#[tokio::test]
async fn int113_auth_valid_credentials_pass_all_surfaces() {
    let base = seeded_auth_base().await;
    let client = reqwest::Client::new();
    // query 面
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("admin", Some("s3cret"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "query 对凭证 200");
    // GSP 面（错密码对照 401）
    let resp = client
        .post(format!("{base}/dataset/default/data?default"))
        .basic_auth("admin", Some("wrong"))
        .header("Content-Type", "text/turtle")
        .body("<urn:a:2> <urn:b:2> <urn:c:2> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "GSP 错密码 401");
    // admin 面需工厂——用禁用工厂态的 400 对照（认证先于业务校验）
    let resp = client
        .post(format!("{base}/$/datasets?dbName=x&dbType=mem"))
        .basic_auth("reader", Some("r1"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "admin 对凭证到达业务层（400 = 未装配工厂，非 401）"
    );
    let resp = client
        .post(format!("{base}/$/datasets?dbName=x&dbType=mem"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "admin 无凭证 401");
}

// 覆盖：测试设计批 AB 段 INT-114（探活豁免：/$/health、/$/ping、/dataset/$/ping）
#[tokio::test]
async fn int114_health_endpoints_exempt() {
    let base = spawn(auth_app()).await;
    let client = reqwest::Client::new();
    for path in ["/$/health", "/$/ping", "/dataset/$/ping"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "探活豁免 {path}");
    }
    // 对照：其余路径仍保护
    let resp = client.get(format!("{base}/$/server")).send().await.unwrap();
    assert_eq!(resp.status(), 401, "/$/server 受保护");
}

// 覆盖：测试设计批 AB 段 INT-115（多用户：第二凭证放行）
#[tokio::test]
async fn int115_second_user_passes() {
    let base = spawn(auth_app()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .basic_auth("reader", Some("r1"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "第二用户 reader:r1 放行");
}

// 覆盖：测试设计批 AB 段 INT-116（禁用态全开放——缺省装配零破坏回归锚）
#[tokio::test]
async fn int116_disabled_auth_fully_open() {
    let base = spawn(bare_app()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "禁用态（build_router 缺省）无凭证可查");
    let resp = client.get(format!("{base}/$/server")).send().await.unwrap();
    assert_eq!(resp.status(), 200, "禁用态 /$/server 开放");
}

// 覆盖：测试设计批 AB 段 INT-117（ui 资产面在启用态受保护）
#[tokio::test]
async fn int117_ui_protected_when_enabled() {
    let base = spawn(auth_app()).await;
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/ui")).send().await.unwrap();
    assert_eq!(resp.status(), 401, "/ui 在启用态受保护（验收台不外暴）");
}
