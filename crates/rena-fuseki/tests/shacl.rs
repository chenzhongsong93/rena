//! /shacl 端点契约（批 H T5；测试设计§3.2 INT-021~024 + §3.3 INT-076~082；
//! 批 F 移交双处登记兑现；接口文档 §1.4 + 错误码表 422；ADR-H5）
//!
//! 断言要点（SSOT 原文）：POST shapes 图 → rena-shacl 校验 → 验证报告返回；
//! 与存储中的数据图联合（graph 参数）；违例 → 422 + 报告体；报告双形态
//! （json/turtle）；大 shapes 图大小限制。
//!
//! 报告双形态协商口径 = **显式 `?format=` 优先，Accept 兜底**（ADR-H5，T5 双审查
//! I-1 定稿：实现即此序、文档侧统一）；422 仅 Violation 级（批 F C-1 口径，
//! Warning 级违例 → 200 + conforms=false，测试锚 int_shacl_warning_severity_200）。

use rena_fuseki::build_router;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use serde_json::Value;
use std::collections::HashMap;

/// 最小违例 shapes：ex:P 实例必须有 ex:name（sh:minCount 1）
const SHAPES_MINCOUNT: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .
"#;

/// MalformedShape 夹具：sh:minCount 词法非非负整数 → 解析期良构检查失败（400）
const SHAPES_MALFORMED: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property [ sh:path ex:name ; sh:minCount "notanint" ] .
"#;

/// 自定义 severity 夹具：违例级别 sh:Warning（sh:severity 覆盖默认 sh:Violation；
/// 对照批 F C-1 口径——422 仅 Violation 级，Warning 违例 → 200 + conforms=false）
const SHAPES_WARNING: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:severity sh:Warning ] .
"#;

const TURTLE: &str = "text/turtle";
const SPARQL_JSON: &str = "application/sparql-results+json";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("http://ex/{local}"))
}

fn t_nn(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn rdf_type() -> NamedNode {
    NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
}

fn plain_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,

        dir: None,
    })
}

/// 种 ex:x a ex:P（+ with_name 时 ex:name "n"）到默认图
fn seed_person(with_name: bool) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(t_nn("x"), rdf_type(), t_nn("P")))
        .unwrap();
    if with_name {
        tx.insert(&Quad::triple(t_nn("x"), nn("name"), plain_lit("n")))
            .unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn app_with(ds: MemoryDataset) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), ds);
    build_router(datasets)
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// NO_PROXY 进程内置一次（http.rs / disk_http.rs / depth_limit_http.rs 同例）：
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

/// POST /shacl helper：返回 (status, content-type, body)
async fn post_shacl(
    client: &reqwest::Client,
    url: &str,
    content_type: &str,
    body: &str,
    accept: Option<&str>,
) -> (u16, String, String) {
    let mut req = client
        .post(url)
        .header("Content-Type", content_type)
        .body(body.to_string());
    if let Some(a) = accept {
        req = req.header("Accept", a);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap();
    (status, ct, body)
}

// 覆盖:INT-021（SHACL 端点全链路：POST shapes → 校验数据图 → 报告返回）
#[tokio::test]
async fn int021_shacl_endpoint_conforms() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 200, "数据含 name → conforms → 200，body={body}");
    assert!(
        ct.starts_with(SPARQL_JSON),
        "默认形态 = sparql-results+json（head.conforms 扩展，ADR-F6），ct={ct}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true, "head.conforms 扩展键");
    assert!(
        json["results"]["bindings"].as_array().unwrap().is_empty(),
        "conforms 报告 results.bindings 空，json={json}"
    );
}

// 覆盖:INT-022 + 错误码表（违例 → 422 + 报告体；has_violation 信号消费；
// 报告体非空非 ApiResponse 包装——红线 6）
#[tokio::test]
async fn int022_shacl_violation_422_with_report() {
    let base = spawn(app_with(seed_person(false))).await;
    let client = reqwest::Client::new();
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(
        status, 422,
        "数据缺 name → has_violation → 422，body={body}"
    );
    assert!(
        ct.starts_with(SPARQL_JSON),
        "422 报告体 Content-Type = sparql-results+json，ct={ct}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], false, "head.conforms == false");
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert!(!bindings.is_empty(), "422 报告体非空（违例条目在）");
    assert_eq!(
        bindings[0]["focusNode"]["value"], "http://ex/x",
        "focusNode 绑定 = 违例焦点节点"
    );
    let severity = bindings[0]["severity"]["value"].as_str().unwrap();
    assert!(
        severity.contains("Violation"),
        "severity 绑定值含 Violation，实际={severity}"
    );
    // 红线 6：W3C 原生报告体不套 ApiResponse（无 success/data/message 包装字段——
    // ApiResponse 真实字段为 success/data/message，T5 双审查 spec M-2 修正：
    // 原查 code 系虚构字段、断言空转）
    assert!(
        json.get("success").is_none()
            && json.get("data").is_none()
            && json.get("message").is_none(),
        "报告体不应套 ApiResponse 包装，json={json}"
    );
}

// 覆盖:INT-023（Content-Type 契约：不支持 shapes Content-Type → 415；
// 非法 shapes 文档 → 400；MalformedShape → 400；dataset 404）
#[tokio::test]
async fn int023_shacl_content_type_and_errors() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");
    // ①application/json 非 RDF 格式 → 415
    let (status, _, _) = post_shacl(&client, &url, "application/json", r#"{"s":"x"}"#, None).await;
    assert_eq!(status, 415, "不支持 shapes Content-Type → 415");
    // ②text/turtle 非法 turtle → 400
    let (status, _, _) = post_shacl(&client, &url, TURTLE, "这不是合法 turtle {{{", None).await;
    assert_eq!(status, 400, "非法 shapes 文档（解析失败）→ 400");
    // ③MalformedShape（sh:minCount 词法非法，解析期良构检查）→ 400
    let (status, _, body) = post_shacl(&client, &url, TURTLE, SHAPES_MALFORMED, None).await;
    assert_eq!(status, 400, "MalformedShape → 400，body={body}");
    // ④dataset 不存在 → 404
    let (status, _, _) = post_shacl(
        &client,
        &format!("{base}/dataset/nope/shacl"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 404, "dataset 不存在 → 404");
    // ⑤?graph= 非绝对 IRI → 400（与 GSP 同口径，ADR-H5）
    let (status, _, _) = post_shacl(
        &client,
        &format!("{url}?graph=not-absolute-iri"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 400, "?graph= 非绝对 IRI → 400");
}

// 覆盖:INT-024（端点级大小限制：>8MB shapes body → 413；2MB < body ≤ 8MB 合法
// shapes → 非 413 正例锁——路由层 DefaultBodyLimit::max(8MB) 挂载锚（评审 I-3：
// 无此正例则 8MB 取值无测试锚，axum 0.8 默认 2MiB 会静默生效、handler 内检查
// 不可达）；max_results 截断库级已由批 F INT-020 实查——本端点 413 为协议层
// 防护锁；超时 v1 裁剪 ADR-H5 登记）
#[tokio::test]
async fn int024_shacl_size_limit_413() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");
    // ①8MB+1 body → 413（路由层 DefaultBodyLimit::max(8MB) 在进 handler 前拦截）
    let oversized = "#".repeat(8 * 1024 * 1024 + 1);
    let (status, _, _) = post_shacl(&client, &url, TURTLE, &oversized, None).await;
    assert_eq!(status, 413, "shapes body > 8MB → 413");
    // ②3MB（2MB < body ≤ 8MB）合法 shapes（合法文档 + 注释填充达标）→ 非 413
    //   ——锁定 DefaultBodyLimit 已挂载，合法 shapes 在 2MB 之上 8MB 之下必须通过
    let mut padded = String::from(SHAPES_MINCOUNT);
    while padded.len() < 3 * 1024 * 1024 {
        padded.push_str("# 填充注释：将 shapes body 推至 2MB 之上 8MB 之下的合法规模\n");
    }
    assert!(
        padded.len() > 2 * 1024 * 1024 && padded.len() <= 8 * 1024 * 1024,
        "夹具自检：填充后 body 规模落在 (2MB, 8MB] 区间"
    );
    let (status, ct, body) = post_shacl(&client, &url, TURTLE, &padded, None).await;
    assert_ne!(
        status,
        413,
        "2~8MB 合法 shapes 不得被 413 误拒（评审 I-3 正例锁），body 前 200 字符={}",
        &body[..body.len().min(200)]
    );
    assert_eq!(status, 200, "数据 conforms → 200，ct={ct}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true);
}

// 覆盖:INT-076~082（报告双形态：Accept: text/turtle → text/turtle 报告体含
// sh:ValidationReport；默认/Accept: sparql-results+json → json 形态；
// ?format= 显式参数优先、Accept 兜底——ADR-H5，T5 双审查 I-1 定稿口径）
#[tokio::test]
async fn int076_082_report_two_formats() {
    let base = spawn(app_with(seed_person(false))).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");
    // ①违例数据 + Accept: text/turtle → 422 + text/turtle 报告体
    let (status, ct, body) = post_shacl(&client, &url, TURTLE, SHAPES_MINCOUNT, Some(TURTLE)).await;
    assert_eq!(status, 422, "违例 + turtle 协商 → 422");
    assert!(
        ct.starts_with(TURTLE),
        "Accept: text/turtle → turtle 形态，ct={ct}"
    );
    assert!(
        body.contains("ValidationReport"),
        "turtle 报告体含 sh:ValidationReport，body={body}"
    );
    assert!(
        body.contains("focusNode"),
        "turtle 报告体含 sh:focusNode，body={body}"
    );
    // ②同数据 + ?format=turtle（无 Accept）→ 422 + text/turtle（显式参数直达）
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{url}?format=turtle"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 422);
    assert!(
        ct.starts_with(TURTLE),
        "?format=turtle 参数兜底 → turtle 形态，ct={ct}"
    );
    assert!(body.contains("ValidationReport"), "显式参数报告体={body}");
    // ③同数据 + 默认 Accept → 422 + sparql-results+json，head.conforms == false
    let (status, ct, body) = post_shacl(&client, &url, TURTLE, SHAPES_MINCOUNT, None).await;
    assert_eq!(status, 422);
    assert!(ct.starts_with(SPARQL_JSON), "默认形态 = json，ct={ct}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], false);
    // ④conforms 数据 + turtle Accept → 200 + text/turtle conforms true 报告（非空体）
    let base_ok = spawn(app_with(seed_person(true))).await;
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base_ok}/dataset/default/shacl"),
        TURTLE,
        SHAPES_MINCOUNT,
        Some(TURTLE),
    )
    .await;
    assert_eq!(status, 200, "conforms + turtle 协商 → 200");
    assert!(ct.starts_with(TURTLE));
    assert!(
        body.contains("ValidationReport") && body.contains("conforms"),
        "conforms 报告非空体（sh:ValidationReport + sh:conforms），body={body}"
    );
    // ⑤?format=json 显式指定 → json 形态（参数双值锁定，防 format 只认 turtle 倒挂）
    let (status, ct, _) = post_shacl(
        &client,
        &format!("{url}?format=json"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 422);
    assert!(
        ct.starts_with(SPARQL_JSON),
        "?format=json → json 形态，ct={ct}"
    );
    // ⑥冲突用例（T5 双审查 I-1 锁定终态）：Accept: text/turtle + ?format=json
    //   → json（显式 ?format= 优先，Accept 兜底——两源冲突时参数胜）
    let (status, ct, _) = post_shacl(
        &client,
        &format!("{url}?format=json"),
        TURTLE,
        SHAPES_MINCOUNT,
        Some(TURTLE),
    )
    .await;
    assert_eq!(status, 422);
    assert!(
        ct.starts_with(SPARQL_JSON),
        "Accept: text/turtle + ?format=json 冲突 → 显式参数胜 → json，ct={ct}"
    );
    // ⑦?format=xml 未知值 → 400（T5 双审查 spec M-1：未知 format 不静默猜形态，
    //   ③.5 快速失败在 validate 之前——非法 shapes 也照拒参数错）
    let (status, _, body) = post_shacl(
        &client,
        &format!("{url}?format=xml"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 400, "?format=xml 未知值 → 400，body={body}");
    // 批 H 深审补丁轮② I-6：错误体关键内容断言——含未知 format 值
    // （仅断状态码则消息内容漂移全绿）
    assert!(
        body.contains("xml"),
        "400 错误体应含未知 format 值 xml，body={body}"
    );
}

// 覆盖:severity 分级口径（T5 双审查 spec M-3；批 F C-1：422 仅 Violation 级）——
// shapes 自定义 sh:severity sh:Warning 的违例 → 200 + conforms=false + bindings 非空
// （任何 validation result 即不 conforms，但 has_violation 只记 Violation 级 → 不 422）
#[tokio::test]
async fn int_shacl_warning_severity_200() {
    let base = spawn(app_with(seed_person(false))).await;
    let client = reqwest::Client::new();
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        SHAPES_WARNING,
        None,
    )
    .await;
    assert_eq!(
        status, 200,
        "Warning 级违例 → 非 422（has_violation 仅 Violation 级），body={body}"
    );
    assert!(
        ct.starts_with(SPARQL_JSON),
        "默认形态 = sparql-results+json，ct={ct}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json["head"]["conforms"], false,
        "Warning 违例同样 conforms=false（不按 severity 过滤，spec §3.6.1.1 / C1）"
    );
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert!(!bindings.is_empty(), "Warning 违例条目在报告体内（非空）");
    let severity = bindings[0]["severity"]["value"].as_str().unwrap();
    assert!(
        severity.contains("Warning"),
        "severity 绑定值含 Warning（自定义级别透传），实际={severity}"
    );
}

// 覆盖:INT-076~082 + INT-017~024 矩阵「graph 参数联合数据图」（?graph= 命名图
// 校验：命名图数据违例 → 422；默认图不受影响——NamedGraphView 库级视图经 HTTP）
#[tokio::test]
async fn int_shacl_graph_param_named_view() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    // GRAPH g1 内 ex:x a ex:P（缺 name → 违例）
    tx.insert(&Quad {
        g: Some(nn("g1")),
        s: t_nn("x"),
        p: rdf_type(),
        o: t_nn("P"),
    })
    .unwrap();
    // 默认图 ex:y a ex:P ex:name "n"（conforms）
    tx.insert(&Quad::triple(t_nn("y"), rdf_type(), t_nn("P")))
        .unwrap();
    tx.insert(&Quad::triple(t_nn("y"), nn("name"), plain_lit("n")))
        .unwrap();
    tx.commit().unwrap();
    let base = spawn(app_with(ds)).await;
    let client = reqwest::Client::new();
    // ①POST /shacl?graph=http://ex/g1 → 422（校验 g1 命名图视图）
    let (status, _, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl?graph=http://ex/g1"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 422, "?graph=g1 命名图数据违例 → 422，body={body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["focusNode"]["value"], "http://ex/x",
        "违例焦点 = 命名图内 ex:x（非默认图 ex:y）"
    );
    // ②POST /shacl（无 graph）→ 200 conforms（校验默认图，不受命名图违例影响）
    let (status, _, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(status, 200, "默认图数据 conforms → 200，body={body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true);
}

// 覆盖:批 H 深审补丁轮② I-1（shacl 侧 ?graph= 同病修复：旧口径经 axum Query
// 走 serde_urlencoded——`+`→空格，`?graph=http://ex/a+b` 静默校验图
// `http://ex/a b`（空图 → 假 conforms 200，比 GSP 侧更危险：校验结果失真）。
// 修复后与 GSP 同 RFC 3986 口径：`+` 字面加号。红测试设计：命名图
// http://ex/a+b 种违例数据，?graph=a+b 应 422——旧实现校验空图 a b → 200（红）。
#[tokio::test]
async fn int_shacl_graph_param_plus_is_literal_not_space() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    // 命名图 http://ex/a+b 内 ex:x a ex:P（缺 name → 违例）
    tx.insert(&Quad {
        g: Some(NamedNode::new("http://ex/a+b")),
        s: t_nn("x"),
        p: rdf_type(),
        o: t_nn("P"),
    })
    .unwrap();
    tx.commit().unwrap();
    let base = spawn(app_with(ds)).await;
    let client = reqwest::Client::new();
    // ①?graph=http://ex/a+b（+ 未编码）→ 校验图 http://ex/a+b → 422
    //   （旧 serde_urlencoded 口径解码为 http://ex/a b 空图 → 假 conforms 200，红）
    for q in ["http://ex/a+b", "http://ex/a%2Bb"] {
        let (status, _, body) = post_shacl(
            &client,
            &format!("{base}/dataset/default/shacl?graph={q}"),
            TURTLE,
            SHAPES_MINCOUNT,
            None,
        )
        .await;
        assert_eq!(
            status, 422,
            "?graph={q} 应校验图 http://ex/a+b（+ 字面/%2B 等价）→ 违例 422，body={body}"
        );
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            json["results"]["bindings"][0]["focusNode"]["value"], "http://ex/x",
            "违例焦点 = 图 http://ex/a+b 内 ex:x"
        );
    }
    // ②对照：?graph=http://ex/a%20b（空格图，空数据）→ 200 conforms——
    //   锁「a+b 与 a b 是两图」，旧实现把 a+b 当 a b 时①即失真为 200
    let (status, _, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl?graph=http://ex/a%20b"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(
        status, 200,
        "?graph=http://ex/a%20b（空格图）为空数据 → conforms 200，body={body}"
    );
}

// 覆盖:批 H 深审补丁轮② I-7（shacl quad 格式载荷体内图名分支实证锁定）：
// N-Quads shapes body 的 shape 语句写在命名图 <http://ex/g-shapes> 内——
// 协议层不做 GSP 式目标覆盖（shacl_http.rs 注释承诺「体内图名原样保留交
// from_quads」）；**库级实证**：ShapesGraph::from_quads 按 subject 分组解析、
// 不看 quad 图名分量，故命名图内的 shape 语句照常参与 shapes 解析。
// 本测试锁定该实证行为：命名图内的 shape 生效（违例 422 + 焦点断言）——
// 防未来有人把「图名保留」误修为「只取默认图 quads」导致 quad 载荷 shape 静默丢失。
#[tokio::test]
async fn int_shacl_nquads_shapes_body_named_graph_statements_effective() {
    let base = spawn(app_with(seed_person(false))).await;
    let client = reqwest::Client::new();
    // N-Quads：全部 shape 语句带体内图名 <http://ex/g-shapes>
    const SHAPES_NQUADS: &str = "\
<http://ex/S> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> <http://ex/g-shapes> .
<http://ex/S> <http://www.w3.org/ns/shacl#targetClass> <http://ex/P> <http://ex/g-shapes> .
<http://ex/S> <http://www.w3.org/ns/shacl#property> _:ps <http://ex/g-shapes> .
_:ps <http://www.w3.org/ns/shacl#path> <http://ex/name> <http://ex/g-shapes> .
_:ps <http://www.w3.org/ns/shacl#minCount> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> <http://ex/g-shapes> .
";
    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        "application/n-quads",
        SHAPES_NQUADS,
        None,
    )
    .await;
    assert_eq!(
        status, 422,
        "N-Quads 命名图内的 shape 语句应照常生效（体内图名不做目标覆盖、\
         库级 from_quads 按 subject 分组不看图名）→ 数据缺 name 违例 422，body={body}"
    );
    assert!(ct.starts_with(SPARQL_JSON), "默认 json 形态，ct={ct}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json["results"]["bindings"][0]["focusNode"]["value"], "http://ex/x",
        "违例焦点 = 默认图 ex:x（shapes 来自 quad 载荷命名图）"
    );
}

// 覆盖:批 H 终审 T8.4 探针③转正（?graph= + ?format=turtle + 违例三者组合）：
// ?graph=g1 定校验视图（命名图）、?format=turtle 定报告形态——两参数正交
// 不互相干扰：命名图违例 → 422 + text/turtle 报告含命名图焦点节点 ex:x。
// 既有测试分别覆盖 graph 参数（json 形态）与 format 参数（默认图），
// 本测试锁定两者同参时的组合行为无分叉
#[tokio::test]
async fn int_shacl_graph_format_turtle_combo() {
    // 种 g1 命名图违例数据（ex:x a ex:P 缺 name）——同 int_shacl_graph_param_named_view ①
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        g: Some(nn("g1")),
        s: t_nn("x"),
        p: rdf_type(),
        o: t_nn("P"),
    })
    .unwrap();
    tx.commit().unwrap();
    let base = spawn(app_with(ds)).await;
    let client = reqwest::Client::new();

    let (status, ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl?graph=http://ex/g1&format=turtle"),
        TURTLE,
        SHAPES_MINCOUNT,
        None,
    )
    .await;
    assert_eq!(
        status, 422,
        "?graph=g1 命名图违例 + ?format=turtle → 422，body={body}"
    );
    assert!(
        ct.starts_with(TURTLE),
        "?format=turtle 显式参数 → text/turtle 报告（graph 参数不干扰形态协商），ct={ct}"
    );
    assert!(
        body.contains("ValidationReport") && body.contains("focusNode"),
        "turtle 报告体含 sh:ValidationReport + sh:focusNode，body={body}"
    );
    assert!(
        body.contains("http://ex/x"),
        "turtle 报告焦点 = 命名图内 ex:x（graph 参数生效于校验视图），body={body}"
    );
}

// 覆盖:测试设计§4.2 批 N 段（T4）：/shacl 端点 SPARQL 约束生产面锁——
// sh:SPARQLConstraint 经委托桥（FusekiSparqlBridge）注入生效（ADR-N1），
// 违例 → 422 + 报告含 SPARQLConstraintComponent；无违例 → 200
#[tokio::test]
async fn int_shacl_sparql_constraint_http() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    let shapes = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://ex/> .
        ex:S a sh:NodeShape ;
            sh:targetNode ex:x ;
            sh:sparql [
                sh:message "name 不得叫 forbidden" ;
                sh:select """
                    PREFIX ex: <http://ex/>
                    SELECT $this ?value
                    WHERE { $this ex:name ?value . FILTER(STR(?value) = "forbidden") }
                """ ;
            ] .
    "#;
    // 现数据 ex:name "n" ≠ forbidden → 无违例 200
    let (status, _ct, _body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        shapes,
        None,
    )
    .await;
    assert_eq!(status, 200, "无违例 → 200");
    // 换成命中违例的数据（name=forbidden）→ 422 + 组件 IRI 在报告体
    let base2 = spawn(app_with({
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(t_nn("x"), rdf_type(), t_nn("P")))
            .unwrap();
        tx.insert(&Quad::triple(t_nn("x"), nn("name"), plain_lit("forbidden")))
            .unwrap();
        tx.commit().unwrap();
        ds
    }))
    .await;
    let (status, _ct, body) = post_shacl(
        &client,
        &format!("{base2}/dataset/default/shacl"),
        TURTLE,
        shapes,
        None,
    )
    .await;
    assert_eq!(status, 422, "SPARQL 约束违例 → 422，body={body}");
    assert!(
        body.contains("SPARQLConstraintComponent"),
        "报告含组件 IRI，body={body}"
    );
    assert!(body.contains("forbidden"), "报告含违例值，body={body}");
}

// 覆盖:测试设计§4.2 批 N 段（T4 双审 A M-4/B M-3）：lint 拒绝形态（unsupported
// SPARQL）→ validate Err → HTTP 500（ERR-SHACL-003 面）端到端锁
#[tokio::test]
async fn int_shacl_sparql_lint_reject_500() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    // shapes 内含 MINUS 查询（lint 规则①拒）→ validate Err → 500
    let shapes = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://ex/> .
        ex:S a sh:NodeShape ;
            sh:targetNode ex:x ;
            sh:sparql [
                sh:select """
                    PREFIX ex: <http://ex/>
                    SELECT $this WHERE { $this ex:name ?n MINUS { $this ex:name "n" } }
                """ ;
            ] .
    "#;
    let (status, _ct, body) = post_shacl(
        &client,
        &format!("{base}/dataset/default/shacl"),
        TURTLE,
        shapes,
        None,
    )
    .await;
    assert_eq!(status, 500, "lint 拒绝 → validate Err → 500，body={body}");
}

// 覆盖:测试设计§3.3 INT-102（批 R T7 冒烟捕获修复：/shacl body 装载面 RDF 1.2
// 形态端到端——参数列表 `sh:datatype ( ... )` 并集 + 尾挂 {| sh:deactivated |}
// 语句级注解 + shnex:constant 表达式约束三形态经 HTTP 全链生效；切换前
// parser_for_content_type 走 1.1 TurtleParser → 400，3030 冒烟实证）
const SHAPES_RDF12_FORMS: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property ex:NameTypeProp ;
  sh:expression true .
ex:NameTypeProp a sh:PropertyShape ;
  sh:path ex:name ;
  sh:datatype ( xsd:string xsd:langString ) .
ex:BadProp a sh:PropertyShape ; sh:path ex:name ; sh:maxCount 0 .
ex:Dummy a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property ex:BadProp {| sh:deactivated true |} .
"#;

/// 对照：同 shapes 去语句级 deactivated 注解（BadProp maxCount 0 生效 → 违例）
const SHAPES_RDF12_FORMS_LIVE: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property ex:NameTypeProp ;
  sh:expression true .
ex:NameTypeProp a sh:PropertyShape ;
  sh:path ex:name ;
  sh:datatype ( xsd:string xsd:langString ) .
ex:BadProp a sh:PropertyShape ; sh:path ex:name ; sh:maxCount 0 .
ex:Dummy a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property ex:BadProp .
"#;

#[tokio::test]
async fn int102_shacl_rdf12_forms_end_to_end() {
    let base = spawn(app_with(seed_person(true))).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");
    // ①三形态全生效 → conforms：datatype 列表并集放行 string；deactivated 跳过
    // BadProp；shnex:constant true 表达式不产违例（切换前 body 装载 400）
    let (status, _, body) = post_shacl(&client, &url, TURTLE, SHAPES_RDF12_FORMS, None).await;
    assert_eq!(status, 200, "1.2 三形态合规 → 200，body={body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true, "{body}");
    // ②对照：去 deactivated → BadProp maxCount 0 命中 name → 422
    let (status, _, body) = post_shacl(&client, &url, TURTLE, SHAPES_RDF12_FORMS_LIVE, None).await;
    assert_eq!(status, 422, "deactivated 摘除后必违例 → 422，body={body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], false);
}

// 覆盖:测试设计§3.3 INT-103（批 S T5/T7，ADR-S4「sh:entailment sh:Rules 生产集成面」）：
// shapes 图声明 `sh:entailment sh:Rules` → validate 前先执行规则，推理三元组并入
// 数据视图（引擎层集成，HTTP 全链端到端）；对照面 = 摘除声明 → 规则不执行 → 同
// 数据违例 422。规则形态 = 套件 global-symmetric 微缩（图级 sh:declare 前缀收集 +
// 迭代至不动点 + 推新对基图查重——逆推回断言项不重复派生）。
const SHAPES_ENTAIL_RULES: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:G
  a sh:ShapesGraph ;
  sh:entailment sh:Rules ;
  sh:declare [ sh:prefix "ex" ; sh:namespace "http://ex/" ] .
ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [ sh:path ex:friend ; sh:minCount 1 ] .
ex:SymRule
  a sh:SPARQLRule ;
  sh:construct """
CONSTRUCT { ?o ?p ?s . } WHERE { ?p a ex:SymmetricProperty . ?s ?p ?o . }
""" .
"#;

/// 对照：同 shapes 去 entailment 声明（规则在图但不执行——规范：未声明不推理）
const SHAPES_ENTAIL_RULES_OFF: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:G
  a sh:ShapesGraph ;
  sh:declare [ sh:prefix "ex" ; sh:namespace "http://ex/" ] .
ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [ sh:path ex:friend ; sh:minCount 1 ] .
ex:SymRule
  a sh:SPARQLRule ;
  sh:construct """
CONSTRUCT { ?o ?p ?s . } WHERE { ?p a ex:SymmetricProperty . ?s ?p ?o . }
""" .
"#;

/// 种对称属性场景：bob→caren 单向友边 + 类型声明（caren 无友——规则逆推补齐）
fn seed_symmetric() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in [
        Quad::triple(t_nn("bob"), rdf_type(), t_nn("Person")),
        Quad::triple(t_nn("caren"), rdf_type(), t_nn("Person")),
        Quad::triple(t_nn("bob"), nn("friend"), t_nn("caren")),
        Quad::triple(t_nn("friend"), rdf_type(), t_nn("SymmetricProperty")),
    ] {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

#[tokio::test]
async fn int103_shacl_entailment_rules_end_to_end() {
    let base = spawn(app_with(seed_symmetric())).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");
    // ① entailment 声明在位：规则先执行 → caren 逆推得 ex:friend ex:bob →
    //    minCount 1 满足 → conforms → 200
    let (status, _, body) = post_shacl(&client, &url, TURTLE, SHAPES_ENTAIL_RULES, None).await;
    assert_eq!(
        status, 200,
        "entailment 推理补齐 → conforms → 200，body={body}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true, "{body}");
    // ② 对照：摘除声明 → 规则不执行 → caren 无 ex:friend → minCount 违例 → 422
    let (status, _, body) = post_shacl(&client, &url, TURTLE, SHAPES_ENTAIL_RULES_OFF, None).await;
    assert_eq!(status, 422, "未声明不推理 → caren 违例 → 422，body={body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], false);
}

#[tokio::test]
async fn issue_107_shacl_endpoint_rule_template_urn_param_end_to_end() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(t_nn("alice"), rdf_type(), t_nn("Person")))
            .unwrap();
        tx.insert(&Quad::triple(
            t_nn("alice"),
            nn("rawName"),
            plain_lit("Alice"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let base = spawn(app_with(ds)).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/shacl");

    let shapes_ok = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
<http://example.org/rules> sh:entailment sh:Rules .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://ex/" ] .
<urn:x:CopyTemplate>
  a sh:SPARQLRuleTemplate ;
  sh:prefixes ex: ;
  sh:parameter [ sh:path <urn:x:targetProp> ; sh:nodeKind sh:IRI ] ;
  sh:construct """
    CONSTRUCT { $this $targetProp ?v . }
    WHERE { $this ex:rawName ?v . }
  """ .
ex:PersonShape
  a sh:NodeShape ;
  sh:targetClass ex:Person ;
  sh:property [ sh:path ex:derivedName ; sh:minCount 1 ] ;
  sh:rule [
    a <urn:x:CopyTemplate> ;
    <urn:x:targetProp> ex:derivedName ;
  ] .
"#;
    let (status, _, body) = post_shacl(&client, &url, TURTLE, shapes_ok, None).await;
    assert_eq!(
        status, 200,
        "URN param template rule must pass minCount: {body}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["head"]["conforms"], true, "{body}");

    let shapes_bad = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
<http://example.org/rules> sh:entailment sh:Rules .
<urn:x:BadTemplate>
  a sh:SPARQLRuleTemplate ;
  sh:parameter [ sh:path <urn:targetProp> ] ;
  sh:construct "CONSTRUCT { } WHERE { }" .
ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule [ a <urn:x:BadTemplate> ] .
"#;
    let (bad_status, _, bad_body) = post_shacl(&client, &url, TURTLE, shapes_bad, None).await;
    assert_eq!(
        bad_status, 400,
        "invalid single-colon URN param must return 400: {bad_body}"
    );
}
