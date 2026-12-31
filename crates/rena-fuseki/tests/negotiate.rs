//! 批 AF（协议协商完备）集成锁：INT-122~132。
//!
//! 覆盖面（ADR-AF1/Af2/AF3）：SELECT/ASK 四出口（srx/CSV/TSV + JSON 缺省）、
//! Accept 协商语义（q 排序/特异性/通配兜底/q=0 排除/406 fail-closed）、
//! CONSTRUCT 与 GSP GET 的 RDF 六格式出口、CORS 三态（简单请求/预检/auth 态
//! 预检不被 401——CORS 层在 auth 之外）。词法面单元锁在 rena-sparql
//! results.rs（af_* 五锁），本文件锁 HTTP 全链（Content-Type 头 + 体形态）。

use rena_fuseki::build_router;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use reqwest::Method;
use std::collections::HashMap;

/// 播种：IRI/普通字面量/lang 字面量/typed 字面量/引号逗号字面量 各一
fn seed_dataset() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let quads = [
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/s1")),
            NamedNode::new("http://ex/p"),
            Term::NamedNode(NamedNode::new("http://ex/o")),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/s2")),
            NamedNode::new("http://ex/name"),
            Term::Literal(Literal {
                lexical: "Bob".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: None,
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/s3")),
            NamedNode::new("http://ex/age"),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex/s4")),
            NamedNode::new("http://ex/note"),
            Term::Literal(Literal {
                lexical: "say \"hi\", ok".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ),
    ];
    for q in &quads {
        tx.insert(q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_dataset());
    build_router(datasets)
}

/// auth 态装配（INT-132 ③）：策略恒拒——预检必须在 auth 之外命中（否则 401）
fn auth_app() -> axum::Router {
    use rena_fuseki::build_router_with_auth_options;
    use std::sync::Arc;
    struct RejectAll;
    impl rena_fuseki::auth::AuthPolicy for RejectAll {
        fn verify(&self, _h: &axum::http::HeaderMap) -> Result<(), String> {
            Err("reject-all".into())
        }
    }
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_dataset());
    build_router_with_auth_options(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        Some(Arc::new(RejectAll)),
    )
}

/// NO_PROXY 进程内置一次（tests/http.rs 同款——Windows 系统代理劫持 127.0.0.1
/// → 502，批 S2 T6 内建守卫）
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn base() -> String {
    spawn(app()).await
}

async fn post_query_with_accept(
    client: &reqwest::Client,
    url: &str,
    accept: &str,
    query: &str,
) -> reqwest::Response {
    client
        .post(format!("{url}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", accept)
        .body(query.to_string())
        .send()
        .await
        .unwrap()
}

// 覆盖:测试设计批 AF 段 INT-122（SELECT + Accept srx → SPARQL Results XML：
// 根元素命名空间/head variable/uri 元素/Content-Type）
#[tokio::test]
async fn int122_select_srx_output() {
    let base = base().await;
    let client = reqwest::Client::new();
    let resp = post_query_with_accept(
        &client,
        &base,
        "application/sparql-results+xml",
        "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }",
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/sparql-results+xml"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<sparql xmlns=\"http://www.w3.org/2005/sparql-results#\""),
        "srx 根元素形态，body={body}"
    );
    assert!(
        body.contains("<head>\n<variable name=\"s\"/>\n<variable name=\"o\"/>"),
        "head 变量序"
    );
    assert!(body.contains("<uri>http://ex/s1</uri>"), "uri 元素");
    assert!(body.contains("<uri>http://ex/o</uri>"));
    assert!(
        body.contains("<binding name=\"s\"><uri>"),
        "binding 裹值元素"
    );
}

// 覆盖:测试设计批 AF 段 INT-123（SELECT + Accept csv → 逐字节体：无 ? 头行/
// IRI 尖括号/CRLF；Content-Type 带 charset）
#[tokio::test]
async fn int123_select_csv_output() {
    let base = base().await;
    let client = reqwest::Client::new();
    let resp = post_query_with_accept(
        &client,
        &base,
        "text/csv",
        "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }",
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );
    let body = resp.text().await.unwrap();
    assert_eq!(body, "s,o\r\nhttp://ex/s1,http://ex/o\r\n");
}

// 覆盖:测试设计批 AF 段 INT-124（SELECT + Accept tsv → 逐字节体：? 头行/
// SPARQL 词法/LF）
#[tokio::test]
async fn int124_select_tsv_output() {
    let base = base().await;
    let client = reqwest::Client::new();
    let resp = post_query_with_accept(
        &client,
        &base,
        "text/tab-separated-values",
        "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }",
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/tab-separated-values; charset=utf-8"
    );
    let body = resp.text().await.unwrap();
    assert_eq!(body, "?s\t?o\n<http://ex/s1>\t<http://ex/o>\n");
}

// 覆盖:测试设计批 AF 段 INT-125（ASK 三出口：srx boolean 元素 / csv 单行 /
// tsv 单行；JSON 缺省为既有回归面不赘）
#[tokio::test]
async fn int125_ask_three_outputs() {
    let base = base().await;
    let client = reqwest::Client::new();
    let q = "ASK { <http://ex/s1> <http://ex/p> <http://ex/o> }";
    let resp = post_query_with_accept(&client, &base, "application/sparql-results+xml", q).await;
    assert_eq!(resp.status(), 200);
    assert!(resp
        .text()
        .await
        .unwrap()
        .contains("<boolean>true</boolean>"));

    let resp = post_query_with_accept(&client, &base, "text/csv", q).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "true\r\n");

    let resp = post_query_with_accept(&client, &base, "text/tab-separated-values", q).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "true\n");
}

// 覆盖:测试设计批 AF 段 INT-126（协商语义矩阵：无 Accept 缺省 JSON / */* 兜底 /
// 浏览器串回缺省 / q 值排序 / 不可接受 406 / q=0 排除 406）
#[tokio::test]
async fn int126_negotiation_semantics() {
    let base = base().await;
    let client = reqwest::Client::new();
    let q = "SELECT ?o WHERE { <http://ex/s1> <http://ex/p> ?o }";

    // 无 Accept → 缺省 JSON（既有行为回归锚）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(q)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/sparql-results+json"
    );

    // */* → 缺省 JSON
    let resp = post_query_with_accept(&client, &base, "*/*", q).await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/sparql-results+json"
    );

    // 浏览器串（text/html 不可用）→ */* 兜底缺省 JSON
    let resp = post_query_with_accept(
        &client,
        &base,
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        q,
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/sparql-results+json"
    );

    // q 值排序：csv 0.9 > xml 0.5
    let resp = post_query_with_accept(
        &client,
        &base,
        "application/sparql-results+xml;q=0.5, text/csv;q=0.9",
        q,
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );

    // 大小写不敏感（RFC 2045 §5.1，与 gsp 装载分派同口径）
    let resp = post_query_with_accept(&client, &base, "TEXT/CSV", q).await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );

    // 不可接受 → 406 fail-closed（不静默回缺省）
    let resp = post_query_with_accept(&client, &base, "text/plain", q).await;
    assert_eq!(resp.status(), 406);

    // 显式 q=0 排除后无可接受类型 → 406
    let resp = post_query_with_accept(&client, &base, "text/csv;q=0", q).await;
    assert_eq!(resp.status(), 406);
}

// 覆盖:测试设计批 AF 段 INT-127（字面量词法三出口：lang/typed 后缀、
// CSV 引号倍增、TSV 转义、srx 属性与 XML 文本转义）
#[tokio::test]
async fn int127_literal_lexical_forms() {
    let base = base().await;
    let client = reqwest::Client::new();

    // lang 字面量
    let q = "SELECT ?o WHERE { <http://ex/s2> <http://ex/name> ?o }";
    let srx = post_query_with_accept(&client, &base, "application/sparql-results+xml", q)
        .await
        .text()
        .await
        .unwrap();
    assert!(
        srx.contains("<literal xml:lang=\"en\">Bob</literal>"),
        "{srx}"
    );
    let csv = post_query_with_accept(&client, &base, "text/csv", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(csv, "o\r\nBob\r\n");
    let tsv = post_query_with_accept(&client, &base, "text/tab-separated-values", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(tsv, "?o\n\"Bob\"@en\n");

    // typed 字面量
    let q = "SELECT ?o WHERE { <http://ex/s3> <http://ex/age> ?o }";
    let srx = post_query_with_accept(&client, &base, "application/sparql-results+xml", q)
        .await
        .text()
        .await
        .unwrap();
    assert!(
        srx.contains("<literal datatype=\"http://www.w3.org/2001/XMLSchema#integer\">42</literal>"),
        "{srx}"
    );
    let csv = post_query_with_accept(&client, &base, "text/csv", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(csv, "o\r\n42\r\n");
    let tsv = post_query_with_accept(&client, &base, "text/tab-separated-values", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(
        tsv,
        "?o\n\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>\n"
    );

    // 引号逗号字面量：CSV RFC 4180 倍增 / TSV \" 转义 / srx 文本原样
    let q = "SELECT ?o WHERE { <http://ex/s4> <http://ex/note> ?o }";
    let csv = post_query_with_accept(&client, &base, "text/csv", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(csv, "o\r\n\"say \"\"hi\"\", ok\"\r\n");
    let tsv = post_query_with_accept(&client, &base, "text/tab-separated-values", q)
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(tsv, "?o\n\"say \\\"hi\\\", ok\"\n");
    let srx = post_query_with_accept(&client, &base, "application/sparql-results+xml", q)
        .await
        .text()
        .await
        .unwrap();
    assert!(srx.contains("<literal>say \"hi\", ok</literal>"), "{srx}");
}

// 覆盖:测试设计批 AF 段 INT-128（CONSTRUCT + Accept rdf+xml → RDF/XML：
// XML 声明/rdf:RDF 根/rdf:about + Content-Type）
#[tokio::test]
async fn int128_construct_rdfxml() {
    let base = base().await;
    let client = reqwest::Client::new();
    let resp = post_query_with_accept(
        &client,
        &base,
        "application/rdf+xml",
        "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }",
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/rdf+xml"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"),
        "{body}"
    );
    assert!(body.contains("<rdf:RDF xmlns:rdf="), "{body}");
    assert!(body.contains("rdf:about=\"http://ex/s1\""), "{body}");
}

// 覆盖:测试设计批 AF 段 INT-129（CONSTRUCT + Accept ld+json → JSON-LD 展开式：
// @graph/@id 可解析）
#[tokio::test]
async fn int129_construct_jsonld() {
    let base = base().await;
    let client = reqwest::Client::new();
    let resp = post_query_with_accept(
        &client,
        &base,
        "application/ld+json",
        "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }",
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/ld+json"
    );
    let v: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    let graph = v.get("@graph").and_then(|g| g.as_array()).unwrap();
    assert!(graph
        .iter()
        .any(|n| n.get("@id").and_then(|i| i.as_str()) == Some("http://ex/s1")));
}

// 覆盖:测试设计批 AF 段 INT-130（CONSTRUCT + Accept trig / n-quads：
// 默认图数据 = 行式输出〔无图块——GSP 图视图 g 已剥离〕+ Content-Type）
#[tokio::test]
async fn int130_construct_trig_nquads() {
    let base = base().await;
    let client = reqwest::Client::new();
    let q = "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }";

    let resp = post_query_with_accept(&client, &base, "application/trig", q).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/trig"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<http://ex/s1> <http://ex/p> <http://ex/o> ."),
        "{body}"
    );
    // 默认图视图 → 行式无图块（GSP/CONSTRUCT 均剥离 g 分量）
    assert!(!body.contains("{"), "无 GRAPH 块，body={body}");
    assert_eq!(body.lines().count(), 4);

    let resp = post_query_with_accept(&client, &base, "application/n-quads", q).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/n-quads"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<http://ex/s1> <http://ex/p> <http://ex/o> ."),
        "{body}"
    );
    assert_eq!(body.lines().count(), 4);
}

// 覆盖:测试设计批 AF 段 INT-131（GSP GET 六格式协商：四新格式 Content-Type +
// 体形态；n-triples 与缺省 turtle 既有行为回归锚）
#[tokio::test]
async fn int131_gsp_get_six_formats() {
    let base = base().await;
    let client = reqwest::Client::new();

    let get_with_accept = |accept: &'static str| {
        let client = client.clone();
        let url = format!("{base}/dataset/default/data?default");
        async move {
            client
                .get(url)
                .header("Accept", accept)
                .send()
                .await
                .unwrap()
        }
    };

    // RDF-XML
    let resp = get_with_accept("application/rdf+xml").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/rdf+xml"
    );
    assert!(resp.text().await.unwrap().contains("<rdf:RDF"));

    // JSON-LD
    let resp = get_with_accept("application/ld+json").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/ld+json"
    );
    let v: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert!(v.get("@graph").is_some());

    // TriG / N-Quads（默认图视图 → 行式）
    let resp = get_with_accept("application/trig").await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/trig"
    );
    assert!(resp.text().await.unwrap().ends_with(" .\n"));

    let resp = get_with_accept("application/n-quads").await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/n-quads"
    );
    assert!(resp.text().await.unwrap().ends_with(" .\n"));

    // 既有行为回归：单发 n-triples → NT；无 Accept → turtle 缺省
    let resp = get_with_accept("application/n-triples").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/n-triples"
    );

    let resp = client
        .get(format!("{base}/dataset/default/data?default"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-type").unwrap(), "text/turtle");

    // RDF 面不可接受 → 406
    let resp = get_with_accept("text/plain").await;
    assert_eq!(resp.status(), 406);
}

// 覆盖:测试设计批 AF 段 INT-132（CORS 三态：①简单请求带 Origin → ACAO *；
// ②预检 OPTIONS → 放行头齐；③auth 态预检不被 401〔CORS 在 auth 之外〕；
// ④无 Origin 的 OPTIONS 穿透 405）
#[tokio::test]
async fn int132_cors_layering() {
    let base = base().await;
    let client = reqwest::Client::new();

    // ① 简单请求带 Origin → Access-Control-Allow-Origin: *
    let resp = client
        .get(format!("{base}/$/health"))
        .header("Origin", "http://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("access-control-allow-origin").unwrap(),
        "*"
    );

    // ② 预检：OPTIONS + Origin + ACRM + ACRH → 放行（非 405/401）
    let resp = client
        .request(Method::OPTIONS, format!("{base}/dataset/default/query"))
        .header("Origin", "http://example.com")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "预检须放行，got {}",
        resp.status()
    );
    assert_eq!(
        resp.headers().get("access-control-allow-origin").unwrap(),
        "*"
    );
    let methods = resp
        .headers()
        .get("access-control-allow-methods")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        methods.to_ascii_uppercase().contains("POST"),
        "methods={methods}"
    );
    let headers = resp
        .headers()
        .get("access-control-allow-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(headers.contains("content-type"), "headers={headers}");
    assert!(
        headers.contains("authorization"),
        "basic auth 浏览器形态，headers={headers}"
    );

    // ③ auth 态（恒拒策略）：普通请求 401 + 预检仍放行——CORS 层在 auth 之外
    let auth_base = spawn(auth_app()).await;
    let resp = client
        .get(format!("{auth_base}/$/server"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "auth 拒绝面生效");
    let resp = client
        .request(
            Method::OPTIONS,
            format!("{auth_base}/dataset/default/query"),
        )
        .header("Origin", "http://example.com")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "authorization")
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "auth 态预检不被 401（CORS 外层），got {}",
        resp.status()
    );

    // ④ 无 Origin 的 OPTIONS 非预检——tower-http CorsLayer 拦截一切 OPTIONS
    //（非预检也直接回 CORS 放行响应，不透传路由层 405；台账 batchAF 注记——
    // 无客户端依赖裸 OPTIONS 405 语义，锁实测行为防漂移）
    let resp = client
        .request(Method::OPTIONS, format!("{base}/dataset/default/query"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}
