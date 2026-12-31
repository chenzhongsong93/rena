//! rena-fuseki HTTP 端点测试（测试设计 §2.6 FSK 段；接口文档 §1.1 / §错误码）
//!
//! 批 H T2（ADR-H2，Debt #8 清偿）：HTTP SELECT 已从 P0 冻结路径
//! （parse_select + execute_select）切到 Algebra 管线
//! （parse_query + translate + execute_query）——变量谓语/Property Path 经 HTTP 不再
//! 400（fsk021 断言翻转）；P0 冻结路径 crate 内保留不删（rena integration.rs 仍消费）。

use rena_fuseki::build_router;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use serde_json::{json, Value};
use std::collections::HashMap;

/// 具体谓语查询（变量谓语翻转后亦可用——fsk021 系列锁定，批 H T2）
const QUERY: &str = "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }";

fn seed_dataset() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("http://ex/s")),
        NamedNode::new("http://ex/p"),
        Term::NamedNode(NamedNode::new("http://ex/o")),
    ))
    .unwrap();
    tx.commit().unwrap();
    ds
}

fn app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_dataset());
    build_router(datasets)
}

/// NO_PROXY 进程内置一次（disk_http.rs / depth_limit_http.rs / rena e2e.rs 同例）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 进程内服务请求被劫持返 502（批 S2 T6 零退化轮实测复现）；全部测试经 spawn
/// 收口后建 reqwest Client（env 于 Client 构建期读取）。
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

/// fsk021 系列播种/起服务样板 helper（批 H T2 审查 M-5）：
/// 按 (s, o) 对播种 `<http://ex/p>` 谓语数据集并起 HTTP 服务
async fn spawn_seeded(pairs: &[(&str, &str)]) -> String {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, o) in pairs {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("http://ex/{s}"))),
            NamedNode::new("http://ex/p"),
            Term::NamedNode(NamedNode::new(format!("http://ex/{o}"))),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), ds);
    spawn(build_router(datasets)).await
}

fn post_query(client: &reqwest::Client, url: &str, query: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Content-Type", "application/sparql-query")
        .body(query.to_string())
}

// 覆盖:测试设计§2.6 FSK-001（双路径等价：/dataset/{ds}/query 与 /dataset/{ds}/sparql 同 handler 行为一致）
#[tokio::test]
async fn fsk001_dual_path_query_and_sparql_equivalent() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let mut bodies = Vec::new();
    for path in ["/dataset/default/query", "/dataset/default/sparql"] {
        let resp = post_query(&client, &format!("{base}{path}"), QUERY)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{path}");
        bodies.push(resp.json::<Value>().await.unwrap());
    }
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(
        bodies[0]["results"]["bindings"].as_array().unwrap().len(),
        1
    );
}

// 覆盖:测试设计§2.6 FSK-013（GET query 参数与 POST 两形态等价：sparql-query 裸体 / form-urlencoded）
#[tokio::test]
async fn fsk013_get_param_and_post_body_equivalent() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");

    let post = post_query(&client, &url, QUERY).send().await.unwrap();
    assert_eq!(post.status(), 200);
    let post_json = post.json::<Value>().await.unwrap();

    let get = client
        .get(&url)
        .query(&[("query", QUERY)])
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 200);
    let get_json = get.json::<Value>().await.unwrap();

    let form = client
        .post(&url)
        .form(&[("query", QUERY)])
        .send()
        .await
        .unwrap();
    assert_eq!(form.status(), 200);
    let form_json = form.json::<Value>().await.unwrap();

    assert_eq!(post_json, get_json);
    assert_eq!(post_json, form_json);
}

// 覆盖:测试设计§2.6 FSK-021（批 H T2 翻转后：变量谓语经 HTTP 正常执行——Debt #8 清偿；
// 语法错误 400 / dataset 404 / 缺参 400 保持）
#[tokio::test]
async fn fsk021_error_code_mapping() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");

    // SPARQL 语法错误 → 400（保持）
    let resp = post_query(&client, &url, "SELECT ?s WHERE")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // 翻转点：变量谓语不再 400 → 200 且绑定含 p 列且值正确（Debt #8 清偿）
    let resp = post_query(&client, &url, "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "变量谓语应走 Algebra 管线（Debt #8 清偿）"
    );
    let json: Value = resp.json().await.unwrap();
    assert_eq!(json["head"]["vars"], json!(["s", "p", "o"]));
    assert_eq!(
        json["results"]["bindings"][0]["p"]["value"],
        json!("http://ex/p")
    );

    // dataset 不存在 → 404（保持）
    let resp = post_query(&client, &format!("{base}/dataset/nope/query"), QUERY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // GET 完全无 query 参数 → 200 Service Description；显式空 ?query= → 400
    let resp = client.get(&url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let sd_body = resp.text().await.unwrap();
    assert!(sd_body.contains("http://www.w3.org/ns/sparql-service-description#Service"));

    let empty_resp = client.get(format!("{url}?query=")).send().await.unwrap();
    assert_eq!(empty_resp.status(), 400);
}

// 覆盖:测试设计§2.6 FSK-021 翻转（Property Path 经 HTTP 可用——批 D 能力 HTTP 解锁）
#[tokio::test]
async fn fsk021_property_path_over_http() {
    // 种链式数据 a->b->c，查询 a 经 p+ 可达节点
    let base = spawn_seeded(&[("a", "b"), ("b", "c")]).await;
    let client = reqwest::Client::new();
    let resp = post_query(
        &client,
        &format!("{base}/dataset/default/query"),
        "SELECT ?o WHERE { <http://ex/a> <http://ex/p>+ ?o }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "Property Path 应走 Algebra 管线");
    let json: Value = resp.json().await.unwrap();
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 2, "a 经 p+ 可达 b/c 两节点");
    // 批 H T2 审查 M-4：不只数行数，断言 ?o 具体值恰为 b/c
    let mut values: Vec<&str> = bindings
        .iter()
        .map(|b| b["o"]["value"].as_str().unwrap())
        .collect();
    values.sort_unstable();
    assert_eq!(values, ["http://ex/b", "http://ex/c"]);
}

// 覆盖:测试设计§2.6 FSK-021 翻转回归锁（SELECT 投影变量顺序翻转前后一致，ADR-H2 差异⑨）
#[tokio::test]
async fn fsk021_select_projection_order_preserved() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let resp = post_query(
        &client,
        &format!("{base}/dataset/default/query"),
        "SELECT ?o ?s WHERE { ?s <http://ex/p> ?o }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["head"]["vars"],
        json!(["o", "s"]),
        "投影序 = 查询书写序"
    );
}

// 覆盖:测试设计§2.6 FSK-021 翻转回归锁 + 评审 I-2（`SELECT *` 的 head.vars 展开语义：
// Algebra 路径 projection 恒 ["*"] 不裹 Project（translate.rs 不裹 Project 分支），直传会
// 产出 head.vars=["*"] 的 W3C 协议错误响应；vars 须从 AST pattern 收集——复用 parse_select
// 首现序同序逻辑，禁从结果行反推：空结果集零行即零变量信息，反推无解）
#[tokio::test]
async fn fsk021_select_star_head_vars() {
    // 种 2 三元组
    let base = spawn_seeded(&[("a", "b"), ("c", "d")]).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");

    // ①非空结果：head.vars == ["s","o"]（BGP 首次出现序，非 ["*"]）
    let resp = post_query(&client, &url, "SELECT * WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    assert_eq!(json["head"]["vars"], json!(["s", "o"]));
    assert_eq!(json["results"]["bindings"].as_array().unwrap().len(), 2);

    // ②空结果集（关键死角）：head.vars 仍为 ["s","o"]——锁 vars 来源是 AST 收集
    // 非结果行反推（空集用例恰是反推不可解的死角）
    let resp = post_query(&client, &url, "SELECT * WHERE { ?s <http://ex/absent> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["head"]["vars"],
        json!(["s", "o"]),
        "空结果集 head.vars 仍须来自 AST 收集"
    );
    assert!(json["results"]["bindings"].as_array().unwrap().is_empty());
}

// 覆盖:测试设计§2.6 FSK 响应格式（W3C sparql-results+json 原生，不套 ApiResponse——无 success/data/message 包装，红线 6）
#[tokio::test]
async fn fsk_response_w3c_native_no_api_response_wrapper() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let resp = post_query(&client, &format!("{base}/dataset/default/query"), QUERY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("application/sparql-results+json"),
        "content-type: {ct}"
    );
    let json: Value = resp.json().await.unwrap();
    assert!(json.get("head").is_some());
    assert!(json.get("results").is_some());
    assert!(json.get("success").is_none());
    assert!(json.get("data").is_none());
    assert!(json.get("message").is_none());
    assert_eq!(json["head"]["vars"], json!(["s", "o"]));
    assert_eq!(
        json["results"]["bindings"][0]["s"]["value"],
        json!("http://ex/s")
    );
}

// 覆盖:批 H T2 审查 I-1 回归锁（子查询 `SELECT *` 死角：parser 对内层 `SELECT *` 保留
// 字面 "*"（parser.rs），projection 直传会产出 head.vars=["*"] 且绑定数据被 vars 过滤
// 静默丢失；修复后 Subquery 投影含 `*` 时递归内层 query 做在域变量收集）
#[tokio::test]
async fn fsk021_subquery_select_star() {
    let base = spawn_seeded(&[("a", "b")]).await;
    let client = reqwest::Client::new();
    let resp = post_query(
        &client,
        &format!("{base}/dataset/default/query"),
        "SELECT * WHERE { { SELECT * WHERE { ?s <http://ex/p> ?o } } }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    // head.vars 为内层收集变量（非 ["*"]）
    assert_eq!(
        json["head"]["vars"],
        json!(["s", "o"]),
        "子查询 SELECT * 的 head.vars 须为内层在域变量收集"
    );
    // 绑定数据不丢失：s/o 绑定值在场
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["s"]["value"], json!("http://ex/a"));
    assert_eq!(bindings[0]["o"]["value"], json!("http://ex/b"));
}

// 覆盖:批 H T2 审查 M-1 回归锁（MINUS 右侧独有变量不进 head.vars——SPARQL 1.2 草案
// 明确排除 MINUS 右侧变量，Jena 同口径；右侧仅作剔除判定不产生在域绑定）
#[tokio::test]
async fn fsk021_minus_rhs_var_excluded() {
    let base = spawn_seeded(&[("a", "b")]).await;
    let client = reqwest::Client::new();
    let resp = post_query(
        &client,
        &format!("{base}/dataset/default/query"),
        "SELECT * WHERE { ?s <http://ex/p> ?o MINUS { ?s <http://ex/q> ?x } }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["head"]["vars"],
        json!(["s", "o"]),
        "MINUS 右侧独有变量 x 不得进 head.vars"
    );
    // 右侧无匹配（无 q 三元组），左侧行留存且绑定值正确
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["s"]["value"], json!("http://ex/a"));
    assert_eq!(bindings[0]["o"]["value"], json!("http://ex/b"));
}

// 覆盖:功能详细设计§3.6.8（/$/health、/$/server 可观测端点）
#[tokio::test]
async fn health_and_server_info_endpoints() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();

    let health = client.get(format!("{base}/$/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.json::<Value>().await.unwrap()["status"], json!("ok"));

    let server = client.get(format!("{base}/$/server")).send().await.unwrap();
    assert_eq!(server.status(), 200);
    let info = server.json::<Value>().await.unwrap();
    assert_eq!(info["version"], json!(env!("CARGO_PKG_VERSION")));
    // 批 H 深审补丁轮② I-6：datasets 数组内容断言（既有仅断 version——
    // datasets 字段拼错/丢失全绿的死角）
    assert_eq!(info["name"], json!("rena-fuseki"));
    assert_eq!(
        info["datasets"],
        json!(["default"]),
        "/$/server datasets 数组应含注册 dataset 名"
    );
}

// 覆盖:批 H 深审补丁轮② I-2（query 两形态 CT 分派大小写归一，RFC 2045 §5.1
// 媒体类型大小写不敏感）：旧分派 `starts_with("application/x-www-form-urlencoded")`
// 未 lowercase——大写形态被按裸体 SPARQL 处理 → 400；且 starts_with 过宽
// （`...urlencodedx` 也当 form）。修复口径：`;` 切分取媒体类型 token、trim、
// lowercase 后等值比较（与 gsp.rs parser_for_content_type 归一同仓对齐）。
#[tokio::test]
async fn fsk_query_form_content_type_case_and_params() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");
    // 表单编码体（reqwest .form 同形态，此处手编码以完全控制 CT 头）
    let form_body = format!("query={}", urlencoding_encode(QUERY));

    // ①大写形态 `Application/X-Www-Form-Urlencoded` → 按 form 解析 → 200
    //   （旧实现按裸体 SPARQL 处理 "query=SELECT..." → parse 失败 400，红）
    let resp = client
        .post(&url)
        .header("Content-Type", "Application/X-Www-Form-Urlencoded")
        .body(form_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "大写形态 form CT 应按 form 解析（RFC 2045 大小写不敏感）"
    );
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        1,
        "大写 CT 形态表单字段应取出并执行"
    );

    // ②带参数形态 `application/x-www-form-urlencoded; charset=utf-8` → 200
    //   （旧 starts_with 碰巧命中亦绿——回归锁，防修复后等值比较忘切 `;`）
    let resp = client
        .post(&url)
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=utf-8",
        )
        .body(form_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "带 charset 参数的 form CT 应按 form 解析"
    );

    // ③非法近似类型 `application/x-www-form-urlencodedx` + 裸体 SPARQL →
    //   按裸体处理 → 200（取舍说明：该类型非注册媒体类型，严格分派不猜——
    //   等值比较不匹配即落裸体分支，与详设 §3.6.6「其余按裸体处理」同口径；
    //   旧 starts_with 过宽误当 form、取不到 query 字段 → 400，红）
    let resp = client
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencodedx")
        .body(QUERY)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "非法近似类型 urlencodedx 应按裸体 SPARQL 处理（严格分派不猜）"
    );
}

/// 极简 urlencoding（测试自用手编码，不引新 dev-dep）：`?`/`<`/`>`/空格/# 等
/// form 不安全字符百分号编码——QUERY 常量含 `<http://ex/p>` 与空格
fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// 覆盖:批 H 深审补丁轮② I-5（ASK 经 HTTP 无 cargo 测试——routes.rs 非 Select
// 分派裸奔，to_ask_json 字段拼错全绿的死角）：ASK → sparql-results+json +
// head:{} + boolean 字段，真/假两值锁定
#[tokio::test]
async fn fsk_ask_query_boolean_json() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");
    // ①有匹配 → boolean true
    let resp = post_query(&client, &url, "ASK { <http://ex/s> <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("application/sparql-results+json"),
        "ASK 响应 CT = sparql-results+json，ct={ct}"
    );
    let json: Value = resp.json().await.unwrap();
    assert_eq!(json["boolean"], json!(true), "ASK 有匹配 → boolean true");
    assert!(json.get("head").is_some(), "ASK 响应含 head 键（W3C 形态）");
    assert!(
        json.get("results").is_none(),
        "ASK 响应无 results 键（boolean 形态，W3C §4.1.2）"
    );
    // ②无匹配 → boolean false（防恒 true 倒挂）
    let resp = post_query(&client, &url, "ASK { <http://ex/s> <http://ex/absent> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    assert_eq!(json["boolean"], json!(false), "ASK 无匹配 → boolean false");
}

// 覆盖:批 H 深审补丁轮② I-5（CONSTRUCT/DESCRIBE 经 HTTP 无 cargo 测试——
// rdf_response 的 turtle 缺省分支裸奔）：CONSTRUCT → 默认（Accept 缺省）
// text/turtle + Accept: application/n-triples → NT 两形态；DESCRIBE 同形态断言
#[tokio::test]
async fn fsk_construct_rdf_response_forms() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");
    const CONSTRUCT: &str = "CONSTRUCT { ?s <http://ex/p> ?o } WHERE { ?s <http://ex/p> ?o }";
    // ①Accept 缺省 → 默认 text/turtle
    let resp = post_query(&client, &url, CONSTRUCT).send().await.unwrap();
    assert_eq!(resp.status(), 200, "CONSTRUCT 应 200");
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("text/turtle"),
        "Accept 缺省 → CONSTRUCT 默认 turtle 序列化，ct={ct}"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("http://ex/s") && body.contains("http://ex/o"),
        "turtle 体含构造三元组主宾语，body={body}"
    );
    // ②Accept: application/n-triples → NT 序列化
    let resp = client
        .post(&url)
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/n-triples")
        .body(CONSTRUCT)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("application/n-triples"),
        "Accept: application/n-triples → NT 序列化，ct={ct}"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<http://ex/s> <http://ex/p> <http://ex/o> ."),
        "NT 体含完整三元组行，body={body}"
    );
}

// 覆盖:批 H 深审补丁轮② I-5（DESCRIBE 经 HTTP 无 cargo 测试）：
// DESCRIBE <iri> → 对称闭合（库级 describe_to_quads：主语相关三元组），
// 响应形态同 CONSTRUCT——默认 turtle / Accept n-triples 两形态断言
#[tokio::test]
async fn fsk_describe_rdf_response_forms() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");
    const DESCRIBE: &str = "DESCRIBE <http://ex/s>";
    // ①默认 turtle
    let resp = post_query(&client, &url, DESCRIBE).send().await.unwrap();
    assert_eq!(resp.status(), 200, "DESCRIBE 应 200");
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("text/turtle"),
        "DESCRIBE 默认 turtle 序列化，ct={ct}"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("http://ex/s") && body.contains("http://ex/o"),
        "DESCRIBE 体含目标主语的对称闭合三元组，body={body}"
    );
    // ②Accept: application/n-triples → NT
    let resp = client
        .post(&url)
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/n-triples")
        .body(DESCRIBE)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ct.starts_with("application/n-triples"),
        "DESCRIBE + Accept n-triples → NT，ct={ct}"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("<http://ex/s> <http://ex/p> <http://ex/o> ."),
        "DESCRIBE NT 体含对称闭合三元组行，body={body}"
    );
}

// 覆盖:批 J T1 评审修复 B-M-2/A-M-1（未知函数 HTTP 400 而非 500——SPARQL
// 协议口径：静态性错误 400、求值错误 500；对齐 Jena/ARQ 编译期报错。
// 红绿证据：红步 = 修复前 QueryError::Eval 映射 → 500）
#[tokio::test]
async fn fsk_unknown_function_returns_400() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/query");
    // FILTER 内未知函数 → 静态性错误 → 400（旧实现 500）
    let resp = post_query(&client, &url, "ASK { FILTER(UNKNOWN_FN(1)) }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "未知函数为静态性错误 → 400（协议口径）");
    let body = resp.text().await.unwrap();
    assert!(
        body.to_lowercase().contains("unknown function"),
        "响应体应含 unknown function: {body}"
    );
    // 值类型错误（求值期回落语义，ADR-J1）经 HTTP 不回归：投影内 1/0 →
    // ?x 不绑定、查询仍 200（与未知函数的查询级 400 分层互锁）
    let resp = post_query(
        &client,
        &url,
        "SELECT (1/0 AS ?x) WHERE { <http://ex/s> <http://ex/p> ?o }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "值类型错误回落 → 查询仍成功");
    let json: Value = resp.json().await.unwrap();
    let first = json["results"]["bindings"][0].clone();
    assert!(first.get("x").is_none(), "值类型错误变量不绑定: {first}");
    // 语法错误仍 400（不回归）
    let resp = post_query(&client, &url, "SELECT WHERE {")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "语法错误保持 400");
}
