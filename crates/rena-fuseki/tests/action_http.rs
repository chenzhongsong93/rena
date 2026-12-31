//! 批 AO（ADR-AO1/AO3：action HTTP 挂载 + rena-oag 六原语最小集）行为锁。
//!
//! INT-150~156：action 端点提交全链（模板路径 + 函数路径）/ 参数校验 422
//! 结构化 / 准则拒绝 + 审计图写入 / 未知 type 404 + 列表端点 / bulk-insert
//! 单事务提交 / bulk-insert 超限 413 + 坏数据 400 零残留 / auth Write 档。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test action_http`——common::spawn 内建守卫。

mod common;

use common::spawn;
use rena_action::function::{FunctionCx, Params};
use rena_action::{ActionError, ActionFunction, EditSet};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Arc;

const DATASET: &str = "default";
const AT_NS: &str = "https://ex.dev/action/";
/// 审计图（rena-action vocab 单源常量值）
const AUDIT_GRAPH: &str = "urn:rena:sys:audit";

/// ActionType 定义文档（谓词表照深查 01 §4.1；三类：
/// TplSetFlag = 模板路径无准则；UpdateChapterWordCount = 函数路径 + 存在性
/// 准则〔批 AN ACT 测试 DOC_CRITERIA_WRITE 同款〕；AmbigOne/AmbigTwo = 同
/// 本地名歧义对）
const ACTIONS_DOC: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/TplSetFlag>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:node ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:value ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { ?node <https://ex.dev/ns/flag> ?value } WHERE {}" .

<https://ex.dev/action/UpdateChapterWordCount>
    a rena:ActionType ;
    rena:version 3 ;
    rena:targetClass ex:Chapter ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapterId ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:wordCount ; sh:datatype xsd:integer ; sh:minInclusive 0 ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:submissionCriteria [
        sh:select "SELECT $this WHERE { FILTER NOT EXISTS { ?c <https://ex.dev/ns/chapterId> $chapterId } }" ;
        sh:message "章节不存在，无法更新字数"
    ] ;
    rena:functionRule <https://ex.dev/fn/setWordCount> .

<https://ex.dev/ambig/one/Target>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "INSERT { <https://ex.dev/ns/a> <https://ex.dev/ns/b> <https://ex.dev/ns/c> } WHERE {}" .

<https://ex.dev/ambig/two/Target>
    a rena:ActionType ;
    rena:version 2 ;
    rena:updateTemplate "INSERT { <https://ex.dev/ns/x> <https://ex.dev/ns/y> <https://ex.dev/ns/z> } WHERE {}" .
"#;

/// 字数写入函数（函数路径全链装置：按 chapterId 查章节节点 → 写 wordCount）
struct SetWordCountFn;

impl ActionFunction for SetWordCountFn {
    fn iri(&self) -> &str {
        "https://ex.dev/fn/setWordCount"
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, params: &Params, cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let chapter_id = params
            .get("chapterId")
            .ok_or_else(|| ActionError::IllegalEdit("chapterId 缺失".into()))?;
        let word_count = params
            .get("wordCount")
            .ok_or_else(|| ActionError::IllegalEdit("wordCount 缺失".into()))?
            .clone();
        // 只读图访问（TripleSource 式——找 chapterId 对应章节节点；数据谓语 =
        // ACTIONS_DOC 准则查询/播种语料同款斜杠形态 IRI）
        let pred = NamedNode::new("https://ex.dev/ns/chapterId");
        let chapter = cx
            .graph
            .quads(None, Some(&pred), Some(chapter_id))
            .next()
            .ok_or_else(|| ActionError::IllegalEdit("章节不存在（函数视图）".into()))?;
        let mut es = EditSet::new();
        es.push(
            rena_action::QuadEdit::Insert(Quad::triple(
                chapter.s.clone(),
                NamedNode::new("https://ex.dev/ns/wordCount"),
                word_count,
            )),
            rena_action::EditProvenance {
                source: rena_action::EditSource::Function(self.iri().to_string()),
                params: vec!["chapterId".into(), "wordCount".into()],
            },
        );
        Ok(es)
    }
}

/// action 挂载应用（registry 注入测试函数——生产装载面只注册 ActionType，
/// 函数注册归部署方代码〔ADR-AO1 装配裁决〕）
fn action_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let mount = rena_fuseki::action_http::load_actions_bytes(ACTIONS_DOC.as_bytes(), "test-doc")
        .expect("actions 装载");
    mount.registry.register_function(Arc::new(SetWordCountFn));
    rena_fuseki::build_router_full_with_actions(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        None,
        None,
        None,
        None,
        Some(Arc::new(mount)),
    )
}

/// 未挂载 action 面应用（None = 禁用零行为变化对照）
fn no_action_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router_full_with_actions(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        None,
        None,
        None,
        None,
        None,
    )
}

async fn post_action(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    body: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/dataset/{DATASET}/action/{path}"))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn select_count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "查询非 200：{sparql}\n{json}");
    json["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("COUNT 响应缺 n.value：{json}"))
        .parse()
        .unwrap()
}

async fn gsp_post_turtle(
    client: &reqwest::Client,
    base: &str,
    target: &str,
    body: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/dataset/{DATASET}/data?{target}"))
        .header("Content-Type", "text/turtle")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

// 覆盖：测试设计批 AO 段 INT-150（action 端点提交全链：模板路径 + 函数路径
// ——参数 JSON → SHACL 校验 → 管线 → ActionReceipt + 数据可见 + 幂等重提交）
#[tokio::test]
async fn int150_action_submit_full_chain() {
    let base = spawn(action_app()).await;
    let client = reqwest::Client::new();
    // —— 模板路径全链：JSON 值→Term（@id IRI + 整数）→ 模板实例化 → 提交
    let resp = post_action(
        &client,
        &base,
        "TplSetFlag",
        r#"{"params": {"node": {"@id": "https://ex.dev/ns/ch1"}, "value": 42}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "模板路径提交 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "Committed", "回执状态：{body}");
    assert_eq!(body["edits_applied"], 1, "编辑条数：{body}");
    assert!(
        body["exec_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("urn:rena:action:exec/"),
        "exec_id 形态：{body}"
    );
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { <https://ex.dev/ns/ch1> <https://ex.dev/ns/flag> ?v }",
    )
    .await;
    assert_eq!(n, 1, "模板路径写入可见");
    // —— 函数路径全链：注册函数（mount.registry 注入）+ 存在性准则通过
    // 章节数据播种（GSP POST ?default）
    let resp = gsp_post_turtle(
        &client,
        &base,
        "default",
        "<https://ex.dev/ns/ch/12> <https://ex.dev/ns/chapterId> \"12\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
    )
    .await;
    assert_eq!(resp.status(), 200, "章节播种");
    let resp = post_action(
        &client,
        &base,
        "UpdateChapterWordCount",
        r#"{"params": {"chapterId": 12, "wordCount": 5012}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "函数路径提交 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "Committed", "函数路径回执：{body}");
    assert_eq!(body["edits_applied"], 1, "函数路径编辑条数：{body}");
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { <https://ex.dev/ns/ch/12> <https://ex.dev/ns/wordCount> ?v }",
    )
    .await;
    assert_eq!(n, 1, "函数路径写入可见");
    // 幂等：同参重提交（INSERT 已存在 no-op）——Committed + 内容不膨胀
    let resp = post_action(
        &client,
        &base,
        "TplSetFlag",
        r#"{"params": {"node": {"@id": "https://ex.dev/ns/ch1"}, "value": 42}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "幂等重提交 200");
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { <https://ex.dev/ns/ch1> <https://ex.dev/ns/flag> ?v }",
    )
    .await;
    assert_eq!(n, 1, "幂等：内容不膨胀（集合语义）");
}

// 覆盖：测试设计批 AO 段 INT-151（参数校验 422 结构化——SHACL 违例报告
// sparql-results+json 形态 + 违例字段可读 + 零写入）
#[tokio::test]
async fn int151_action_param_validation_422_structured() {
    let base = spawn(action_app()).await;
    let client = reqwest::Client::new();
    // wordCount 传字符串（shape 要 xsd:integer）→ 422 + 结构化 report
    let resp = post_action(
        &client,
        &base,
        "UpdateChapterWordCount",
        r#"{"params": {"chapterId": 12, "wordCount": "not-a-number"}}"#,
    )
    .await;
    assert_eq!(resp.status(), 422, "参数校验失败 422");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "param_validation", "错误类别：{body}");
    let report = &body["report"];
    assert_eq!(
        report["head"]["conforms"], false,
        "conforms=false：{report}"
    );
    let bindings = report["results"]["bindings"]
        .as_array()
        .expect("结构化 violations 非空");
    assert!(!bindings.is_empty(), "至少一条违例：{report}");
    // 违例字段可读（focusNode/resultPath/message——SHACL 标准报告面）
    let any_path = bindings
        .iter()
        .any(|b| b.get("resultPath").is_some() || b.get("message").is_some());
    assert!(any_path, "违例条目携带 resultPath/message：{bindings:?}");
    // 参数形态面 400：数组值/未知参数名/坏 JSON
    let resp = post_action(
        &client,
        &base,
        "TplSetFlag",
        r#"{"params": {"node": ["a"]}}"#,
    )
    .await;
    assert_eq!(resp.status(), 400, "数组参数值 400");
    let resp = post_action(&client, &base, "TplSetFlag", r#"{"params": {"nope": 1}}"#).await;
    assert_eq!(resp.status(), 400, "未声明参数名 400（UnknownParam）");
    let resp = post_action(&client, &base, "TplSetFlag", "{not json").await;
    assert_eq!(resp.status(), 400, "坏 JSON 400");
    // 零写入
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 0, "失败提交零写入");
}

// 覆盖：测试设计批 AO 段 INT-152（准则拒绝 422 携 sh:message + 审计零残留；
// 成功提交后审计图 urn:rena:sys:audit 写入断言〔ActionExecution/actionType/
// status/edit〕）
#[tokio::test]
async fn int152_action_criteria_and_audit_graph() {
    let base = spawn(action_app()).await;
    let client = reqwest::Client::new();
    // 章节数据（chapterId=12 存在；chapterId=99 不存在）
    let resp = gsp_post_turtle(
        &client,
        &base,
        "default",
        "<https://ex.dev/ns/ch/12> <https://ex.dev/ns/chapterId> \"12\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
    )
    .await;
    assert_eq!(resp.status(), 200, "章节播种");
    // 准则拒绝：chapterId=99 → 422 + sh:message 传播
    let resp = post_action(
        &client,
        &base,
        "UpdateChapterWordCount",
        r#"{"params": {"chapterId": 99, "wordCount": 1}}"#,
    )
    .await;
    assert_eq!(resp.status(), 422, "准则失败 422");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "criteria_failed", "错误类别：{body}");
    assert_eq!(
        body["message"], "章节不存在，无法更新字数",
        "sh:message 传播：{body}"
    );
    // 准则拒绝 → 审计零残留（事务内失败同滚——批 ACT-010 同语义 HTTP 面）
    let audit_n = select_count(
        &client,
        &base,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AUDIT_GRAPH}> {{ ?s ?p ?o }} }}"),
    )
    .await;
    assert_eq!(audit_n, 0, "准则拒绝零审计残留");
    // 成功提交 → 审计图写入（头部 + quoted triple 编辑）
    let resp = post_action(
        &client,
        &base,
        "UpdateChapterWordCount",
        r#"{"params": {"chapterId": 12, "wordCount": 5012}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "准则通过提交 200");
    let audit_n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AUDIT_GRAPH}> {{ \
             ?s a <https://rena.dev/ns/ActionExecution> ; \
                <https://rena.dev/ns/actionType> <{AT_NS}UpdateChapterWordCount> ; \
                <https://rena.dev/ns/status> <https://rena.dev/ns/Committed> ; \
                <https://rena.dev/ns/actionTypeVersion> ?v }} }}"
        ),
    )
    .await;
    assert_eq!(audit_n, 1, "审计头部（type/actionType/status/version）写入");
    // 审计编辑面：quoted triple（rena:edit << ch/12 wordCount 5012 >>）
    let edit_n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AUDIT_GRAPH}> {{ \
             ?s <https://rena.dev/ns/edit> ?qt }} }}"
        ),
    )
    .await;
    assert_eq!(edit_n, 1, "审计 rena:edit quoted triple 写入");
}

// 覆盖：测试设计批 AO 段 INT-153（未知 type 404 + 列表端点 + 本地名歧义
// 404 指引全 IRI + 全 IRI 形态提交 + 未挂载面 404）
#[tokio::test]
async fn int153_action_unknown_list_ambiguous_unmounted() {
    let base = spawn(action_app()).await;
    let client = reqwest::Client::new();
    // 未知本地名 → 404
    let resp = post_action(&client, &base, "NoSuchType", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "未知 type 404");
    // 列表端点：三类挂载（IRI + version，装载序）
    let resp = client
        .get(format!("{base}/dataset/{DATASET}/action"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "列表 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    let types = body["actionTypes"].as_array().expect("actionTypes 数组");
    assert_eq!(types.len(), 4, "四个挂载类型：{types:?}");
    let wc = types
        .iter()
        .find(|t| t["iri"].as_str().unwrap() == format!("{AT_NS}UpdateChapterWordCount"))
        .expect("UpdateChapterWordCount 在列");
    assert_eq!(wc["version"], 3, "version 传播");
    // 本地名歧义（ambig/one/Target 与 ambig/two/Target 同本地名 Target）→
    // 404 + 指引全 IRI 形态（不静默择一）
    let resp = post_action(&client, &base, "Target", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "本地名歧义 404");
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("actionType"),
        "歧义响应指引全 IRI 形态：{text}"
    );
    // 全 IRI 形态提交（歧义回退面）：query 参数携带完整 IRI
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/action?actionType={AT_NS}UpdateChapterWordCount"
        ))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"chapterId": 12, "wordCount": 1}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 422, "全 IRI 形态可达（准则按数据判 422）");
    // 全 IRI 未注册 → 404
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/action?actionType=urn:nope"
        ))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "全 IRI 未注册 404");
    // 未挂载面（无 --actions-file）：POST/GET 均 404（零行为变化对照）
    let base2 = spawn(no_action_app()).await;
    let resp = post_action(&client, &base2, "TplSetFlag", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "未挂载 POST 404");
    let resp = client
        .get(format!("{base2}/dataset/{DATASET}/action"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未挂载 GET 404");
}

// 覆盖：测试设计批 AO 段 INT-154（bulk-insert Turtle 单事务提交 + ?graph=
// 命名图目标 + 图名覆盖 + 幂等）
#[tokio::test]
async fn int154_bulk_insert_single_tx_named_graph() {
    let base = spawn(no_action_app()).await; // bulk-insert 恒可用（不依赖挂载）
    let client = reqwest::Client::new();
    // 默认图（缺省目标）
    let turtle = "<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .\n\
                  <https://ex.dev/ns/c> <https://ex.dev/ns/p> \"lit\" .\n\
                  <https://ex.dev/ns/d> <https://ex.dev/ns/p> <https://ex.dev/ns/e> .";
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body(turtle)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "bulk-insert 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["applied"], 3, "applied = 编辑集条数：{body}");
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 3, "默认图单事务提交可见");
    // 幂等：同 body 重提交 → applied 同计数 + 内容不膨胀
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body(turtle)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "幂等重提交 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["applied"], 3, "幂等 applied 口径（集合语义）：{body}");
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 3, "幂等内容不膨胀");
    // ?graph= 命名图目标（体内无图名 → 落目标图）
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/oag/bulk-insert?graph=https://ex.dev/ns/g1"
        ))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/x> <https://ex.dev/ns/p> <https://ex.dev/ns/y> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "命名图 bulk 200");
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <https://ex.dev/ns/g1> { ?s ?p ?o } }",
    )
    .await;
    assert_eq!(n, 1, "命名图目标写入可见");
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 3, "命名图批不落默认图");
    // 体内图名被目标参数覆盖（GSP §4.2 同口径）：TriG 载荷图名被 ?graph= 覆盖
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/oag/bulk-insert?graph=https://ex.dev/ns/g2"
        ))
        .header("Content-Type", "application/trig")
        .body("GRAPH <https://ex.dev/ns/g1> { <https://ex.dev/ns/z> <https://ex.dev/ns/p> <https://ex.dev/ns/w> . }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "TriG 载荷 bulk 200");
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <https://ex.dev/ns/g2> { ?s ?p ?o } }",
    )
    .await;
    assert_eq!(n, 1, "体内图名被 ?graph= 目标覆盖（不落 g1）");
    // ?graph= 与 ?default 同现 → 400
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/oag/bulk-insert?graph=https://ex.dev/ns/g&default"
        ))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "graph/default 同现 400");
    // ?annotations= v2 显式拒绝（不静默忽略）
    let resp = client
        .post(format!(
            "{base}/dataset/{DATASET}/oag/bulk-insert?annotations=x"
        ))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "annotations v2 显式拒绝");
}

// 覆盖：测试设计批 AO 段 INT-155（bulk-insert 超限 413〔MAX_EDIT_SET 100k〕
// + 坏数据 400 零残留）
#[tokio::test]
async fn int155_bulk_insert_too_large_and_bad_data() {
    let base = spawn(no_action_app()).await;
    let client = reqwest::Client::new();
    // 超限：100_001 条 → 413（EditSetTooLarge——rena-oag 单源校验）
    let mut huge = String::with_capacity(8 * 1024 * 1024);
    for i in 0..=100_000 {
        huge.push_str(&format!(
            "<https://ex.dev/ns/s{i}> <https://ex.dev/ns/p> <https://ex.dev/ns/o> .\n"
        ));
    }
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 413, "超限 413（100_001 > MAX_EDIT_SET）");
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 0, "超限批零残留");
    // 坏数据：Turtle 语法错误 → 400 + 零残留（解析先行于事务——结构性零残留）
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/a> <https://ex.dev/ns/p> 坏语法 .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "坏 Turtle 400");
    let n = select_count(&client, &base, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }").await;
    assert_eq!(n, 0, "坏数据批零残留");
    // 未识别 Content-Type → 415（GSP parser_for_content_type 复用）
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "application/x-unknown")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 415, "未识别 Content-Type 415");
    // dataset 不存在 → 404
    let resp = client
        .post(format!("{base}/dataset/no-such/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "dataset 不存在 404");
}

/// 测试用认证策略（有 Authorization 头即过 + 固定身份——INT-156 auth/ACL
/// Write 档装置；生产实现 = rena-server BasicAuthUsers）
struct AlwaysAuth;

impl rena_fuseki::auth::AuthPolicy for AlwaysAuth {
    fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
        if headers.get(axum::http::header::AUTHORIZATION).is_some() {
            Ok(())
        } else {
            Err("no credentials".into())
        }
    }
    fn authenticate(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<rena_fuseki::auth::VerifiedUser, String> {
        self.verify(headers)?;
        Ok(rena_fuseki::auth::VerifiedUser {
            tenant: "default".into(),
            user: "alice".into(),
        })
    }
}

// 覆盖：测试设计批 AO 段 INT-156（action/bulk-insert 端点过 auth——无凭证
// 401 / 有凭证放行；audit submittedBy 身份传播）
#[tokio::test]
async fn int156_action_auth_and_user_propagation() {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let mount = rena_fuseki::action_http::load_actions_bytes(ACTIONS_DOC.as_bytes(), "test-doc")
        .expect("actions 装载");
    mount.registry.register_function(Arc::new(SetWordCountFn));
    let app = rena_fuseki::build_router_full_with_actions(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        Some(Arc::new(AlwaysAuth)),
        None,
        None,
        None,
        Some(Arc::new(mount)),
    );
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    // 无凭证 → 401（auth 层最外拦——探活外全保护）
    let resp = client
        .get(format!("{base}/dataset/{DATASET}/action"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "无凭证 GET 列表 401");
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/bulk-insert"))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "无凭证 bulk-insert 401");
    // 任意 basic 头（策略恒过）→ 放行 + 审计 submittedBy 身份传播
    // （章节播种 + 函数路径提交 → 审计 rena:submittedBy urn:rena:user:default:alice）
    let auth_client = reqwest::Client::new();
    let resp = auth_client
        .post(format!("{base}/dataset/{DATASET}/data?default"))
        .basic_auth("alice", Some("pw"))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/ch/12> <https://ex.dev/ns/chapterId> \"12\"^^<http://www.w3.org/2001/XMLSchema#integer> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "播种放行");
    let resp = auth_client
        .post(format!(
            "{base}/dataset/{DATASET}/action/UpdateChapterWordCount"
        ))
        .basic_auth("alice", Some("pw"))
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"chapterId": 12, "wordCount": 77}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "认证提交放行");
    // 审计 submittedBy 断言（查询面同过 auth——basic 头随行）
    let resp = auth_client
        .post(format!("{base}/dataset/{DATASET}/sparql"))
        .basic_auth("alice", Some("pw"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AUDIT_GRAPH}> {{ \
             ?s <https://rena.dev/ns/submittedBy> <urn:rena:user:default:alice> }} }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "审计查询放行");
    let json: serde_json::Value = resp.json().await.unwrap();
    let n: i64 = json["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(n, 1, "审计 submittedBy = VerifiedUser IRI 化传播");
}
