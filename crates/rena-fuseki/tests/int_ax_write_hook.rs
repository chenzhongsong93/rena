//! 批 AX（全写面物化 hook 统一，ADR-AX1~AX3）：GSP/bulk-insert/action 三写面
//! 挂载 + 默认图过滤语义。INT-181~184。
//!
//! 批 AV 已知边界收口：派生面不再滞后（GSP/bulk/action 写即时物化）。

mod common;

use common::spawn;
use rena_fuseki::state::ReasonerConfig;
use rena_storage::MemoryDataset;
use std::collections::{HashMap, HashSet};

const DS: &str = "d";
const RDFS: &str = "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>";

fn reasoning_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router_full_with_reasoning(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(ReasonerConfig::OwlRl),
        0,
        0,
        0,
        None,
    )
}

async fn count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("content-type", "application/sparql-query")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body = resp.text().await.unwrap();
    let i = body.find("\"value\"").unwrap();
    let tail = &body[i..];
    let colon = tail.find(':').unwrap();
    let rest = &tail[colon + 1..];
    let o1 = rest.find('"').unwrap() + 1;
    let o2 = o1 + rest[o1..].find('"').unwrap();
    rest[o1..o2].parse().unwrap()
}

// ---------------------------------------------------------------------------
// INT-181：GSP 三动词物化——POST 后派生立即可见 + PUT/DELETE 级联
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int181_gsp_all_verbs_materialize() {
    let base = spawn(reasoning_app()).await;
    let client = reqwest::Client::new();
    // POST（默认图）：c1⊑c2 → c2⊑c3 两次写入后闭包可见
    for body in [
        "<http://ex/c1> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c2> .\n",
        "<http://ex/c2> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c3> .\n",
    ] {
        let resp = client
            .post(format!("{base}/dataset/{DS}/data?default"))
            .header("content-type", "text/turtle")
            .body(body)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ <http://ex/c1> rdfs:subClassOf <http://ex/c3> }}"),
    )
    .await;
    assert_eq!(n, 1, "GSP POST 后传递派生即时可见");
    // DELETE：删 c2⊑c3 → c1⊑c3 级联回收
    let resp = client
        .delete(format!("{base}/dataset/{DS}/data?default"))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success() || resp.status() == reqwest::StatusCode::NO_CONTENT);
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ ?s ?p <http://ex/c3> }}"),
    )
    .await;
    assert_eq!(
        n, 0,
        "GSP DELETE 清数据面（含派生——空体公理派生语义性保留）"
    );
    // PUT：整图替换（新链 c4⊑c5⊑c6）→ 闭包即时
    let resp = client
        .put(format!("{base}/dataset/{DS}/data?default"))
        .header("content-type", "text/turtle")
        .body(
            "<http://ex/c4> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c5> .\n<http://ex/c5> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c6> .\n",
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ <http://ex/c4> rdfs:subClassOf <http://ex/c6> }}"),
    )
    .await;
    assert_eq!(n, 1, "GSP PUT 后闭包即时可见");
}

// ---------------------------------------------------------------------------
// INT-182：bulk-insert 物化——写后派生立即可见（含命名图写不进默认图闭包）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int182_bulk_insert_materializes() {
    let base = spawn(reasoning_app()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/oag/bulk-insert"))
        .header("content-type", "text/turtle")
        .body(
            "<http://ex/c1> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c2> .\n<http://ex/c2> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c3> .\n",
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "bulk 装入");
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ <http://ex/c1> rdfs:subClassOf <http://ex/c3> }}"),
    )
    .await;
    assert_eq!(n, 1, "bulk 写后传递派生即时可见");
}

// ---------------------------------------------------------------------------
// INT-183：命名图过滤语义——GSP 命名图写大量边 → 默认图闭包零污染
//（ADR-AX1：ReasonerSession 单图物化 = default_graph；命名图 quad 不进闭包）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int183_named_graph_isolation() {
    let base = spawn(reasoning_app()).await;
    let client = reqwest::Client::new();
    // 命名图写入推理链（若不过滤将污染默认图闭包——派生落默认图可检测）
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?graph=urn:g1"))
        .header("content-type", "text/turtle")
        .body(
            "<http://ex/c1> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c2> .\n<http://ex/c2> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c3> .\n",
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    // 默认图零污染：全部三 quad 不在默认图（含潜在派生）
    for s in ["c1", "c2", "c3"] {
        let n = count(
            &client,
            &base,
            &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ ?x ?p <http://ex/{s}> }}"),
        )
        .await;
        assert_eq!(n, 0, "命名图写不进默认图闭包（{s}）");
    }
    // 默认图写入后正常闭包（对照：过滤不影响默认图物化本身）
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("content-type", "text/turtle")
        .body("<http://ex/d1> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/d2> .\n<http://ex/d2> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/d3> .\n")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ <http://ex/d1> rdfs:subClassOf <http://ex/d3> }}"),
    )
    .await;
    assert_eq!(n, 1, "默认图写正常物化（过滤不误伤）");
}

// ---------------------------------------------------------------------------
// INT-184：action 写面物化——Action 编辑集应用后即时派生（审计图 quad 过滤）
// ---------------------------------------------------------------------------
const ACTIONS_DOC: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX ex: <https://ex.dev/ns/>
<https://ex.dev/action/AddChain> a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:a ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:b ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "PREFIX ex: <https://ex.dev/ns/> DELETE {} INSERT { ?a ex:linked ?b } WHERE {}" .
"#;

fn action_reasoning_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let mount = rena_fuseki::action_http::load_actions_bytes(ACTIONS_DOC.as_bytes(), "test")
        .expect("actions 装载");
    rena_fuseki::build_router_full_with_reasoning(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
        None,
        None,
        None,
        Some(std::sync::Arc::new(mount)),
        None,
        None,
        Some(ReasonerConfig::OwlRl),
        0,
        0,
        0,
        None,
    )
}

#[tokio::test]
async fn int184_action_write_materializes() {
    let base = spawn(action_reasoning_app()).await;
    let client = reqwest::Client::new();
    // 先经 GSP 装一条 subClassOf 链（物化激活）
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("content-type", "text/turtle")
        .body(
            "<http://ex/c1> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c2> .\n<http://ex/c2> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/c3> .\n",
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    // action 提交（默认图插 ex:linked 边——经七阶段管线 + 写后物化 hook）
    let resp = client
        .post(format!("{base}/dataset/{DS}/action/AddChain"))
        .header("content-type", "application/json")
        .body(r#"{"params": {"a": {"@id": "http://ex/x1"}, "b": {"@id": "http://ex/x2"}}}"#)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "action 提交：{}",
        resp.text().await.unwrap_or_default()
    );
    // action 写入可见（编辑集生效）
    let n = count(
        &client,
        &base,
        "PREFIX ex: <https://ex.dev/ns/> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/x1> ex:linked <http://ex/x2> }",
    )
    .await;
    assert_eq!(n, 1, "action 编辑集生效");
    // 既有派生保持（hook 未破坏闭包——审计图 quad 被过滤不污染默认图）
    let n = count(
        &client,
        &base,
        &format!("{RDFS} SELECT (COUNT(*) AS ?n) WHERE {{ <http://ex/c1> rdfs:subClassOf <http://ex/c3> }}"),
    )
    .await;
    assert_eq!(n, 1, "action 写后既有派生保持（物化 hook 幂等）");
}
