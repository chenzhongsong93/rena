//! 深审 C-1 HTTP 回归：四个未认证端点（/query、/update、GSP /data、/shacl）
//! 对深嵌套输入必须返回 4xx 而非进程级栈溢出打挂（Windows 下栈溢出非 panic
//! 不可捕获——修复前 400 字节级输入即打挂整个 server 进程）。
//!
//! 库级防护见 rena-sparql/tests/depth_limit.rs 与 rena-rdf/tests/depth_limit.rs；
//! 本文件锁 HTTP 层端到端：解析器 Parse Err 经各端点错误映射出 4xx，服务存活
//! （每个用例在深输入后再发一次正常请求证明进程未死）。

use rena_fuseki::build_router;
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Once;

/// NO_PROXY 进程内置一次（rena e2e.rs / serve_disk_recovery.rs 同例）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 进程内服务请求被劫持返 502（批 S T5 零退化轮实测复现——本文件四用例期望 400
/// 得 502）；任何 reqwest Client 构建前一次性写入，edition=2021 下 set_var 为
/// 安全 fn，写入值恒定无并发竞争。
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 空 dataset 装配（解析期即拒绝，无需播种数据）
fn app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    build_router(datasets)
}

async fn spawn(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// 服务存活探针：深输入攻击后正常请求仍 200/204，证明进程未被打挂
async fn assert_alive(client: &reqwest::Client, base: &str) {
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }".to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "攻击后服务须存活（进程未栈溢出）");
}

/// 600 层嵌套组的 SELECT 查询（深审实证：200 层即打挂 tokio worker）
fn deep_select() -> String {
    format!(
        "SELECT * WHERE {}{}{}",
        "{ ".repeat(600),
        "}".repeat(600),
        ""
    )
}

#[tokio::test]
async fn c1_http_query_deep_nesting_400_not_crash() {
    ensure_no_proxy();
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(deep_select())
        .send()
        .await
        .unwrap();
    // Parse → 400（routes.rs query_error_response：Parse/Unsupported → BAD_REQUEST）
    assert_eq!(resp.status(), 400, "深嵌套 /query 须 400 非进程死");
    assert_alive(&client, &base).await;
}

#[tokio::test]
async fn c1_http_update_insert_where_deep_nesting_400_not_crash() {
    ensure_no_proxy();
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 深审实证：INSERT...WHERE 同崩（DELETE WHERE 不崩——QuadPat 无嵌套组，
    // 反证崩溃点在 GroupGraphPattern 递归，修复点同口径覆盖）
    let u = format!(
        "INSERT {{ ?s ?p ?o }} WHERE {}{}",
        "{ ".repeat(600),
        "}".repeat(600)
    );
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body(u)
        .send()
        .await
        .unwrap();
    // update_http：Parse → BAD_REQUEST
    assert_eq!(resp.status(), 400, "深嵌套 /update 须 400 非进程死");
    assert_alive(&client, &base).await;
}

#[tokio::test]
async fn c1_http_gsp_put_turtle_deep_collection_400_not_crash() {
    ensure_no_proxy();
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 深审实证：Turtle `(`×400 嵌套集合打挂 GSP /data 端点
    let body = format!(
        "<http://ex/s> <http://ex/p> {}{} .",
        "(".repeat(600),
        ")".repeat(600)
    );
    let resp = client
        .put(format!("{base}/dataset/default/data?default"))
        .header("Content-Type", "text/turtle")
        .body(body)
        .send()
        .await
        .unwrap();
    // gsp.rs parse_body：RdfError → (BAD_REQUEST, "RDF parse: ...")
    assert_eq!(resp.status(), 400, "GSP PUT 深集合须 400 非进程死");
    assert_alive(&client, &base).await;
}

#[tokio::test]
async fn c1_http_shacl_deep_collection_shapes_400_not_crash() {
    ensure_no_proxy();
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 深审实证：/shacl shapes 深集合同病；修复后 shapes 解析 Parse Err。
    // 错误映射：shacl_http.rs 解析阶段 RdfError → 400 BAD_REQUEST（与 GSP 同口径；
    // 注意非 422——422 是「校验出违例报告」语义，解析失败在进校验器之前）
    let body = format!(
        "<http://ex/s> <http://ex/p> {}{} .",
        "(".repeat(600),
        ")".repeat(600)
    );
    let resp = client
        .post(format!("{base}/dataset/default/shacl"))
        .header("Content-Type", "text/turtle")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "/shacl 深集合 shapes 须 400 非进程死");
    assert_alive(&client, &base).await;
}
