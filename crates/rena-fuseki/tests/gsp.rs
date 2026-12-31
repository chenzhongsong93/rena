//! GSP 端点契约（批 H T4；测试设计§2.6 FSK-013~020 Content-Type 分派 +
//! §3.3 INT-066~075 GSP 契约子集；W3C GSP 语义 R10 核验表锚；P0 简化点④清偿）
//!
//! W3C GSP 语义核验表（R10，章节号评审 M-1 更正后口径）：
//! GET=读图（§5.2）/ PUT=replace（§5.3）/ DELETE=clear（§5.4）/ POST=merge（§5.5）/
//! 400/415=§5.1 Status Codes / `?graph=` 与 `?default` 目标寻址=§4.2。

use rena_fuseki::build_router;
use rena_storage::MemoryDataset;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Once;

/// NO_PROXY 进程内置一次（disk_http.rs / depth_limit_http.rs / rena e2e.rs 同例）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 进程内服务请求被劫持返 502（批 S2 T6 零退化轮实测复现）；本文件全部测试均先
/// spawn() 后建 reqwest Client（env 于 Client 构建期读取），spawn 单点收口。
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 空 dataset 装配（GSP 四动词自给自足写入，播种由测试内 PUT/POST 完成）
fn empty_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    build_router(datasets)
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// PUT/POST/DELETE helper：带 Content-Type 的写动词请求
fn write_req(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    content_type: &str,
    body: &str,
) -> reqwest::RequestBuilder {
    client
        .request(method, url)
        .header("Content-Type", content_type)
        .body(body.to_string())
}

/// GET helper：Accept: application/n-triples 读回（T2 rdf_response 协商惯例）
async fn get_nt(client: &reqwest::Client, url: &str) -> (u16, String) {
    let resp = client
        .get(url)
        .header("Accept", "application/n-triples")
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap();
    (status, body)
}

const TURTLE: &str = "text/turtle";
const NT: &str = "application/n-triples";

// 覆盖:测试设计§2.6 FSK-013~020（Content-Type 自动选解析器：七格式写默认图均 204
// 且 GET 读回等价；RDFa 用 text/html——RdfFormat::from_content_type 实读注册
// text/html | application/xhtml+xml 双媒体类型，parser/mod.rs L40）
#[tokio::test]
async fn fsk013_020_gsp_content_type_dispatch() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // (Content-Type, 最小合法文档, N-Triples 读回断言片段)
    // 七格式逐例：turtle / ld+json / rdf+xml / n-triples / n-quads / trig / rdfa(text/html)
    let cases: [(&str, &str, &str); 7] = [
        (
            TURTLE,
            "<http://ex/s-turtle> <http://ex/p> <http://ex/o-turtle> .",
            "<http://ex/s-turtle> <http://ex/p> <http://ex/o-turtle> .",
        ),
        (
            "application/ld+json",
            r#"{"@id":"http://ex/s-jsonld","http://ex/p":{"@id":"http://ex/o-jsonld"}}"#,
            "<http://ex/s-jsonld> <http://ex/p> <http://ex/o-jsonld> .",
        ),
        (
            "application/rdf+xml",
            r#"<?xml version="1.0"?><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="http://ex/s-rdfxml"><ex:p xmlns:ex="http://ex/" rdf:resource="http://ex/o-rdfxml"/></rdf:Description></rdf:RDF>"#,
            "<http://ex/s-rdfxml> <http://ex/p> <http://ex/o-rdfxml> .",
        ),
        (
            NT,
            "<http://ex/s-nt> <http://ex/p> <http://ex/o-nt> .",
            "<http://ex/s-nt> <http://ex/p> <http://ex/o-nt> .",
        ),
        // N-Quads 带体内图名——?default 目标覆盖为默认图（M-10 语义，分派用例顺带实证）
        (
            "application/n-quads",
            "<http://ex/s-nq> <http://ex/p> <http://ex/o-nq> <http://ex/g-nq> .",
            "<http://ex/s-nq> <http://ex/p> <http://ex/o-nq> .",
        ),
        // TriG 带体内图名——同上被 ?default 覆盖
        (
            "application/trig",
            "<http://ex/g-trig> { <http://ex/s-trig> <http://ex/p> <http://ex/o-trig> }",
            "<http://ex/s-trig> <http://ex/p> <http://ex/o-trig> .",
        ),
        // RDFa（text/html）：rel + resource 产 IRI 宾语三元组（批 C 裁剪子集内形态）
        (
            "text/html",
            r#"<!DOCTYPE html><html><body><p about="http://ex/s-rdfa" rel="http://ex/p" resource="http://ex/o-rdfa">x</p></body></html>"#,
            "<http://ex/s-rdfa> <http://ex/p> <http://ex/o-rdfa> .",
        ),
    ];
    for (ct, doc, _) in &cases {
        let resp = write_req(
            &client,
            reqwest::Method::POST,
            &format!("{base}/dataset/default/data?default"),
            ct,
            doc,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "POST ?default Content-Type: {ct}（批 Z gap④：默认图恒 200）"
        );
    }
    let (status, body) = get_nt(&client, &format!("{base}/dataset/default/data?default")).await;
    assert_eq!(status, 200, "GET ?default");
    for (ct, _, expect) in &cases {
        assert!(
            body.contains(expect),
            "Content-Type {ct} 写入的三元组未读回：期望含 {expect}，实际 body=\n{body}"
        );
    }
}

// 覆盖:评审 M-10（GSP quad 格式写 ?default/?graph= 的图名处置：TriG/N-Quads 体内
// 命名图名被目标参数覆盖——以 query 参数为准（GSP §4.2 语义，Jena 同行为忽略体内
// 图名），不静默，防「文档图名保留」误预期；gsp.rs 模块注释同步登记）
#[tokio::test]
async fn gsp_quad_payload_graph_name_overridden_by_target() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // 体内图名 <http://ex/g1>，目标 ?default → 三元组落默认图
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &format!("{base}/dataset/default/data?default"),
        "application/trig",
        "<http://ex/g1> { <http://ex/a> <http://ex/p> <http://ex/b> }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "POST ?default TriG 带体内图名（批 Z gap④）"
    );
    // 默认图读回含 {a p b}（体内图名被覆盖）
    let (status, body) = get_nt(&client, &format!("{base}/dataset/default/data?default")).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "体内图名应被 ?default 覆盖为默认图，body=\n{body}"
    );
    // 体内图名 <http://ex/g1> 不存在（被 ?default 覆盖，未建图）→ 404
    let (status, _body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/g1"),
    )
    .await;
    assert_eq!(status, 404);
}

// 覆盖:FSK-013~020 反例（不支持的 Content-Type → 415；R10 §5.1 "MUST respond with 415"）
#[tokio::test]
async fn fsk_gsp_unsupported_media_type_415() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &format!("{base}/dataset/default/data?default"),
        "application/json",
        r#"{"s":"x"}"#,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 415, "application/json 非 RDF 格式 → 415");
    // PUT 同样分派（写动词共用 Content-Type 分派路径）
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?default"),
        "text/csv",
        "a,b",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 415, "PUT text/csv → 415");
}

// 覆盖:INT-066~075（GSP 四动词语义：GET=read / PUT=replace / POST=merge / DELETE=clear；
// R10 核验表 §5.2/§5.3/§5.5/§5.4 逐条锚）
#[tokio::test]
async fn int_gsp_verb_semantics() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/data?default");
    // PUT ?default <a p b> → 204；GET → 仅 {a p b}
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &url,
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PUT 初始写入 ?default（批 Z gap④：默认图恒 200）"
    );
    let (status, body) = get_nt(&client, &url).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "PUT 后读回，body=\n{body}"
    );
    // PUT ?default <c p d>（replace 语义：先清后插）→ GET → 仅 {c p d}（a p b 已被替换）
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &url,
        TURTLE,
        "<http://ex/c> <http://ex/p> <http://ex/d> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "PUT replace（批 Z gap④）");
    let (_, body) = get_nt(&client, &url).await;
    assert!(
        body.contains("<http://ex/c> <http://ex/p> <http://ex/d> ."),
        "replace 后新数据在，body=\n{body}"
    );
    assert!(
        !body.contains("<http://ex/a>"),
        "replace 语义：旧数据应被清除，body=\n{body}"
    );
    // POST ?default <e p f>（merge 语义：InsertData 并入）→ GET → {c p d, e p f}
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &url,
        TURTLE,
        "<http://ex/e> <http://ex/p> <http://ex/f> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "POST merge（批 Z gap④）");
    let (_, body) = get_nt(&client, &url).await;
    assert!(
        body.contains("<http://ex/c> <http://ex/p> <http://ex/d> ."),
        "merge 保留既有，body=\n{body}"
    );
    assert!(
        body.contains("<http://ex/e> <http://ex/p> <http://ex/f> ."),
        "merge 并入新数据，body=\n{body}"
    );
    // POST 空体 → 204 短路（R10 "SHOULD respond with 204"），图内容不变
    let resp = client
        .post(&url)
        .header("Content-Type", TURTLE)
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "POST 空体 204 短路");
    let (_, body) = get_nt(&client, &url).await;
    assert!(
        body.contains("<http://ex/e>"),
        "空体 POST 不改图，body=\n{body}"
    );
    // DELETE ?default → 204（clear 语义）；GET → 空图 200
    let resp = client.delete(&url).send().await.unwrap();
    assert_eq!(resp.status(), 204, "DELETE clear");
    let (status, body) = get_nt(&client, &url).await;
    assert_eq!(status, 200);
    assert!(body.trim().is_empty(), "DELETE 后应为空图，body=\n{body}");
}

// 覆盖:INT-066~075（命名图 ?graph= 与默认图隔离；命名图写入后 SPARQL GRAPH 查询可见）
#[tokio::test]
async fn int_gsp_named_graph_isolation() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // PUT ?graph=http://ex/g1 写入 <a p b>
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/g1"),
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 201, "PUT ?graph=g1 新建（批 Z gap④）");
    // GET ?default → 空（命名图与默认图隔离）
    let (status, body) = get_nt(&client, &format!("{base}/dataset/default/data?default")).await;
    assert_eq!(status, 200);
    assert!(
        body.trim().is_empty(),
        "命名图写入不应漏进默认图，body=\n{body}"
    );
    // GET ?graph=http://ex/g1 → 含 {a p b}
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/g1"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "命名图读回，body=\n{body}"
    );
    // SPARQL GRAPH 查询可见（GSP 写入与 SPARQL 查询同一存储视图，统一写路径佐证）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s WHERE { GRAPH <http://ex/g1> { ?s ?p ?o } }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1, "GRAPH g1 查询命中数，json={json}");
    assert_eq!(bindings[0]["s"]["value"], "http://ex/a");
}

// 覆盖:FSK-021~030（GSP 参数/错误映射：graph 非绝对 IRI 400；graph 与 default 同现 400；
// 俱缺 400；dataset 404；解析失败 400——R10 §4.2 Indirect Graph Identification + §5.1）
#[tokio::test]
async fn fsk_gsp_param_error_mapping() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // ①?graph= 非绝对 IRI → 400
    let resp = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=not-absolute-iri"),
    )
    .await;
    assert_eq!(resp.0, 400, "?graph= 非绝对 IRI → 400");
    // 批 H 深审补丁轮② I-6：错误体关键内容断言（含被拒参数值，排查者可定位）
    assert!(
        resp.1.contains("not-absolute-iri"),
        "400 错误体应含非绝对 IRI 参数值，body={}",
        resp.1
    );
    // ②?graph= 与 ?default 同现 → 400
    let resp = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/g&default"),
    )
    .await;
    assert_eq!(resp.0, 400, "?graph= 与 ?default 同现 → 400");
    // I-6：错误体含两参数名（同现冲突的可定位信息）
    assert!(
        resp.1.contains("graph") && resp.1.contains("default"),
        "400 错误体应含同现冲突的两参数名，body={}",
        resp.1
    );
    // ③无参数（俱缺）→ 400
    let resp = get_nt(&client, &format!("{base}/dataset/default/data")).await;
    assert_eq!(resp.0, 400, "graph/default 俱缺 → 400");
    // I-6：错误体含参数提示（?graph= / ?default）
    assert!(
        resp.1.contains("graph"),
        "400 错误体应含缺少的图目标参数提示，body={}",
        resp.1
    );
    // ④dataset 不存在 → 404（优先级先于参数校验，与 update_http 同序）
    let resp = get_nt(&client, &format!("{base}/dataset/nope/data?default")).await;
    assert_eq!(resp.0, 404, "dataset 不存在 → 404");
    // ⑤解析失败 → 400（R10 §5.1 "MUST respond with a 400 Bad Request"）
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &format!("{base}/dataset/default/data?default"),
        TURTLE,
        "这不是合法 turtle {{{",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400, "非法 turtle body → 400");
}

// 覆盖:INT-066~075（W3C GSP 1.2 偏差清偿锁：PUT 新建 201 + 单事务原子失败回滚；
// 不存在具名图 GET/HEAD/DELETE → 404；?default 恒存在 GET/HEAD 200 / DELETE 204）
#[tokio::test]
async fn int_gsp_documented_deviations() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // ①空 dataset PUT ?graph=新图 → 201
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/brand-new"),
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 201, "PUT 新建图 201（偏差①已清偿）");
    // ②单事务原子 PUT：坏载荷 PUT 失败 400 且原图不被清空（偏差②已清偿）
    let bad_put = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/brand-new"),
        TURTLE,
        "broken turtle {{{",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(bad_put.status(), 400);
    let (status, kept) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/brand-new"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(kept.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."));

    // ③DELETE / GET / HEAD 不存在具名图 → 404（偏差③已清偿）
    let resp = client
        .delete(format!(
            "{base}/dataset/default/data?graph=http://ex/never-existed"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "DELETE 不存在具名图应返 404");
    let resp_head = client
        .head(format!(
            "{base}/dataset/default/data?graph=http://ex/never-existed"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_head.status(), 404, "HEAD 不存在具名图应返 404");
    let (status, _body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/never-existed"),
    )
    .await;
    assert_eq!(status, 404, "GET 不存在具名图应返 404");
    // 附锚：?default 槽位恒存在，DELETE ?default 对空默认图幂等 204
    let resp = client
        .delete(format!("{base}/dataset/default/data?default"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "DELETE 空默认图幂等 204");
}

// 覆盖:评审 spec M-1（RFC 2045 §5.1 媒体类型大小写不敏感：`Text/Turtle` 混合大小写
// + charset 参数应按 text/turtle 分派 → 204 不 415；协议层 lowercase 归一，gsp.rs
// parser_for_content_type 注释登记；库级 from_content_type 归一为 v2 候选）
#[tokio::test]
async fn fsk_gsp_content_type_case_insensitive() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?default"),
        "Text/Turtle; Charset=UTF-8",
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "Text/Turtle; Charset=UTF-8 混合大小写应按 turtle 分派（RFC 2045 大小写不敏感；批 Z gap④：?default 恒 200），不 415"
    );
    let (status, body) = get_nt(&client, &format!("{base}/dataset/default/data?default")).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "混合大小写 Content-Type 写入应可读回，body=\n{body}"
    );
}

// 覆盖:评审 spec M-3（?graph=x + TriG 体内异名图 <g1> → 图名覆盖为 x：g1 读回空、
// x 读回有——与 gsp_quad_payload_graph_name_overridden_by_target 的 ?default 用例互补，
// 锁命名图目标的覆盖语义，GSP §4.2）
#[tokio::test]
async fn gsp_quad_payload_graph_name_overridden_by_named_target() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &format!("{base}/dataset/default/data?graph=http://ex/x"),
        "application/trig",
        "<http://ex/g1> { <http://ex/a> <http://ex/p> <http://ex/b> }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "POST ?graph=x 新建 TriG 带体内异名图（批 Z gap④）"
    );
    // 体内图名 g1 不存在（被 ?graph=x 覆盖）→ 404
    let (status, _body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/g1"),
    )
    .await;
    assert_eq!(status, 404);
    // 目标图 x 读回含 {a p b}
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/x"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "目标图 x 应含被覆盖后的三元组，body=\n{body}"
    );
}

// 覆盖:评审 spec M-4 锚一（PUT 空体 = 合法「替换为空图」：旧数据清空、恒 204——
// Clear + InsertData(空) 两操作路径，GSP §5.3 replace 语义边界锚）
#[tokio::test]
async fn gsp_put_empty_body_replaces_with_empty_graph() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/data?default");
    // 先播种旧数据
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &url,
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PUT 播种 ?default（批 Z gap④：默认图恒 200）"
    );
    // PUT 空体 → 204（replace 为空图：解析零三元组合法，Clear 生效）
    let resp = write_req(&client, reqwest::Method::PUT, &url, TURTLE, "")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PUT 空体 = 合法替换已存在图 → 200（批 Z gap④）"
    );
    let (status, body) = get_nt(&client, &url).await;
    assert_eq!(status, 200);
    assert!(
        body.trim().is_empty(),
        "PUT 空体后旧数据应被清空，body=\n{body}"
    );
}

// 覆盖:评审 spec M-4 锚二（POST 命名图 merge：既有数据保留 + 新数据并入——
// int_gsp_verb_semantics 的 ?default merge 用例之命名图对应锚，GSP §5.5）
#[tokio::test]
async fn gsp_post_named_graph_merge_preserves_existing() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/data?graph=http://ex/g1");
    // PUT 播种既有数据
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &url,
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 201, "PUT 命名图播种新建（批 Z gap④）");
    // POST merge 新数据
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &url,
        TURTLE,
        "<http://ex/c> <http://ex/p> <http://ex/d> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "POST 命名图 merge（批 Z gap④）");
    let (status, body) = get_nt(&client, &url).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "merge 应保留既有数据，body=\n{body}"
    );
    assert!(
        body.contains("<http://ex/c> <http://ex/p> <http://ex/d> ."),
        "merge 应并入新数据，body=\n{body}"
    );
}

// 覆盖:评审 质量 M-1（同名参数后者覆盖 last-wins，v1 口径如实登记：
// ?graph=a&graph=b 以 b 为准——不 400 不 first-wins，gsp.rs 模块注释登记，
// 本测试锁定该行为防静默漂移）
#[tokio::test]
async fn gsp_duplicate_graph_param_last_wins() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/a&graph=http://ex/b"),
        TURTLE,
        "<http://ex/s> <http://ex/p> <http://ex/o> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "同名 graph 参数不 400（last-wins v1 口径；批 Z gap④：后值 b 新建 201）"
    );
    // 后者 b 生效
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/b"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/s> <http://ex/p> <http://ex/o> ."),
        "同名参数后者覆盖：b 应有数据，body=\n{body}"
    );
    // 前者 a 未建图 → 404
    let (status, _body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/a"),
    )
    .await;
    assert_eq!(status, 404);
}

// 覆盖:批 H 深审补丁轮② I-1（?graph= 按 RFC 3986 query 组件语义解码：`+` 是
// 字面加号不再转空格——旧口径复用 form 语义 pct_decode，`?graph=http://ex/a+b`
// 的数据静默落入图 `http://ex/a b`；Jena 同 RFC 3986 口径）。
// 红测试设计要点：GSP 写后 GSP 读两侧同解码、往返一致，**暴露不了**本 bug——
// 必须走交叉面：HTTP 写入 + SPARQL `GRAPH <...>` 查询（裸体 SPARQL 不经 GSP
// 解码）断言数据落点；`?graph=http://ex/a%20b`（空格图）读回为空锁「未误落」。
#[tokio::test]
async fn gsp_graph_param_plus_is_literal_not_space() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // PUT ?graph=http://ex/a+b（+ 未编码）→ 数据须落图 http://ex/a+b（+ 字面）
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/a+b"),
        TURTLE,
        "<http://ex/s> <http://ex/p> <http://ex/o> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "PUT ?graph=http://ex/a+b 新建（批 Z gap④）"
    );
    // ①交叉面：SPARQL GRAPH <http://ex/a+b> 查询可见（不经 GSP 解码，
    //   旧实现数据误落 `http://ex/a b` 图、此查询 0 行 → 红）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s WHERE { GRAPH <http://ex/a+b> { ?s ?p ?o } }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(
        bindings.len(),
        1,
        "+ 应按字面加号落图 http://ex/a+b（RFC 3986 query 语义），json={json}"
    );
    assert_eq!(bindings[0]["s"]["value"], "http://ex/s");
    // ②误落面反证：?graph=http://ex/a%20b（%20=空格）未建图 → 404——
    //   旧实现把 a+b 当 a b 写，会错落此图；修复后两图各自独立
    let (status, _body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/a%20b"),
    )
    .await;
    assert_eq!(status, 404);
    // ③GSP 同口径读回：?graph=http://ex/a+b 与 ?graph=http://ex/a%2Bb
    //   （%2B 解码为 +）指向同一图——两形态均含数据
    for q in ["http://ex/a+b", "http://ex/a%2Bb"] {
        let (status, body) =
            get_nt(&client, &format!("{base}/dataset/default/data?graph={q}")).await;
        assert_eq!(status, 200, "GET ?graph={q}");
        assert!(
            body.contains("<http://ex/s> <http://ex/p> <http://ex/o> ."),
            "?graph={q} 应读回同一图数据（%2B 与字面 + 等价），body=\n{body}"
        );
    }
    // ④%20 空格照常解码：PUT ?graph=http://ex/a%20b → 空格图读回有数据
    //   （百分号解码能力不受 I-1 修复影响，回归锁）
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http://ex/a%20b"),
        TURTLE,
        "<http://ex/s2> <http://ex/p> <http://ex/o2> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "PUT ?graph=http://ex/a%20b 新建（批 Z gap④）"
    );
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/a%20b"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/s2> <http://ex/p> <http://ex/o2> ."),
        "%20 应照常解码为空格图名，body=\n{body}"
    );
}

// 覆盖:批 H 深审补丁轮② I-4（parse_gsp_target 的百分号解码零测试覆盖——
// `?graph=http%3A%2F%2Fex%2Fg1` 全编码形态写后读，锁 pct 解码路径防变异删除）
#[tokio::test]
async fn gsp_graph_param_fully_percent_encoded_roundtrip() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    // 全编码写入（http%3A%2F%2Fex%2Fg1 == http://ex/g1）
    let resp = write_req(
        &client,
        reqwest::Method::PUT,
        &format!("{base}/dataset/default/data?graph=http%3A%2F%2Fex%2Fg1"),
        TURTLE,
        "<http://ex/a> <http://ex/p> <http://ex/b> .",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "PUT ?graph= 全编码形态新建（批 Z gap④）"
    );
    // 裸 IRI 读回（解码后同一图）
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http://ex/g1"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "全编码写入应被裸 IRI 读回（解码后同图），body=\n{body}"
    );
    // 全编码读回（双向解码口径一致）
    let (status, body) = get_nt(
        &client,
        &format!("{base}/dataset/default/data?graph=http%3A%2F%2Fex%2Fg1"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<http://ex/a> <http://ex/p> <http://ex/b> ."),
        "全编码读回同一图，body=\n{body}"
    );
}

// 覆盖:评审 质量 M-2（错误优先级锚：不存在 dataset + 非法 ?graph 参数同现 →
// 404 优先于 400——dataset 查找先于参数校验，与 update_http 同序，锁定优先级防漂移）
#[tokio::test]
async fn gsp_missing_dataset_404_precedes_param_400() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let resp = get_nt(
        &client,
        &format!("{base}/dataset/nope/data?graph=not-absolute"),
    )
    .await;
    assert_eq!(
        resp.0, 404,
        "不存在 dataset + 非法参数同现 → 404 优先（dataset 查找先于参数校验），非 400"
    );
}

// 覆盖:测试设计§3.3 INT-101（批 R T7 冒烟捕获修复：GSP 装载面分派切 star 解析器族——
// RDF 1.2 `{| |}` 尾挂 annotation / `<< >>` reified / `<<( )>>` triple term 经 HTTP
// POST /data 可达〔切换前 text/turtle 走 1.1 TurtleParser 全 400，3030 冒烟实证〕；
// 1.1 语料逐字兼容 = star 严格超集口径，ADR-P1~P4）
#[tokio::test]
async fn int101_gsp_rdf12_star_syntax_load() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/data?default");
    // 三形态合一：内容三元组 + 显式 reifier 尾挂 annotation + triple term 宾语
    let body = r#"@prefix ex: <http://ex/> .
ex:s ex:p ex:o ~ ex:r {| ex:note "annotated" |} .
ex:t ex:q <<( ex:s ex:p ex:o )>> .
"#;
    let resp = write_req(&client, reqwest::Method::POST, &url, "text/turtle", body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "RDF 1.2 三形态装载 200（批 Z gap④：默认图恒 200；切换前 400 bad subject/AnnStart）"
    );
    // 计数锚：内容 + reifies + note + triple term 宾语 = 4 quads
    let q = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }".to_string())
        .send()
        .await
        .unwrap();
    let json: Value = serde_json::from_str(&q.text().await.unwrap()).unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert_eq!(c, 4, "内容+reifies+note+tt 宾语 = 4 quads");
    // NT 1.2 形态：VERSION 指令 + object 位 <<( )>>
    let resp = write_req(
        &client,
        reqwest::Method::POST,
        &url,
        "application/n-triples",
        "VERSION \"1.2\"\n<http://ex/u> <http://ex/v> <<( <http://ex/s> <http://ex/p> <http://ex/o> )>> .\n",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "NT 1.2 VERSION+tt 装载 200（批 Z gap④）"
    );
}

// 覆盖：批 Z gap④（GSP 成功码 Fuseki 对齐——切换试运行实证：参照 seed 脚本
// 按 201|200 判定，旧恒 204 被真实客户端拒收；Fuseki 6.1.0 实测：命名图新建
// 201 / 已存在并入 200 / PUT 替换 200 / 默认图恒 200）
#[tokio::test]
async fn int105_gsp_creation_status_codes() {
    let base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/data?graph=http://ex/g");
    let t = "<http://ex/a> <http://ex/p> <http://ex/b> .";
    // POST 命名图新建 → 201
    let resp = write_req(&client, reqwest::Method::POST, &url, TURTLE, t)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "POST 命名图新建 201（GSP/Fuseki 对齐）");
    // POST 已存在（merge）→ 200
    let resp = write_req(&client, reqwest::Method::POST, &url, TURTLE, t)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "POST 命名图并入 200");
    // PUT 已存在（replace）→ 200
    let resp = write_req(&client, reqwest::Method::PUT, &url, TURTLE, t)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "PUT 命名图替换 200");
    // PUT 命名图新建 → 201
    let url2 = format!("{base}/dataset/default/data?graph=http://ex/g2");
    let resp = write_req(&client, reqwest::Method::PUT, &url2, TURTLE, t)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "PUT 命名图新建 201");
    // 内容锚：merge 幂等（同三元组重复 POST 不翻倍）
    let q = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT (COUNT(*) AS ?c) WHERE { GRAPH <http://ex/g> { ?s ?p ?o } }".to_string())
        .send()
        .await
        .unwrap();
    let json: Value = serde_json::from_str(&q.text().await.unwrap()).unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert_eq!(c, 1, "merge 幂等：重复同三元组不翻倍");
}

// Issue #151 (V7-F05)：POST /dataset/{ds}/data?default 传入非空 TriG 命名图数据时，
// 无论单条、256 边界还是 >=257 批量写路径，均必须将 target 覆写至 DEFAULT_GRAPH，不得创建命名图 <urn:G1>。
#[tokio::test]
async fn gsp_post_default_nonempty_trig_overrides_graph_across_batch_sizes_v7_f05() {
    for batch_size in [1usize, 256, 257] {
        let dir = tempfile::tempdir().unwrap();
        let ds = rena_storage::DiskDataset::open(dir.path(), 1).unwrap();
        let mut datasets = HashMap::new();
        datasets.insert("default".to_string(), ds);
        let base = spawn(build_router(datasets)).await;
        let client = reqwest::Client::new();

        let mut trig = String::from("<urn:G1> {\n");
        for i in 0..batch_size {
            trig.push_str(&format!(
                "  <urn:s_{i}> <urn:p> \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n"
            ));
        }
        trig.push_str("}\n");

        let resp = write_req(
            &client,
            reqwest::Method::POST,
            &format!("{base}/dataset/default/data?default"),
            "application/trig",
            &trig,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "POST ?default with TriG (N={batch_size}) must succeed with 200"
        );

        let q = client
            .post(format!("{base}/dataset/default/query"))
            .header("Content-Type", "application/sparql-query")
            .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }".to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(q.status(), 200);
        let json: Value = serde_json::from_str(&q.text().await.unwrap()).unwrap();
        let c = json["results"]["bindings"][0]["c"]["value"]
            .as_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert_eq!(
            c, batch_size,
            "DEFAULT_GRAPH must contain all {batch_size} triples"
        );

        let (g_status, _) = get_nt(
            &client,
            &format!("{base}/dataset/default/data?graph=urn:G1"),
        )
        .await;
        assert_eq!(
            g_status, 404,
            "GET ?graph=urn:G1 must return 404 (N={batch_size})"
        );
    }
}

// Issue #151 (Phase 2C-2)：v7 集群内部消息端点路由与旧端点 409/404 协议围栏
#[tokio::test]
async fn cluster_internal_route_v7_and_legacy_409_fence() {
    use rena_fuseki::cluster_http::ClusterMessageSink;
    use rena_fuseki::routes::router;
    use rena_fuseki::state::AppState;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct StubClusterSink {
        calls: AtomicUsize,
        last_inject: Mutex<Option<(String, String, Vec<u8>)>>,
    }

    impl ClusterMessageSink for StubClusterSink {
        fn inject(&self, dataset: &str, secret: &str, bytes: &[u8]) -> Result<(), String> {
            if secret != "s3cr3t" {
                return Err("cluster secret mismatch".to_string());
            }
            if dataset != "default" {
                return Err(format!("unknown dataset: {dataset}"));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_inject.lock().unwrap() =
                Some((dataset.to_string(), secret.to_string(), bytes.to_vec()));
            Ok(())
        }

        fn status(&self) -> Value {
            serde_json::json!({ "ok": true })
        }

        fn propose_member_change(
            &self,
            _dataset: &str,
            _action: &str,
            _node_id: u64,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    // 1. 单机模式（cluster = None）：v7 端点与旧端点均返回 404
    let standalone_base = spawn(empty_app()).await;
    let client = reqwest::Client::new();
    let r_legacy_off = client
        .post(format!("{standalone_base}/cluster/internal/msg/default"))
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(r_legacy_off.status(), 404);
    let r_v7_off = client
        .post(format!("{standalone_base}/cluster/internal/v7/msg/default"))
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(r_v7_off.status(), 404);

    // 2. 集群模式（cluster = Some(sink)）：旧端点返 409 Conflict 且不触发 inject；v7 端点直达 inject
    let sink = Arc::new(StubClusterSink {
        calls: AtomicUsize::new(0),
        last_inject: Mutex::new(None),
    });
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let app = router(
        AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
            .with_cluster(Some(Arc::clone(&sink) as Arc<dyn ClusterMessageSink>)),
    );
    let cluster_base = spawn(app).await;

    let r_legacy_on = client
        .post(format!("{cluster_base}/cluster/internal/msg/default"))
        .header("X-Cluster-Secret", "s3cr3t")
        .body("legacy-bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(r_legacy_on.status(), 409);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0);

    let r_v7_bad_secret = client
        .post(format!("{cluster_base}/cluster/internal/v7/msg/default"))
        .header("X-Cluster-Secret", "wrong")
        .body("bad-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(r_v7_bad_secret.status(), 401);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0);

    let r_v7_ok = client
        .post(format!("{cluster_base}/cluster/internal/v7/msg/default"))
        .header("X-Cluster-Secret", "s3cr3t")
        .body(b"v7-raft-frame".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r_v7_ok.status(), 200);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *sink.last_inject.lock().unwrap(),
        Some((
            "default".to_string(),
            "s3cr3t".to_string(),
            b"v7-raft-frame".to_vec()
        ))
    );
}
