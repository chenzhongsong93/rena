//! 批 BZ（多版本并发升级，ADR-BZ1~BZ6）HTTP 行为锁——spec
//! `specs/2026-09-04-batchbz-versioned-upgrade-design/spec.md`。
//!
//! INT-231 version 端点（disk 版本递增 + 计数面）/ INT-232 pins 三动词生命
//! 周期（disk 全链 + memory 400 诚实降级）/ INT-233 query?version 钉扎读
//!（冻结语义 + 写带 version 400 + 已释放 410 PITR 引导）/ INT-234 ontology
//! 注册 + current 翻转 / INT-235 migration dryRun 零副作用 / INT-236
//! migration 执行全链（编辑生效 + registry 翻转 + 审计记录）/ INT-237
//! SHACL 门 422 回滚零残留（数据零变化 + current 未翻）/ INT-238 操作数
//! 超护栏 422 精确文案 / INT-239 session resume drift 两态（disk）/
//! INT-240 未启用面零退化锚。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test int_bz_version`——common::spawn 内建守卫；
//! disk 用例本地 spawn 前手动同值 set（幂等，int_bw_agent 先例）。

mod common;

use common::spawn;
use rena_storage::{DiskDataset, MemoryDataset};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const DS: &str = "bz";
/// 本体版本图 IRI（应用自选——ADR-BZ3）
const ONT1: &str = "http://ex/ontology/1";
const ONT2: &str = "http://ex/ontology/2";
/// SHACL 门 shapes 图（INT-237）
const SHAPES_G: &str = "http://ex/shapes";
/// 审计图（批 AN 单源）
const AUDIT_G: &str = "urn:rena:sys:audit";

/// 装配：AppState 直构 + routes::router（int_bw_agent 同型）
fn mem_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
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

/// disk app 本地 spawn（句柄回收：Windows 下先停 server 再 TempDir 清理——
/// int_bw_agent INT-214 / disk_http M-4 时序先例）。返回 (base, server handle)。
async fn spawn_disk(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
    set_no_proxy();
    let app = disk_router(dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), server)
}

fn set_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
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
    let text = resp.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, v)
}

/// 纯文本错误体 POST（422/400 文案断言用——handler 错误臂返回 String 纯文本）
async fn post_json_text(client: &reqwest::Client, url: String, body: String) -> (u16, String) {
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

async fn get_json(client: &reqwest::Client, url: String) -> (u16, Value) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, v)
}

async fn get_text(client: &reqwest::Client, url: String) -> (u16, String) {
    let resp = client.get(url).send().await.unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

async fn gsp_post_default(client: &reqwest::Client, base: &str, turtle: &str) {
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "GSP 默认图写入失败");
}

async fn gsp_post_named(client: &reqwest::Client, base: &str, graph: &str, turtle: &str) {
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?graph={graph}"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "GSP 命名图写入失败");
}

/// SELECT 行数
async fn sparql_row_count(client: &reqwest::Client, base: &str, sparql: &str) -> usize {
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let j: Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("查询响应非 JSON：{text}"));
    assert_eq!(status, 200, "SELECT 非 200：{sparql}\n{j}");
    j["results"]["bindings"].as_array().unwrap().len()
}

/// 带 ?version= 参数的 SELECT（钉扎读；非 200 时返回状态码与原文）
async fn sparql_version_query(
    client: &reqwest::Client,
    base: &str,
    sparql: &str,
    version: Option<u64>,
) -> (u16, String) {
    let vq = version.map_or(String::new(), |t| format!("?version={t}"));
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql{vq}"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

/// 注册本体版本（turtle 载荷；返回 (code, json)）
async fn ontology_register(
    client: &reqwest::Client,
    base: &str,
    graph: &str,
    version_info: &str,
    make_current: bool,
) -> (u16, Value) {
    let resp = client
        .post(format!(
            "{base}/dataset/{DS}/ontology/versions?graph={graph}&versionInfo={version_info}&makeCurrent={make_current}"
        ))
        .header("Content-Type", "text/turtle")
        .body(format!("<{graph}> a <http://www.w3.org/2002/07/owl#Ontology> ."))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// INT-231：version 端点——disk 版本坐标随写递增 + 钉扎计数面
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int231_version_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    let (code, j) = get_json(&client, format!("{base}/dataset/{DS}/version")).await;
    assert_eq!(code, 200, "version 端点 200：{j}");
    let v1 = j["committedVersion"]
        .as_u64()
        .unwrap_or_else(|| panic!("disk 引擎有版本观测（批 BO）：{j}"));
    assert_eq!(j["pinnedCount"], 0, "初始零钉扎：{j}");

    gsp_post_default(&client, &base, "<urn:v:a> <urn:v:p> \"one\" .").await;
    let (code, j2) = get_json(&client, format!("{base}/dataset/{DS}/version")).await;
    assert_eq!(code, 200);
    let v2 = j2["committedVersion"].as_u64().unwrap();
    assert!(v2 > v1, "写后 committedVersion 递增：{v1} → {v2}");

    // 未知 dataset → 404（错误优先级同序锚）
    let (code, _) = get_json(&client, format!("{base}/dataset/nope/version")).await;
    assert_eq!(code, 404, "未知 dataset 404");

    server.abort();
}

// ---------------------------------------------------------------------------
// INT-232：pins 三动词生命周期（disk 全链 + memory 400 诚实降级）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int232_pins_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    // POST 钉扎 → 201 {ticketId, version, pinnedAtMs}
    let (code, j) = post_json(&client, format!("{base}/dataset/{DS}/pins"), "{}".into()).await;
    assert_eq!(code, 201, "钉扎 201：{j}");
    let tid = j["ticketId"].as_u64().unwrap();
    assert!(j["version"].as_u64().is_some(), "票证携版本坐标：{j}");
    assert!(j["pinnedAtMs"].as_u64().is_some(), "票证携钉扎时刻：{j}");

    // GET 列表 → 1 条 + pinnedCount 权威值
    let (code, j) = get_json(&client, format!("{base}/dataset/{DS}/pins")).await;
    assert_eq!(code, 200);
    assert_eq!(j["pins"].as_array().unwrap().len(), 1, "钉扎列表一条：{j}");
    assert_eq!(j["pinnedCount"], 1);

    // DELETE 释放 → 204；列表归零
    let resp = client
        .delete(format!("{base}/dataset/{DS}/pins/{tid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 204, "释放 204");
    let (_, j) = get_json(&client, format!("{base}/dataset/{DS}/pins")).await;
    assert_eq!(j["pinnedCount"], 0, "释放后计数归零：{j}");

    // 重复释放 → 404；非法 id → 400
    let resp = client
        .delete(format!("{base}/dataset/{DS}/pins/{tid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "重复释放 404");
    let resp = client
        .delete(format!("{base}/dataset/{DS}/pins/abc"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400, "非法票 id 400");

    server.abort();

    // memory 引擎：钉扎 Unsupported → 400 诚实降级（ADR-BZ1 口径）
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();
    let (code, body) =
        post_json_text(&client, format!("{base}/dataset/{DS}/pins"), "{}".into()).await;
    assert_eq!(code, 400, "memory 钉扎 400：{body}");
    assert!(body.contains("不支持快照钉扎"), "诚实降级文案：{body}");
}

// ---------------------------------------------------------------------------
// INT-233：query?version 钉扎读——冻结语义 + 写带 version 400 + 已释放 410
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int233_pinned_query_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();
    let select_all = "SELECT ?s WHERE { ?s <urn:v:p> ?o }";

    gsp_post_default(&client, &base, "<urn:v:a> <urn:v:p> \"one\" .").await;
    // 钉扎 v1
    let (code, j) = post_json(&client, format!("{base}/dataset/{DS}/pins"), "{}".into()).await;
    assert_eq!(code, 201, "钉扎 201：{j}");
    let tid = j["ticketId"].as_u64().unwrap();
    // 外部写推进世界
    gsp_post_default(&client, &base, "<urn:v:b> <urn:v:p> \"two\" .").await;

    // 无 version = 当前版本 → 2 行；钉扎票 → 冻结 1 行
    assert_eq!(sparql_row_count(&client, &base, select_all).await, 2);
    let (code, text) = sparql_version_query(&client, &base, select_all, Some(tid)).await;
    assert_eq!(code, 200, "钉扎读 200：{text}");
    let j: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        j["results"]["bindings"].as_array().unwrap().len(),
        1,
        "钉扎快照冻结（新写不可见）：{j}"
    );

    // 写端点带 version → 400「写只在当前版本」
    let resp = client
        .post(format!("{base}/dataset/{DS}/update?version={tid}"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <urn:v:z> <urn:v:p> \"z\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400, "写带 version 400");
    let body = resp.text().await.unwrap();
    assert!(body.contains("当前版本"), "精确文案：{body}");

    // 释放后钉扎读 → 410 + PITR 引导
    client
        .delete(format!("{base}/dataset/{DS}/pins/{tid}"))
        .send()
        .await
        .unwrap();
    let (code, text) = sparql_version_query(&client, &base, select_all, Some(tid)).await;
    assert_eq!(code, 410, "已释放票 410：{text}");
    assert!(text.contains("PITR"), "410 文案引导备份 PITR：{text}");

    server.abort();
}

// ---------------------------------------------------------------------------
// INT-234：ontology 注册 + current 翻转（memory 引擎——无钉扎依赖面）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int234_ontology_register_and_flip() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();

    // 注册 ont1 + 提升 current → 201 status=current
    let (code, j) = ontology_register(&client, &base, ONT1, "1.0", true).await;
    assert_eq!(code, 201, "注册 201：{j}");
    assert_eq!(j["status"], "current", "makeCurrent 提升：{j}");

    // 注册 ont2 + 提升 → previousCurrent=[ont1]
    let (code, j) = ontology_register(&client, &base, ONT2, "2.0", true).await;
    assert_eq!(code, 201);
    assert_eq!(j["status"], "current");
    let prev = j["previousCurrent"].as_array().unwrap();
    assert!(
        prev.iter().any(|v| v.as_str() == Some(ONT1)),
        "旧 current 翻转报告：{j}"
    );

    // GET 列表：ont2 current、ont1 deprecated
    let (code, j) = get_json(&client, format!("{base}/dataset/{DS}/ontology/versions")).await;
    assert_eq!(code, 200);
    assert_eq!(j["current"], ONT2, "current 指针翻转：{j}");
    let versions = j["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2, "两版本在册：{j}");
    let ont1 = versions
        .iter()
        .find(|v| v["graph"] == ONT1)
        .expect("ont1 在册");
    assert_eq!(ont1["status"], "deprecated", "ont1 翻转 deprecated：{ont1}");
    assert_eq!(ont1["versionInfo"], "1.0");

    // 重注册 ont1（不带 makeCurrent）→ status 保持 deprecated（upsert 元数据
    // 覆写，status 不动——spec ADR-BZ3 口径）
    let (code, j) = ontology_register(&client, &base, ONT1, "1.1", false).await;
    assert_eq!(code, 201);
    assert_eq!(j["status"], "registered", "未提升 = registered：{j}");
    let (_, j) = get_json(&client, format!("{base}/dataset/{DS}/ontology/versions")).await;
    let ont1 = j["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["graph"] == ONT1)
        .unwrap()
        .clone();
    assert_eq!(ont1["versionInfo"], "1.1", "元数据 upsert 覆写：{ont1}");
    assert_eq!(ont1["status"], "deprecated", "status 不动：{ont1}");
    assert_eq!(j["current"], ONT2, "current 不因重注册漂移：{j}");

    // 参数面：缺 graph → 400；makeCurrent 非法值 → 400
    let (code, _) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/ontology/versions?versionInfo=x"),
        "{}".into(),
    )
    .await;
    assert_eq!(code, 400, "缺 graph 400");
    let (code, _) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/ontology/versions?graph={ONT1}&versionInfo=x&makeCurrent=yes"),
        "{}".into(),
    )
    .await;
    assert_eq!(code, 400, "makeCurrent 非法值 400");
}

// ---------------------------------------------------------------------------
// INT-235：migration dryRun 零副作用断言
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int235_migration_dry_run_zero_side_effect() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();
    gsp_post_default(&client, &base, "<urn:m:a> <urn:m:old> \"1\" .").await;

    let script = "DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } \
                  WHERE { ?s <urn:m:old> ?o }";
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": script, "dryRun": true, "note": "探路" }).to_string(),
    )
    .await;
    assert_eq!(code, 200, "dryRun 200：{j}");
    assert_eq!(j["dryRun"], true);
    assert_eq!(j["deleteCount"], 1, "净删除计数：{j}");
    assert_eq!(j["insertCount"], 1, "净插入计数：{j}");
    assert!(j["scriptHash"].as_str().is_some(), "scriptHash 在报告：{j}");

    // 零副作用：数据逐字不动
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:m:old> ?o }").await,
        1,
        "dryRun 后旧谓语仍在"
    );
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:m:new> ?o }").await,
        0,
        "dryRun 不写新谓语"
    );
}

// ---------------------------------------------------------------------------
// INT-236：migration 执行全链——编辑生效 + registry 翻转 + 审计记录
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int236_migration_full_chain() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();

    // 本体两版本在册（ont1 current、ont2 候选）+ 数据
    ontology_register(&client, &base, ONT1, "1.0", true).await;
    ontology_register(&client, &base, ONT2, "2.0", false).await;
    gsp_post_default(&client, &base, "<urn:m:a> <urn:m:old> \"1\" .").await;

    let script = "DELETE { ?s <urn:m:old> ?o } INSERT { ?s <urn:m:new> ?o } \
                  WHERE { ?s <urn:m:old> ?o }";
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": script, "makeCurrent": ONT2, "note": "谓词改名迁移" }).to_string(),
    )
    .await;
    assert_eq!(code, 200, "迁移执行 200：{j}");
    assert_eq!(j["migrated"], true, "{j}");
    assert_eq!(j["current"], ONT2, "current 翻转 ont2：{j}");
    assert!(
        j["previousCurrent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == ONT1),
        "旧 current 报告：{j}"
    );
    assert!(j["auditRecord"]
        .as_str()
        .unwrap()
        .starts_with("urn:rena:migration:"));

    // 编辑生效：旧谓语清零、新谓语一行
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:m:old> ?o }").await,
        0
    );
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:m:new> ?o }").await,
        1
    );
    // registry current = ont2
    let (_, j) = get_json(&client, format!("{base}/dataset/{DS}/ontology/versions")).await;
    assert_eq!(j["current"], ONT2, "registry 翻转同事务可见：{j}");
    // 审计：MigrationRecord 携 toVersion/outcome
    let audit_q = format!(
        "SELECT ?v ?o WHERE {{ GRAPH <{AUDIT_G}> {{ ?r a <https://rena.dev/ns/MigrationRecord> ; \
         <https://rena.dev/ns/toVersion> ?v ; <https://rena.dev/ns/outcome> ?o }} }}"
    );
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(audit_q)
        .send()
        .await
        .unwrap();
    let text = resp.text().await.unwrap();
    let j: Value = serde_json::from_str(&text).unwrap();
    let rows = j["results"]["bindings"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "审计一条 MigrationRecord：{j}");
    assert_eq!(rows[0]["v"]["value"], ONT2, "审计 toVersion：{j}");
    assert_eq!(rows[0]["o"]["value"], "committed", "审计 outcome：{j}");

    // makeCurrent 未注册 → 400（fail-fast 先于影子构建）
    let (code, body) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": "INSERT DATA { <urn:m:b> <urn:m:p> <urn:m:c> }",
                "makeCurrent": "http://ex/ontology/never-registered" })
        .to_string(),
    )
    .await;
    assert_eq!(code, 400, "未注册 makeCurrent 400：{body}");
    assert!(body.contains("未注册"), "精确文案：{body}");
}

// ---------------------------------------------------------------------------
// INT-237：SHACL 门 422 回滚零残留（数据零变化 + current 未翻）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int237_shacl_gate_rollback() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();

    // current 版本在册（翻转未发生断言锚）
    ontology_register(&client, &base, ONT1, "1.0", true).await;
    ontology_register(&client, &base, ONT2, "2.0", false).await;
    // shapes 图（命名图装载——GSP ?graph=）：ex:Thing 须持 ex:name ≥1
    let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                  @prefix ex: <http://ex/> .\n\
                  ex:ThingShape a sh:NodeShape ;\n\
                    sh:targetClass ex:Thing ;\n\
                    sh:property [ sh:path ex:name ; sh:minCount 1 ] .";
    gsp_post_named(&client, &base, SHAPES_G, shapes).await;
    gsp_post_default(&client, &base, "<urn:m:keep> <urn:m:p> \"keep\" .").await;

    // 迁移插入违例个体（ex:Thing 无 ex:name）→ SHACL 门 422
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({
            "script": "INSERT DATA { <urn:x> a <http://ex/Thing> }",
            "shapesGraph": SHAPES_G,
            "makeCurrent": ONT2
        })
        .to_string(),
    )
    .await;
    assert_eq!(code, 422, "SHACL 门不过 422：{j}");
    assert_eq!(j["conforms"], false, "{j}");
    assert!(
        j["violationCount"].as_u64().unwrap() >= 1,
        "违例计数带回：{j}"
    );

    // 零残留：违例个体不存在、既有数据逐字不动
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s a <http://ex/Thing> }").await,
        0,
        "违例写入零残留"
    );
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:m:p> ?o }").await,
        1,
        "既有数据不动"
    );
    // current 未翻
    let (_, j) = get_json(&client, format!("{base}/dataset/{DS}/ontology/versions")).await;
    assert_eq!(j["current"], ONT1, "SHACL 不过 current 未翻：{j}");
    // 审计图零 MigrationRecord（终写未发生）
    assert_eq!(
        sparql_row_count(
            &client,
            &base,
            &format!("SELECT ?r WHERE {{ GRAPH <{AUDIT_G}> {{ ?r a <https://rena.dev/ns/MigrationRecord> }} }}")
        )
        .await,
        0,
        "失败迁移不审计（终写未发生——dryRun/门败均无审计面）"
    );

    // shapesGraph 不存在 → 400
    let (code, body) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": "INSERT DATA { <urn:y> <urn:p> <urn:q> }",
                "shapesGraph": "http://ex/shapes-absent" })
        .to_string(),
    )
    .await;
    assert_eq!(code, 400, "shapesGraph 空/缺席 400：{body}");
}

// ---------------------------------------------------------------------------
// INT-238：迁移操作数超护栏 → 422 精确文案
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int238_migration_ops_guardrail() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();

    // 1025 操作脚本（上限 1024）——INSERT DATA 操作以 `;` 连接
    let ops: Vec<&str> = (0..1025)
        .map(|_| "INSERT DATA { <urn:g:s> <urn:g:p> <urn:g:o> }")
        .collect();
    let script = ops.join(" ;\n");
    let (code, body) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": script }).to_string(),
    )
    .await;
    assert_eq!(code, 422, "超护栏 422：{body}");
    assert!(body.contains("1024"), "精确文案含上限值：{body}");
    assert!(body.contains("超上限"), "精确文案含超上限：{body}");

    // 不支持 op 形态（CLEAR）→ 422 精确文案
    let (code, body) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": "CLEAR DEFAULT" }).to_string(),
    )
    .await;
    assert_eq!(code, 422, "CLEAR 不支持 422：{body}");
    assert!(body.contains("Clear"), "文案点名操作形态：{body}");

    // 脚本解析失败 → 400
    let (code, _) = post_json_text(
        &client,
        format!("{base}/dataset/{DS}/migration"),
        json!({ "script": "INSERT DATA { <urn:broken" }).to_string(),
    )
    .await;
    assert_eq!(code, 400, "解析失败 400");
}

// ---------------------------------------------------------------------------
// INT-239：session resume drift 两态（disk——钉扎语义 disk 原生）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int239_session_resume_drift() {
    let dir = tempfile::tempdir().unwrap();
    let (base, server) = spawn_disk(dir.path()).await;
    let client = reqwest::Client::new();

    // 开会话 → 即 resume：drift null（open 簿记 +1 吸收——bw13 ② 同型）
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions"),
        json!({ "agentId": "bz-agent" }).to_string(),
    )
    .await;
    assert_eq!(code, 201, "会话开启 201：{j}");
    let sid = j["sessionId"].as_str().unwrap().to_string();

    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/resume"),
        "{}".into(),
    )
    .await;
    assert_eq!(code, 200, "resume 200：{j}");
    assert_eq!(j["drift"], Value::Null, "无外部写 drift  null：{j}");

    // 外部写推进 → resume：drift {recorded, current} 且 current > recorded
    gsp_post_default(&client, &base, "<urn:d:a> <urn:d:p> \"drift\" .").await;
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/resume"),
        "{}".into(),
    )
    .await;
    assert_eq!(code, 200);
    let recorded = j["drift"]["recorded"]
        .as_u64()
        .unwrap_or_else(|| panic!("外部写后 drift 应 Some：{j}"));
    let current = j["drift"]["current"].as_u64().unwrap();
    assert!(
        current > recorded,
        "current {current} > recorded {recorded}"
    );

    // 未知会话 resume → 404（「session not found」文案透传）
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/s-never/resume"),
        "{}".into(),
    )
    .await;
    assert_eq!(code, 404, "未知会话 404");

    server.abort();
}

// ---------------------------------------------------------------------------
// INT-240：未启用面零退化锚——不用本批功能时既有行为逐字
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int240_zero_regression_anchor() {
    let base = spawn(mem_app()).await;
    let client = reqwest::Client::new();

    // 既有 query/update/GSP 三面逐字（批 BZ 面零触达）
    gsp_post_default(&client, &base, "<urn:z:a> <urn:z:p> \"zero\" .").await;
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?s WHERE { ?s <urn:z:p> ?o }").await,
        1
    );
    let (code, text) = get_text(&client, format!("{base}/dataset/{DS}/data?default")).await;
    assert_eq!(code, 200, "GSP GET 200");
    assert!(text.contains("urn:z:a"), "GSP 读回：{text}");

    // migration 未知 dataset → 404（错误优先级：dataset 查找先于参数校验）
    let (code, _) = post_json_text(
        &client,
        format!("{base}/dataset/nope/migration"),
        json!({ "script": "INSERT DATA { <a> <b> <c> }" }).to_string(),
    )
    .await;
    assert_eq!(code, 404, "未知 dataset 404 先于参数校验");
}
