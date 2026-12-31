//! 批 AP（ADR-AP2/AP3：OAG tools 注册表 + 审计 calls 档）HTTP 行为锁。
//!
//! INT-159~163：发现端点三层列表 + 未装配对照 / DataTool 调用全链〔参数
//! 绑定 + 结果 JSON + 审计 calls 档写入〕/ 审计 Off 零写入 + Full 拒绝注册 /
//! LogicTool/ActionTool 分派 / tools 端点 auth Read 档 + DataTool 注入面反例。
//! INT-164（CLI 装配 fail-fast）在 rena tests/oag_tools_e2e.rs。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test oag_tools_http`——common::spawn 内建守卫。

mod common;

use common::spawn;
use rena_action::function::{FunctionCx, Params};
use rena_action::{ActionError, ActionFunction, EditSet};
use rena_storage::MemoryDataset;
use std::collections::HashMap;
use std::sync::Arc;

const DATASET: &str = "default";
const OAG: &str = "https://rena.dev/oag#";
const OAG_AUDIT_GRAPH: &str = "urn:rena:oag:audit";
const ACTION_AUDIT_GRAPH: &str = "urn:rena:sys:audit";

/// ActionType 定义（INT-162 ActionTool 委托目标：模板路径 SetFlag）
const ACTIONS_DOC: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex:   <https://ex.dev/ns#>

<https://ex.dev/action/SetFlag>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:node ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "INSERT { ?node <https://ex.dev/ns/flag> <https://ex.dev/ns/on> } WHERE {}" .
"#;

/// 三层工具定义（OAG-AP-1 同款扩展：+ quiet_lookup〔Off 档〕+ missing_fn
/// 〔未注册函数——漂移面〕）
const TOOLS_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/tool/SearchGraph>
    a oag:DataTool ;
    oag:name "search_graph" ;
    oag:description "按标签检索节点" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $query }" ;
    oag:param [ oag:pname "query" ; oag:ptype xsd:string ; oag:required true ] ;
    oag:param [ oag:pname "limit" ; oag:ptype xsd:integer ; oag:default 50 ] ;
    oag:auditLevel oag:calls .

<https://ex.dev/tool/QuietLookup>
    a oag:DataTool ;
    oag:name "quiet_lookup" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $query }" ;
    oag:param [ oag:pname "query" ; oag:required true ] ;
    oag:auditLevel oag:off .

<https://ex.dev/tool/Score>
    a oag:LogicTool ;
    oag:name "score" ;
    oag:functionIri <https://ex.dev/fn/score> .

<https://ex.dev/tool/MissingFn>
    a oag:LogicTool ;
    oag:name "missing_fn" ;
    oag:functionIri <https://ex.dev/fn/never-registered> .

<https://ex.dev/tool/ApplyFlag>
    a oag:ActionTool ;
    oag:name "apply_flag" ;
    oag:actionTypeIri <https://ex.dev/action/SetFlag> .
"#;

/// 评分函数（LogicTool 存在性检查目标——generate 不被调用，仅注册面）
struct ScoreFn;

impl ActionFunction for ScoreFn {
    fn iri(&self) -> &str {
        "https://ex.dev/fn/score"
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Ok(EditSet::new())
    }
}

/// 装配（auth/acl 可选注入——INT-163 消费）：action + oag tools 双挂载
///（tools 的 Logic/Action 分派经 mount.action 引用同源 ActionMount）
fn tools_app(
    auth: Option<Arc<dyn rena_fuseki::auth::AuthPolicy>>,
    acl: Option<Arc<dyn rena_fuseki::auth::AclPolicy>>,
) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let action_mount = Arc::new(
        rena_fuseki::action_http::load_actions_bytes(ACTIONS_DOC.as_bytes(), "test-actions")
            .expect("actions 装载"),
    );
    action_mount.registry.register_function(Arc::new(ScoreFn));
    let tools =
        rena_fuseki::oag_tools_http::load_oag_tools_bytes(TOOLS_DOC.as_bytes(), "test-tools")
            .expect("tools 装载");
    rena_fuseki::build_router_full_with_oag_tools(
        datasets,
        Vec::new(),
        Default::default(),
        None,
        false,
        auth,
        None,
        acl,
        None,
        Some(action_mount.clone()),
        Some(Arc::new(rena_fuseki::oag_tools_http::OagToolsMount {
            tools: Arc::new(tools),
            action: Some(action_mount),
        })),
    )
}

/// 未装配 tools 面应用（None = 禁用零行为变化对照；action 面挂载与否无关）
fn no_tools_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router_full_with_oag_tools(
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
        None,
    )
}

async fn post_tool(
    client: &reqwest::Client,
    base: &str,
    name: &str,
    body: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/dataset/{DATASET}/oag/tools/{name}"))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn select_count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
    select_count_auth(client, base, sparql, None).await
}

/// 带凭证变体（INT-163 auth 部署下的审计断言查询）
async fn select_count_auth(
    client: &reqwest::Client,
    base: &str,
    sparql: &str,
    auth: Option<&str>,
) -> i64 {
    let mut req = client
        .post(format!("{base}/dataset/{DATASET}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string());
    if let Some(a) = auth {
        req = req.header("Authorization", a);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("查询响应非 JSON：{text}"));
    assert_eq!(status, 200, "查询非 200：{sparql}\n{json}");
    json["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("COUNT 响应缺 n.value：{json}"))
        .parse()
        .unwrap()
}

/// 播种两条标签数据（GSP POST ?default；auth 部署下携带凭证头——INT-163）
async fn seed_labels(client: &reqwest::Client, base: &str, auth: Option<&str>) {
    let mut req = client
        .post(format!("{base}/dataset/{DATASET}/data?default"))
        .header("Content-Type", "text/turtle")
        .body(
            "<https://ex.dev/ns/n1> <https://ex.dev/ns/label> \"北镇抚司\" .\n\
             <https://ex.dev/ns/n2> <https://ex.dev/ns/label> \"锦衣卫\" .",
        );
    if let Some(a) = auth {
        req = req.header("Authorization", a);
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200, "标签播种");
}

// 覆盖：测试设计批 AP 段 INT-159（发现端点三层列表——name/type/description/
// params/auditLevel；ActionTool 附 actionType IRI + version；LogicTool 附
// functionIri；name 字典序 + 未装配面 404 对照 + 未知 dataset 404）
#[tokio::test]
async fn int159_oag_tools_discovery_three_layers() {
    let base = spawn(tools_app(None, None)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/dataset/{DATASET}/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "发现端点 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    let tools = body["tools"].as_array().expect("tools 数组");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        vec![
            "apply_flag",
            "missing_fn",
            "quiet_lookup",
            "score",
            "search_graph"
        ],
        "五工具 name 字典序：{body}"
    );
    // DataTool 全字段
    let search = tools.iter().find(|t| t["name"] == "search_graph").unwrap();
    assert_eq!(search["type"], "data", "类型 data");
    assert_eq!(search["description"], "按标签检索节点", "描述");
    assert_eq!(search["auditLevel"], "calls", "档位");
    let params = search["params"].as_array().expect("params 数组");
    assert_eq!(params.len(), 2, "双参数");
    assert_eq!(params[0]["name"], "query");
    assert_eq!(params[0]["required"], true);
    assert_eq!(
        params[0]["ptype"],
        "http://www.w3.org/2001/XMLSchema#string"
    );
    assert_eq!(params[1]["name"], "limit");
    assert_eq!(params[1]["default"], "50", "默认值词法");
    // LogicTool：functionIri；auditLevel 缺省 calls
    let score = tools.iter().find(|t| t["name"] == "score").unwrap();
    assert_eq!(score["type"], "logic");
    assert_eq!(score["functionIri"], "https://ex.dev/fn/score");
    assert_eq!(score["auditLevel"], "calls", "缺省档 = calls（论证 4）");
    // ActionTool：actionTypeIri + version（进程内注册表解析）
    let apply = tools.iter().find(|t| t["name"] == "apply_flag").unwrap();
    assert_eq!(apply["type"], "action");
    assert_eq!(apply["actionTypeIri"], "https://ex.dev/action/SetFlag");
    assert_eq!(apply["version"], 1, "version 传播");
    // quiet_lookup：off 档可见
    let quiet = tools.iter().find(|t| t["name"] == "quiet_lookup").unwrap();
    assert_eq!(quiet["auditLevel"], "off", "off 档位可见");

    // 未装配面：GET/POST 均 404（零行为变化对照）
    let base2 = spawn(no_tools_app()).await;
    let resp = client
        .get(format!("{base2}/dataset/{DATASET}/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未装配 GET 404");
    let resp = post_tool(&client, &base2, "search_graph", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "未装配 POST 404");
    // 未知 dataset → 404
    let resp = client
        .get(format!("{base}/dataset/no-such/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "dataset 不存在 404");
    // 未知工具 → 404
    let resp = post_tool(&client, &base, "no_such_tool", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "未知工具 404");
}

// 覆盖：测试设计批 AP 段 INT-160（DataTool 调用全链：params 绑定〔含
// default 补位〕→ 安全替换 → execute_query_with_config → sparql-results+
// json + 审计 calls 档写入断言〔ToolCall/oag:tool/oag:param 摘要/callStatus〕）
#[tokio::test]
async fn int160_data_tool_full_chain_and_calls_audit() {
    let base = spawn(tools_app(None, None)).await;
    let client = reqwest::Client::new();
    seed_labels(&client, &base, None).await;
    // 调用：query 命中 + limit 未传（default 50 补位——模板未引用，绑定不炸）
    let resp = post_tool(
        &client,
        &base,
        "search_graph",
        r#"{"params": {"query": "北镇抚司"}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "DataTool 调用 200");
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "application/sparql-results+json",
        "固定出口 sparql-results+json"
    );
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["head"]["vars"][0], "node", "投影变量：{json}");
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1, "单行命中：{json}");
    assert_eq!(
        bindings[0]["node"]["value"], "https://ex.dev/ns/n1",
        "{json}"
    );
    // 未命中查询：0 行（空解非 error）
    let resp = post_tool(
        &client,
        &base,
        "search_graph",
        r#"{"params": {"query": "不存在"}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "未命中 200");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["results"]["bindings"].as_array().unwrap().len(), 0);
    // 必填参数缺失 → 400
    let resp = post_tool(&client, &base, "search_graph", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 400, "必填缺失 400");
    // 未声明参数 → 400
    let resp = post_tool(
        &client,
        &base,
        "search_graph",
        r#"{"params": {"query": "x", "nope": 1}}"#,
    )
    .await;
    assert_eq!(resp.status(), 400, "未声明参数 400");
    // 坏 JSON → 400（请求级拒绝不审计）
    let resp = post_tool(&client, &base, "search_graph", "{not json").await;
    assert_eq!(resp.status(), 400, "坏 JSON 400");

    // 审计 calls 档写入（独立小事务——urn:rena:oag:audit 图）：
    // 2 次成功调用入审计（tool + callStatus ok + param 摘要），请求级拒绝
    //（400 × 3）不入审计
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}tool> \"search_graph\" ; <{OAG}callStatus> \"ok\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 2, "两次成功调用入审计（含 0 行命中——空解也是调用）");
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}param> \"query=北镇抚司\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "参数摘要 quad（name=value）写入");
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c a <{OAG}ToolCall> }} }}"
        ),
    )
    .await;
    // 2 成功（ok）+ 2 调用期失败（必填缺失/未声明参数——error 档也入审计，
    // ADR-AP3 触发口径：已解析工具的调用期失败均入审计）；坏 JSON = 请求级
    // 拒绝不入审计（否则 5）
    assert_eq!(
        n, 4,
        "ToolCall：成功 + 调用期失败均入审计（请求级拒绝除外）"
    );
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}tool> \"search_graph\" ; <{OAG}callStatus> \"error\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 2, "调用期失败（error 档）入审计");
}

// 覆盖：测试设计批 AP 段 INT-161（审计 Off 档零写入 + Full 档注册期拒绝 +
// 非法档位装载拒绝）
#[tokio::test]
async fn int161_audit_off_zero_and_full_rejected() {
    let base = spawn(tools_app(None, None)).await;
    let client = reqwest::Client::new();
    seed_labels(&client, &base, None).await;
    // Off 档工具调用成功 → 审计图零该工具条目
    let resp = post_tool(
        &client,
        &base,
        "quiet_lookup",
        r#"{"params": {"query": "北镇抚司"}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "Off 档工具调用 200");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        1,
        "查询正常返回"
    );
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}tool> \"quiet_lookup\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 0, "Off 档零写入");

    // Full 档：注册期拒绝（装载面 fail-fast——防静默错档）
    let full_doc = TOOLS_DOC.replace("oag:auditLevel oag:calls", "oag:auditLevel oag:full");
    let err = rena_fuseki::oag_tools_http::load_oag_tools_bytes(full_doc.as_bytes(), "full-doc")
        .expect_err("full 档装载应拒绝");
    assert!(
        err.contains("full") && err.contains("v3"),
        "指认 v3 预留：{err}"
    );
    // 非法档位个体
    let bad_doc = TOOLS_DOC.replace("oag:auditLevel oag:calls", "oag:auditLevel oag:verbose");
    let err = rena_fuseki::oag_tools_http::load_oag_tools_bytes(bad_doc.as_bytes(), "bad-doc")
        .expect_err("非法档位应拒绝");
    assert!(err.contains("auditLevel"), "指认档位字段：{err}");
    // 空文档（无工具声明）→ 拒
    let err = rena_fuseki::oag_tools_http::load_oag_tools_bytes(
        b"<https://ex.dev/ns/a> <https://ex.dev/ns/p> <https://ex.dev/ns/b> .",
        "empty-doc",
    )
    .expect_err("无工具声明应拒绝");
    assert!(err.contains("无工具声明"), "指认空文档：{err}");
}

// 覆盖：测试设计批 AP 段 INT-162（LogicTool/ActionTool 分派：LogicTool
// 已注册函数 → 400 v2 限化 Unsupported；未注册函数 → 404 漂移；ActionTool
// → 委托 action 管线全链 + 双层审计〔oag 调用层 + rena:sys:audit 行为层〕）
#[tokio::test]
async fn int162_logic_and_action_tool_dispatch() {
    let base = spawn(tools_app(None, None)).await;
    let client = reqwest::Client::new();
    seed_labels(&client, &base, None).await;

    // LogicTool（函数已注册）：v2 限化 400——ActionFunction 无查询面返回值 API
    let resp = post_tool(&client, &base, "score", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 400, "LogicTool 已注册函数 400 限化");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "unsupported", "错误类别：{body}");
    assert!(
        body["message"].as_str().unwrap_or("").contains("v3"),
        "指认 v3 归属：{body}"
    );
    // LogicTool（函数未注册）：404 漂移（深查 §6.3-7 调用期二次检查）
    let resp = post_tool(&client, &base, "missing_fn", r#"{"params": {}}"#).await;
    assert_eq!(resp.status(), 404, "未注册函数 404");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "unknown_function", "错误类别：{body}");

    // ActionTool：委托 action 管线（批 AO handler 公共函数）全链
    let resp = post_tool(
        &client,
        &base,
        "apply_flag",
        r#"{"params": {"node": {"@id": "https://ex.dev/ns/n1"}}}"#,
    )
    .await;
    assert_eq!(resp.status(), 200, "ActionTool 调用 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "Committed", "action 回执：{body}");
    assert_eq!(body["edits_applied"], 1, "编辑数：{body}");
    assert!(
        body["exec_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("urn:rena:action:exec/"),
        "exec_id 形态：{body}"
    );
    // 写入可见
    let n = select_count(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { <https://ex.dev/ns/n1> <https://ex.dev/ns/flag> ?v }",
    )
    .await;
    assert_eq!(n, 1, "ActionTool 写入可见");
    // ActionTool 参数校验失败（非 IRI 参数）→ 422（action 管线同构）
    let resp = post_tool(
        &client,
        &base,
        "apply_flag",
        r#"{"params": {"node": "not-an-iri"}}"#,
    )
    .await;
    assert_eq!(resp.status(), 422, "action 参数校验 422 同构");

    // 双层审计：oag 调用层（ToolCall/Committed/receipt=exec_id 摘要）
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}tool> \"apply_flag\" ; <{OAG}callStatus> \"Committed\" ; \
                <{OAG}receipt> ?r . FILTER(STRSTARTS(?r, \"urn:rena:action:exec/\")) }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "oag 调用层审计（receipt 摘要 = exec_id）");
    // 行为层：urn:rena:sys:audit 的 ActionExecution（批 AN 同事务审计——两层互补）
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{ACTION_AUDIT_GRAPH}> {{ \
             ?e a <https://rena.dev/ns/ActionExecution> ; \
                <https://rena.dev/ns/actionType> <https://ex.dev/action/SetFlag> }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "行为层审计（批 AN 同事务）双层互补");
    // 调用层审计 params 摘要（node=IRI 摘要词法）
    let n = select_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}param> \"node=https://ex.dev/ns/n1\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "IRI 参数摘要");
}

/// 测试用认证策略（INT-156 同型：有 Authorization 头即过；双身份装置——
/// Basic cm9vdDpwYXNz = root〔播种写面〕，其余 = alice）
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
        let root = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "Basic cm9vdDpwYXNz");
        Ok(rena_fuseki::auth::VerifiedUser {
            tenant: "default".into(),
            user: if root { "root".into() } else { "alice".into() },
        })
    }
    fn caller_profile(
        &self,
        _tenant: &str,
        user: &str,
    ) -> (
        rena_fuseki::auth::AuthPrincipalKind,
        rena_fuseki::auth::AuthMcpProfile,
    ) {
        if user == "root" {
            (
                rena_fuseki::auth::AuthPrincipalKind::SystemAdmin,
                rena_fuseki::auth::AuthMcpProfile::Admin,
            )
        } else {
            (
                rena_fuseki::auth::AuthPrincipalKind::HumanAuthor,
                rena_fuseki::auth::AuthMcpProfile::Author,
            )
        }
    }
}

/// 只读 ACL（INT-163 Read 档锁：Read 档全员放行——tools 面 GET/POST 均
/// Read 分类，Read-only 用户可发现+调用；Write/Admin 仅 root〔播种装置〕）
struct ReadOnlyAcl;

impl rena_fuseki::auth::AclPolicy for ReadOnlyAcl {
    fn authorize(
        &self,
        _tenant: &str,
        user: &str,
        _dataset: &str,
        op: rena_fuseki::auth::Op,
    ) -> bool {
        matches!(op, rena_fuseki::auth::Op::Read) || user == "root"
    }
}

// 覆盖：测试设计批 AP 段 INT-163（tools 端点 auth Read 档——无凭证 401 /
// Read-only ACL 放行发现+调用〔分类锁〕+ agent 身份传播 + DataTool 注入面
// 反例〔参数含引号/花括号/井号的安全替换——不可逃逸字面量〕）
#[tokio::test]
async fn int163_tools_auth_read_tier_and_injection_counterexample() {
    let base = spawn(tools_app(
        Some(Arc::new(AlwaysAuth)),
        Some(Arc::new(ReadOnlyAcl)),
    ))
    .await;
    let client = reqwest::Client::new();
    seed_labels(&client, &base, Some("Basic cm9vdDpwYXNz")).await;

    // 无凭证 → 401（auth 层）
    let resp = client
        .get(format!("{base}/dataset/{DATASET}/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "无凭证 GET 401");
    // 有凭证 + Read-only ACL：发现放行（Read 档）
    let resp = client
        .get(format!("{base}/dataset/{DATASET}/oag/tools"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "Read-only 用户发现放行");
    // 调用放行（POST /oag/tools/{name} = Read 档分类锁——INT-163 锚）
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/tools/search_graph"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"query": "北镇抚司"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "Read-only 用户 DataTool 调用放行");
    // Read-only 用户写面仍拒（对照——GSP POST = Write 档）
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/data?default"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/ns/x> <https://ex.dev/ns/p> <https://ex.dev/ns/y> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "Read-only 写面 403（档位区分实证）");

    // agent 身份传播（oag:agent = urn:rena:user:default:alice）
    let n = select_count_auth(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_GRAPH}> {{ \
             ?c <{OAG}tool> \"search_graph\" ; <{OAG}agent> <urn:rena:user:default:alice> }} }}"
        ),
        Some("Basic YWxpY2U6cGFzcw=="),
    )
    .await;
    assert_eq!(n, 1, "agent 身份传播审计");

    // 注入面反例：参数含引号/花括号/井号——值经词法化全转义为单一字面量，
    // 结构上不可能逃逸（若逃逸成 ?s ?p ?o 全图模式则返回 2 行——播种数据）
    let evil = "evil\\\" } ?s ?p ?o . FILTER(true) #";
    let body = format!(r#"{{"params": {{"query": "{evil}"}}}}"#);
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/tools/search_graph"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "注入形态调用 200（字面量语义）");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        0,
        "零行命中——恶意串按字面量匹配（无结构逃逸：全图模式会命中 2 行）"
    );
    // 对照：正常查询命中 1 行
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/tools/search_graph"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"query": "锦衣卫"}}"#)
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        1,
        "对照正常命中"
    );
    // 分号注入反例（SQL 风格载荷同样被字面量化）
    let resp = client
        .post(format!("{base}/dataset/{DATASET}/oag/tools/search_graph"))
        .header("Authorization", "Basic YWxpY2U6cGFzcw==")
        .header("Content-Type", "application/json")
        .body(r#"{"params": {"query": "a; DELETE WHERE { ?s ?p ?o }"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "分号载荷 200");
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        0,
        "分号载荷按字面量匹配零行"
    );
    let n = select_count_auth(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
        Some("Basic YWxpY2U6cGFzcw=="),
    )
    .await;
    assert_eq!(n, 2, "数据零删除（载荷不构成 Update——查询面只读）");
}
