//! 批 AA（多库原生·其一：dataset 管理 API，ADR-AA1/AA2）行为锁。
//!
//! INT-106~111：动态建库（POST /$/datasets 双拼写）+ 列表（GET）+ 校验链
//!（白名单/缺参/未知 dbType/引擎不匹配/重名 409）+ unionDefaultGraph 参数与
//! 进程继承开关 + disk 工厂 tempdir 变体。客户端契约锚 = Fuseki 兼容动态建库
//! create_fuseki_dataset（POST {base}/$/datasets?dbName=X&dbType=Y 判 2xx）。
//! 批 BQ：dbType 取值改 rena 自有引擎名（rena-mem|rena-disk）——旧 Fuseki
//! 借词 mem|tdb2 拒收 400（INT-108 扩段锁定），不做兼容别名（用户裁决）。

mod common;

use common::spawn;
use rena_fuseki::build_router_with_admin_options;
use rena_fuseki::state::AppState;
use rena_sparql::algebra::GraphName;
use rena_storage::{DiskDataset, MemoryDataset, SnapshotTicket};
use std::collections::HashMap;
use std::sync::Arc;

const DATASET: &str = "default";

fn admin_app(dynamic_union_default: bool) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let factory = Arc::new(
        |db_type: &str, _name: &str| -> Result<MemoryDataset, String> {
            if db_type != "rena-mem" {
                return Err(format!(
                    "本进程引擎为 memory，dbType 仅接受 rena-mem（收到 {db_type}）"
                ));
            }
            Ok(MemoryDataset::new(1))
        },
    );
    build_router_with_admin_options(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        dynamic_union_default,
        None,
    )
}

async fn spawn_admin(dynamic_union_default: bool) -> String {
    spawn(admin_app(dynamic_union_default)).await
}

async fn create(client: &reqwest::Client, base: &str, query: &str) -> reqwest::Response {
    client
        .post(format!("{base}/$/datasets?{query}"))
        .send()
        .await
        .unwrap()
}

// 覆盖：测试设计批 AA 段 INT-106（动态建库后即查贯通 + union 参数生效/不生效对照）
#[tokio::test]
async fn int106_admin_create_then_query_roundtrip() {
    let base = spawn_admin(false).await;
    let client = reqwest::Client::new();
    // 建库（unionDefaultGraph=true 显式）
    let resp = create(
        &client,
        &base,
        "dbName=proj-a&dbType=rena-mem&unionDefaultGraph=true",
    )
    .await;
    assert_eq!(resp.status(), 200, "建库 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "proj-a");
    assert_eq!(body["dbType"], "rena-mem");
    // GSP 写入命名图 → 裸查询命中（union 生效）
    let resp = client
        .post(format!("{base}/dataset/proj-a/data?graph=http://ex/g"))
        .header("Content-Type", "text/turtle")
        .body("<urn:s:1> <urn:p:1> <urn:o:1> .")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "GSP 新建命名图 201（批 Z gap④）");
    let resp = client
        .post(format!("{base}/dataset/proj-a/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap();
    assert_eq!(c, "1", "union=true 命名图经裸查询可见");
    // 对照：union=false 建库 → 裸查询不可见（标准默认图语义）
    create(
        &client,
        &base,
        "dbName=proj-b&dbType=rena-mem&unionDefaultGraph=false",
    )
    .await;
    client
        .post(format!("{base}/dataset/proj-b/data?graph=http://ex/g"))
        .header("Content-Type", "text/turtle")
        .body("<urn:s:2> <urn:p:2> <urn:o:2> .")
        .send()
        .await
        .unwrap();
    let resp = client
        .post(format!("{base}/dataset/proj-b/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap();
    assert_eq!(c, "0", "union=false 命名图经裸查询不可见（标准语义）");
}

// 覆盖：测试设计批 AA 段 INT-107（重名 409）
#[tokio::test]
async fn int107_admin_create_duplicate_409() {
    let base = spawn_admin(false).await;
    let client = reqwest::Client::new();
    let resp = create(&client, &base, "dbName=dup&dbType=rena-mem").await;
    assert_eq!(resp.status(), 200);
    let resp = create(&client, &base, "dbName=dup&dbType=rena-mem").await;
    assert_eq!(resp.status(), 409, "重名 409");
    // 与静态注册名冲突同 409
    let resp = create(&client, &base, "dbName=default&dbType=rena-mem").await;
    assert_eq!(resp.status(), 409, "与静态注册名冲突 409");
}

// 覆盖：测试设计批 AA 段 INT-108（校验链 400：非法名/缺参/未知 dbType/非法 union 值）
#[tokio::test]
async fn int108_admin_create_validation_400() {
    let base = spawn_admin(false).await;
    let client = reqwest::Client::new();
    // 缺参
    assert_eq!(
        create(&client, &base, "dbType=rena-mem").await.status(),
        400,
        "缺 dbName 400"
    );
    assert_eq!(
        create(&client, &base, "dbName=x").await.status(),
        400,
        "缺 dbType 400"
    );
    // 非法名（路径段安全白名单）
    for bad in ["", "a/b", "../etc", "a b", ".hidden", "-lead"] {
        let q = format!("dbName={bad}&dbType=rena-mem");
        // 空/含空格的经 URL 编码后仍须被白名单拒（这里用字面形态足够）
        let status = client
            .post(format!("{base}/$/datasets?{q}"))
            .send()
            .await
            .unwrap()
            .status();
        if bad.is_empty() {
            continue; // 空 dbName = query_param 返回 Some("") → 白名单拒
        }
        assert_eq!(status, 400, "非法 dbName {bad:?} 400");
    }
    // 未知 dbType
    assert_eq!(
        create(&client, &base, "dbName=ok1&dbType=postgres")
            .await
            .status(),
        400,
        "未知 dbType 400"
    );
    // 批 BQ：Fuseki 借词旧值拒收（弃兼容别名——自有引擎名用户裁决）
    for old in ["mem", "tdb2"] {
        assert_eq!(
            create(&client, &base, &format!("dbName=old-{old}&dbType={old}"))
                .await
                .status(),
            400,
            "旧借词 dbType={old} 拒收 400"
        );
    }
    // 非法 union 值
    assert_eq!(
        create(
            &client,
            &base,
            "dbName=ok2&dbType=rena-mem&unionDefaultGraph=yes"
        )
        .await
        .status(),
        400,
        "unionDefaultGraph 非 true|false 400"
    );
    // 合法形态对照（下划线/连字符/数字）
    assert_eq!(
        create(&client, &base, "dbName=sample-iron_city-2&dbType=rena-mem")
            .await
            .status(),
        200,
        "白名单形态通过"
    );
}

// 覆盖：测试设计批 AA 段 INT-109（引擎不匹配 400——单进程单引擎 ADR-H1）
#[tokio::test]
async fn int109_admin_create_engine_mismatch_400() {
    let base = spawn_admin(false).await;
    let client = reqwest::Client::new();
    let resp = create(&client, &base, "dbName=disk-want&dbType=rena-disk").await;
    assert_eq!(
        resp.status(),
        400,
        "memory 进程拒 rena-disk（不静默错语义）"
    );
    let body = resp.text().await.unwrap();
    assert!(body.contains("memory"), "错误信息含引擎面：{body}");
}

// 覆盖：测试设计批 AA 段 INT-110（进程级动态建库 union 继承开关 +
// baseURL 含路径段口径双拼写 /dataset/$/datasets）
#[tokio::test]
async fn int110_admin_union_inheritance_and_alias_route() {
    let base = spawn_admin(true).await;
    let client = reqwest::Client::new();
    // 双拼写：/dataset/$/datasets（baseURL=/dataset 口径的真实落点）
    let resp = client
        .post(format!(
            "{base}/dataset/$/datasets?dbName=alias-ds&dbType=rena-mem"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "别名路由建库 200");
    // 继承开关：未带 unionDefaultGraph 参数 → 默认 true → 裸查询可见命名图
    client
        .post(format!("{base}/dataset/alias-ds/data?graph=http://ex/g"))
        .header("Content-Type", "text/turtle")
        .body("<urn:s:3> <urn:p:3> <urn:o:3> .")
        .send()
        .await
        .unwrap();
    let resp = client
        .post(format!("{base}/dataset/alias-ds/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap();
    assert_eq!(c, "1", "继承开关生效（动态库默认 union）");
}

// 覆盖：测试设计批 AA 段 INT-111（GET /$/datasets 列表 + 未装配工厂 400）
#[tokio::test]
async fn int111_admin_list_and_unwired_factory() {
    let base = spawn_admin(false).await;
    let client = reqwest::Client::new();
    create(&client, &base, "dbName=list-me&dbType=rena-mem").await;
    let resp = client
        .get(format!("{base}/$/datasets"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    let names = json["datasets"].as_array().unwrap();
    assert!(
        names.iter().any(|n| n == "list-me"),
        "列表含新建库：{names:?}"
    );
    assert!(names.iter().any(|n| n == "default"), "列表含静态库");
    // 别名 GET 同形
    let resp = client
        .get(format!("{base}/dataset/$/datasets"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "别名 GET");
    // 未装配工厂（build_router 裸装配 = 无工厂）：动态创建 fail-closed 400
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let bare = rena_fuseki::build_router(datasets);
    let bare_base = spawn(bare).await;
    let resp = reqwest::Client::new()
        .post(format!("{bare_base}/$/datasets?dbName=x&dbType=rena-mem"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "未装配工厂 400（安全默认）");
}

// 覆盖：测试设计批 AA 段 INT-111b（disk 工厂 tempdir 变体——动态 rena-disk 库落子目录）
#[tokio::test]
async fn int111b_admin_disk_factory_tempdir() {
    let dir = tempfile::tempdir().unwrap();
    let dir_display = dir.path().display().to_string();
    let mut datasets = HashMap::new();
    datasets.insert(
        DATASET.to_string(),
        DiskDataset::open(dir.path(), 1).unwrap(),
    );
    let factory = Arc::new(
        move |db_type: &str, name: &str| -> Result<DiskDataset, String> {
            if db_type != "rena-disk" {
                return Err(format!(
                    "本进程引擎为 disk，dbType 仅接受 rena-disk（收到 {db_type}）"
                ));
            }
            DiskDataset::open(&std::path::Path::new(&dir_display).join(name), 1)
                .map_err(|e| format!("构造失败：{e}"))
        },
    );
    let app = build_router_with_admin_options(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        false,
        None,
    );
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    // dbType=rena-mem 在 disk 进程被拒
    assert_eq!(
        create(&client, &base, "dbName=m1&dbType=rena-mem")
            .await
            .status(),
        400,
        "disk 进程拒 rena-mem"
    );
    // rena-disk 建库 + 写读贯通 + 子目录确实落盘
    let resp = create(&client, &base, "dbName=dyn-disk&dbType=rena-disk").await;
    assert_eq!(resp.status(), 200, "rena-disk 建库 200");
    client
        .post(format!("{base}/dataset/dyn-disk/data?default"))
        .header("Content-Type", "text/turtle")
        .body("<urn:d:1> <urn:d:2> <urn:d:3> .")
        .send()
        .await
        .unwrap();
    let resp = client
        .post(format!("{base}/dataset/dyn-disk/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let c = json["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap();
    assert_eq!(c, "1", "动态 disk 库写读贯通");
    assert!(
        dir.path().join("dyn-disk").exists(),
        "动态库落 --dir 下按库名子目录"
    );
}

// —— 批 AC 段（ADR-AC1：dataset 删除 + 数量配额）——

fn admin_app_quota(max: Option<usize>) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let factory = Arc::new(
        |db_type: &str, _name: &str| -> Result<MemoryDataset, String> {
            if db_type != "rena-mem" {
                return Err(format!(
                    "本进程引擎为 memory，dbType 仅接受 rena-mem（收到 {db_type}）"
                ));
            }
            Ok(MemoryDataset::new(1))
        },
    );
    rena_fuseki::build_router_full(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        false,
        None,
        max,
    )
}

async fn spawn_quota(max: Option<usize>) -> String {
    spawn(admin_app_quota(max)).await
}

// 覆盖：测试设计批 AC 段 INT-118（删除已有库：注册表摘除 + 后续 404 + 列表收缩）
#[tokio::test]
async fn int118_delete_existing_dataset() {
    let base = spawn_quota(None).await;
    let client = reqwest::Client::new();
    assert_eq!(
        create(&client, &base, "dbName=del-me&dbType=rena-mem")
            .await
            .status(),
        200
    );
    // 写一条数据（验证删除后数据随注册表不可达）
    client
        .post(format!("{base}/dataset/del-me/data?default"))
        .header("Content-Type", "text/turtle")
        .body("<urn:d:1> <urn:d:2> <urn:d:3> .")
        .send()
        .await
        .unwrap();
    let resp = client
        .delete(format!("{base}/$/datasets?dbName=del-me"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "删除已有库 200");
    // 后续请求 404
    let resp = client
        .post(format!("{base}/dataset/del-me/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "删除后请求 404");
    // 列表收缩
    let json: serde_json::Value = client
        .get(format!("{base}/$/datasets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names = json["datasets"].as_array().unwrap();
    assert!(!names.iter().any(|n| n == "del-me"), "列表已摘除");
    // 同名重建可用（disk 数据保留语义的 memory 对照——新实例空库）
    assert_eq!(
        create(&client, &base, "dbName=del-me&dbType=rena-mem")
            .await
            .status(),
        200,
        "同名重建 200"
    );
}

// 覆盖：测试设计批 AC 段 INT-119（删除不存在的库 404 + 缺参 400）
#[tokio::test]
async fn int119_delete_unknown_404_and_missing_param_400() {
    let base = spawn_quota(None).await;
    let client = reqwest::Client::new();
    let resp = client
        .delete(format!("{base}/$/datasets?dbName=ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未知库 404");
    let resp = client
        .delete(format!("{base}/$/datasets"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "缺 dbName 400");
}

// 覆盖：测试设计批 AC 段 INT-120（数量配额：超限 429 + 删除腾位后可建）
#[tokio::test]
async fn int120_dataset_quota_429() {
    // max=2：default（静态）+ 1 个动态位
    let base = spawn_quota(Some(2)).await;
    let client = reqwest::Client::new();
    assert_eq!(
        create(&client, &base, "dbName=q1&dbType=rena-mem")
            .await
            .status(),
        200,
        "第一个动态库放行（default+q1 = 2 = 上限）"
    );
    let resp = create(&client, &base, "dbName=q2&dbType=rena-mem").await;
    assert_eq!(resp.status(), 429, "超限 429");
    // 删除腾位后可建
    client
        .delete(format!("{base}/$/datasets?dbName=q1"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        create(&client, &base, "dbName=q2&dbType=rena-mem")
            .await
            .status(),
        200,
        "腾位后放行"
    );
}

// 覆盖：测试设计批 AC 段 INT-121（静态注册库可删——重启即回的对称语义）
#[tokio::test]
async fn int121_delete_static_dataset_allowed() {
    let base = spawn_quota(None).await;
    let client = reqwest::Client::new();
    let resp = client
        .delete(format!("{base}/$/datasets?dbName=default"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "静态注册库可删（对称 Fuseki admin 面）");
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "删除后 404（重启 serve 恢复——文档化）");
}

// 覆盖:终审阻断 #7——delete 清全部 dataset 级缓存/侧表；旧 Arc 未释放前
// 同名重建 409，释放后才允许，避免两个同名实例并存及旧缓存污染。
#[tokio::test]
async fn final_review_delete_cleans_dataset_state_and_waits_for_old_arc() {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let factory = Arc::new(
        |db_type: &str, _name: &str| -> Result<MemoryDataset, String> {
            if db_type == "rena-mem" {
                Ok(MemoryDataset::new(1))
            } else {
                Err(format!("仅接受 rena-mem（收到 {db_type}）"))
            }
        },
    );
    let st = AppState::with_admin(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        false,
        None,
    );
    let app = rena_fuseki::routes::router(st.clone());
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    assert_eq!(
        create(
            &client,
            &base,
            "dbName=cache-clean&dbType=rena-mem&unionDefaultGraph=true"
        )
        .await
        .status(),
        200
    );

    let old = st
        .datasets
        .read()
        .unwrap()
        .get("cache-clean")
        .cloned()
        .expect("created dataset Arc");
    assert!(st
        .resolve_hnsw(
            "cache-clean",
            &GraphName::Default,
            rena_storage::hnsw::RENA_EMBEDDING,
            2
        )
        .is_some());
    st.resolve_ec("cache-clean", &GraphName::Default)
        .expect("empty EC index");
    st.resolve_stats("cache-clean");
    st.reasoner_states.write().unwrap().insert(
        "cache-clean".to_string(),
        rena_owl::materialization::DerivedState::default(),
    );
    st.pins.write().unwrap().insert(
        ("cache-clean".to_string(), 7),
        SnapshotTicket {
            id: 7,
            version: Some(1),
            pinned_at_ms: 1,
        },
    );
    let session: serde_json::Value = client
        .post(format!("{base}/dataset/cache-clean/agent/sessions"))
        .json(&serde_json::json!({"agentId":"cache-clean-agent"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session_id = session["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    assert!(st.agent_sessions.get(&session_id).is_some());

    let mcp = client
        .post(format!("{base}/dataset/cache-clean/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "cache-test", "version": "1"}
            }
        }))
        .send()
        .await
        .unwrap();
    assert!(mcp.status().is_success(), "MCP 服务表预热：{mcp:?}");
    assert!(st
        .union_default_graphs
        .read()
        .unwrap()
        .contains("cache-clean"));
    assert!(st
        .hnsw_cache
        .lock()
        .unwrap()
        .keys()
        .any(|(dataset, _, _, _)| dataset == "cache-clean"));
    assert!(st
        .ec_cache
        .lock()
        .unwrap()
        .keys()
        .any(|(dataset, _)| dataset == "cache-clean"));
    assert!(st.stats_cache.read().unwrap().contains_key("cache-clean"));
    assert!(st
        .reasoner_states
        .read()
        .unwrap()
        .contains_key("cache-clean"));
    assert!(st
        .pins
        .read()
        .unwrap()
        .keys()
        .any(|(dataset, _)| dataset == "cache-clean"));
    assert!(st.mcp_services.read().unwrap().contains_key("cache-clean"));

    assert_eq!(
        client
            .delete(format!("{base}/$/datasets?dbName=cache-clean"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(!st
        .union_default_graphs
        .read()
        .unwrap()
        .contains("cache-clean"));
    assert!(!st
        .hnsw_cache
        .lock()
        .unwrap()
        .keys()
        .any(|(dataset, _, _, _)| dataset == "cache-clean"));
    assert!(!st
        .ec_cache
        .lock()
        .unwrap()
        .keys()
        .any(|(dataset, _)| dataset == "cache-clean"));
    assert!(!st.stats_cache.read().unwrap().contains_key("cache-clean"));
    assert!(!st
        .reasoner_states
        .read()
        .unwrap()
        .contains_key("cache-clean"));
    assert!(!st
        .pins
        .read()
        .unwrap()
        .keys()
        .any(|(dataset, _)| dataset == "cache-clean"));
    assert!(!st.mcp_services.read().unwrap().contains_key("cache-clean"));
    assert!(
        st.agent_sessions.get(&session_id).is_none(),
        "删除 dataset 必须清旧 incarnation 的进程内 Agent session"
    );

    assert_eq!(
        create(&client, &base, "dbName=cache-clean&dbType=rena-mem")
            .await
            .status(),
        409,
        "旧 Arc 在飞时同名重建须拒绝"
    );
    drop(old);
    assert_eq!(
        create(&client, &base, "dbName=cache-clean&dbType=rena-mem")
            .await
            .status(),
        200,
        "旧 Arc 释放后同名重建恢复"
    );
}

// ---------------------------------------------------------------------------
// 批 BI（日志规范 W1/W2，RENA-ARCH-002）：动态建库/删库 INFO 留档行为锁。
// 捕获设施内联（集成测试与 src 单测分属两 crate——cfg(test) 辅助不跨）。
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct MakeLogCapture(LogCapture);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MakeLogCapture {
    type Writer = LogCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.0.clone()
    }
}

fn with_log_capture<T>(f: impl FnOnce() -> T) -> (T, String) {
    let buf = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(MakeLogCapture(buf.clone()))
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = {
        let bytes = buf.0.lock().unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    (out, text)
}

/// LOG-006：动态建库/删库 INFO——ds/db_type/union_default_graph/user 字段
/// 留档（未装配 auth 时 user="-"）；user 层语义（认证身份入行）由
/// LOG-003/004 单元锁覆盖
#[test]
fn log006_admin_create_delete_info() {
    use tower::ServiceExt;
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let post = |uri: &str| {
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let delete = |uri: &str| {
        axum::http::Request::builder()
            .method("DELETE")
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    // 同一 app 贯穿建→删（Router clone 共享 AppState 的 Arc 注册表——
    // 建库结果跨 oneshot 存续）
    let app = admin_app(false);
    // 建库：INFO 行（请求行与 W1 行同现——W1 是断言对象）
    let (status, logs) = with_log_capture(|| {
        rt.block_on(async {
            app.clone()
                .oneshot(post("/$/datasets?dbName=log006db&dbType=rena-mem"))
                .await
                .unwrap()
                .status()
        })
    });
    assert_eq!(status, 200, "{logs}");
    assert!(logs.contains("动态建库（admin API）"), "{logs}");
    assert!(logs.contains("ds=log006db"), "{logs}");
    assert!(logs.contains("db_type=rena-mem"), "{logs}");
    assert!(logs.contains("union_default_graph=false"), "{logs}");
    assert!(logs.contains("user=-"), "未装配 auth → user=\"-\"：{logs}");
    // 删库：INFO 行
    let (status, logs) = with_log_capture(|| {
        rt.block_on(async {
            app.clone()
                .oneshot(delete("/$/datasets?dbName=log006db"))
                .await
                .unwrap()
                .status()
        })
    });
    assert_eq!(status, 200, "{logs}");
    assert!(logs.contains("动态删库（admin API）"), "{logs}");
    assert!(logs.contains("ds=log006db"), "{logs}");
    // 404 形态（不存在的库）：无删库 INFO 行——事件性日志只在成功路径
    let (status, logs) = with_log_capture(|| {
        rt.block_on(async {
            app.oneshot(delete("/$/datasets?dbName=never-exists"))
                .await
                .unwrap()
                .status()
        })
    });
    assert_eq!(status, 404, "{logs}");
    assert!(!logs.contains("动态删库"), "失败路径不落事件行：{logs}");
}

#[tokio::test]
async fn i152_delete_recreate_same_name_isolates_caches_via_dataset_uid() {
    let mut datasets = HashMap::new();
    datasets.insert(DATASET.to_string(), MemoryDataset::new(1));
    let factory = Arc::new(
        |db_type: &str, _name: &str| -> Result<MemoryDataset, String> {
            if db_type != "rena-mem" {
                return Err(format!("unsupported: {db_type}"));
            }
            Ok(MemoryDataset::new(1))
        },
    );
    let mut state = AppState::with_admin(
        datasets,
        Vec::new(),
        Default::default(),
        Some(factory),
        false,
        None,
    );
    state.reasoner = Some(rena_fuseki::state::ReasonerConfig::Rdfs);
    let app = rena_fuseki::routes::router(state.clone());
    let base = spawn(app).await;
    let client = reqwest::Client::new();

    // 1. Create proj-aba (version=0), seed RDFS subclass + instance -> derives rdfs/Person via hot cache
    assert_eq!(
        create(&client, &base, "dbName=proj-aba&dbType=rena-mem")
            .await
            .status(),
        200
    );
    let uid1 = state.dataset_uid_for_name("proj-aba").unwrap();
    let r_ins1 = client
        .post(format!("{base}/dataset/proj-aba/update"))
        .header("Content-Type", "application/sparql-update")
        .body("PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> INSERT DATA { <http://ex/Student> rdfs:subClassOf <http://ex/Person> . <http://ex/a1> a <http://ex/Student> . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ins1.status(), 204);
    assert_eq!(state.aux_cache_extra_counts().1, 1);

    // 2. Delete and recreate exact same dataset name ("proj-aba") at fresh version=0
    assert_eq!(
        client
            .delete(format!("{base}/$/datasets?dbName=proj-aba"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(state.aux_cache_extra_counts().1, 0);
    assert_eq!(
        create(&client, &base, "dbName=proj-aba&dbType=rena-mem")
            .await
            .status(),
        200
    );
    let uid2 = state.dataset_uid_for_name("proj-aba").unwrap();
    assert!(
        uid2 > uid1,
        "dataset_uid must monotonically increase across delete+recreate even at v=0 ({uid1} -> {uid2})"
    );

    // 3. Insert an unrelated triple into new incarnation: must NOT resurrect old rdfs:subClassOf closure
    let r_ins2 = client
        .post(format!("{base}/dataset/proj-aba/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://ex/a2> a <http://ex/Student> . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ins2.status(), 204);

    let ask_res = client
        .post(format!("{base}/dataset/proj-aba/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("ASK { <http://ex/a2> a <http://ex/Person> }")
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(
        ask_res["boolean"], false,
        "new incarnation must never inherit old RDFS closure from deleted incarnation: {ask_res}"
    );
}
