//! Issue #95 自定义 SRL 规则集持久化、只读快照 ProofPath 评估、EC 时态守卫、
//! 只读 GET /explain 与 ACL 权限分层端到端集成测试。

use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser, DEFAULT_TENANT};
use rena_fuseki::routes::router;
use rena_fuseki::state::{AppState, ReasonerConfig};
use rena_storage::{DiskDataset, MemoryDataset};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::task::JoinHandle;

const EX: &str = "http://ex.org/";

fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

async fn spawn_router(app: axum::Router) -> (String, JoinHandle<()>) {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

fn mem_router(union_default: bool) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("demo".to_string(), MemoryDataset::new(1));
    let mut union_set = HashSet::new();
    if union_default {
        union_set.insert("demo".to_string());
    }
    let st = AppState::with_admin(datasets, Vec::new(), union_set, None, false, None);
    router(st)
}

fn disk_router(
    dir: &std::path::Path,
    union_default: bool,
    reasoner: Option<ReasonerConfig>,
) -> axum::Router {
    let ds = DiskDataset::open(dir, 1).expect("open DiskDataset");
    let mut datasets = HashMap::new();
    datasets.insert("demo".to_string(), ds);
    let mut union_set = HashSet::new();
    if union_default {
        union_set.insert("demo".to_string());
    }
    let mut st = AppState::with_admin(datasets, Vec::new(), union_set, None, false, None);
    st.reasoner = reasoner;
    router(st)
}

async fn committed_version(client: &reqwest::Client, base: &str) -> u64 {
    let r = client
        .get(format!("{base}/dataset/demo/version"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    j["committedVersion"].as_u64().unwrap()
}

async fn sparql_update(client: &reqwest::Client, base: &str, update: &str) {
    let r = client
        .post(format!("{base}/dataset/demo/update"))
        .header("Content-Type", "application/sparql-update")
        .body(update.to_string())
        .send()
        .await
        .unwrap();
    assert!(
        r.status().is_success(),
        "update failed: {} -> {}",
        r.status(),
        r.text().await.unwrap_or_default()
    );
}

#[tokio::test]
async fn srl_rulesets_crud_lifecycle_and_conflict_not_found() {
    let (base, h) = spawn_router(mem_router(false)).await;
    let client = reqwest::Client::new();

    // POST 创建
    let srl_v1 = format!("PREFIX ex: <{EX}> RULE {{ ?x ex:out ?y }} WHERE {{ ?x ex:in ?y }}");
    let r = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({
            "id": "r-flow_1.0",
            "srl": srl_v1,
            "description": "first rule"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let created: Value = r.json().await.unwrap();
    assert_eq!(created["id"], "r-flow_1.0");
    assert_eq!(created["ruleCount"], 1);
    assert_eq!(created["stratumCount"], 1);
    assert_eq!(created["description"], "first rule");
    assert_eq!(created["registryGraph"], "urn:rena:sys:rulesets:demo");
    let created_at = created["createdAt"].as_u64().unwrap();

    // 同 id POST 冲突 409
    let dup = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "r-flow_1.0", "srl": srl_v1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 409);

    // GET 列表
    let list_res: Value = client
        .get(format!("{base}/$/datasets/demo/rulesets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_res["rulesets"].as_array().unwrap().len(), 1);
    assert_eq!(list_res["rulesets"][0]["id"], "r-flow_1.0");

    // GET 详情
    let detail = client
        .get(format!("{base}/$/datasets/demo/rulesets/r-flow_1.0"))
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    let detail_json: Value = detail.json().await.unwrap();
    assert_eq!(detail_json["srl"], srl_v1);

    // PUT 更新保留 createdAt
    let srl_v2 = format!(
        "PREFIX ex: <{EX}>\nRULE {{ ?x ex:out ?y }} WHERE {{ ?x ex:in ?y }}\nRULE {{ ?x ex:out2 ?y }} WHERE {{ ?x ex:out ?y }}"
    );
    let put_res = client
        .put(format!("{base}/$/datasets/demo/rulesets/r-flow_1.0"))
        .json(&json!({ "srl": srl_v2, "description": "updated" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status(), 200);
    let put_json: Value = put_res.json().await.unwrap();
    assert_eq!(put_json["ruleCount"], 2);
    assert_eq!(put_json["createdAt"].as_u64().unwrap(), created_at);
    assert!(put_json["updatedAt"].as_u64().unwrap() >= created_at);
    assert_eq!(put_json["description"], "updated");

    // PUT 新建 返回 201
    let put_new = client
        .put(format!("{base}/$/datasets/demo/rulesets/created-by-put"))
        .json(&json!({ "srl": srl_v1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_new.status(), 201);

    // DELETE 204，随后 GET/DELETE 均 404
    let del = client
        .delete(format!("{base}/$/datasets/demo/rulesets/r-flow_1.0"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);

    let after_get = client
        .get(format!("{base}/$/datasets/demo/rulesets/r-flow_1.0"))
        .send()
        .await
        .unwrap();
    assert_eq!(after_get.status(), 404);

    let del2 = client
        .delete(format!("{base}/$/datasets/demo/rulesets/r-flow_1.0"))
        .send()
        .await
        .unwrap();
    assert_eq!(del2.status(), 404);

    h.abort();
}

#[tokio::test]
async fn srl_rulesets_rejects_bad_syntax_imports_for_and_unstratifiable_cycles() {
    let (base, h) = spawn_router(mem_router(false)).await;
    let client = reqwest::Client::new();

    // 非法 id slug -> 400
    let bad_id = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({
            "id": "bad:id",
            "srl": format!("PREFIX ex: <{EX}> RULE {{ ?x ex:a ?y }} WHERE {{ ?x ex:b ?y }}")
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), 400);

    // 语法错 -> 400
    let bad_syn = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "bad1", "srl": "RULE { broken" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_syn.status(), 400);

    // IMPORTS -> 400
    let has_imp = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({
            "id": "imp1",
            "srl": format!("IMPORTS <{EX}ext.srl>\nPREFIX ex: <{EX}> RULE {{ ?x ex:a ?y }} WHERE {{ ?x ex:b ?y }}")
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(has_imp.status(), 400);

    // FOR ?v IN <shape> -> 400
    let has_for = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({
            "id": "for1",
            "srl": format!("PREFIX ex: <{EX}> RULE {{ ?x ex:a ?x }} WHERE {{ ?x a ex:Person }} FOR ?x IN <{EX}PersonShape>")
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(has_for.status(), 400);

    // 不可分层 closed 边环 -> 422 JSON {error: "stratification_error", cycle: [...]}
    let unstrat = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE ex:r1 {{ ?x ex:p ?y }} WHERE {{ ?x ex:seed ?y . NOT {{ ?x ex:q ?y }} }}
        RULE ex:r2 {{ ?x ex:q ?y }} WHERE {{ ?x ex:seed ?y . NOT {{ ?x ex:p ?y }} }}
        "#
    );
    let cyc_res = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "cycle1", "srl": unstrat }))
        .send()
        .await
        .unwrap();
    assert_eq!(cyc_res.status(), 422);
    let cyc_json: Value = cyc_res.json().await.unwrap();
    assert_eq!(cyc_json["error"], "stratification_error");
    assert!(!cyc_json["cycle"].as_array().unwrap().is_empty());

    h.abort();
}

#[tokio::test]
async fn srl_rulesets_persist_across_disk_dataset_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let srl = format!(
        "PREFIX ex: <{EX}> RULE ex:rPersist {{ ?x ex:reachable ?y }} WHERE {{ ?x ex:edge ?y }}"
    );

    // 第一次启动：注册规则集并插入数据
    let (base1, h1) = spawn_router(disk_router(dir.path(), false, None)).await;
    let client = reqwest::Client::new();
    let post = client
        .post(format!("{base1}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "persist-reach", "srl": srl, "description": "durable" }))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 201);
    sparql_update(
        &client,
        &base1,
        &format!("PREFIX ex: <{EX}> INSERT DATA {{ ex:n1 ex:edge ex:n2 }}"),
    )
    .await;
    h1.abort();
    let _ = h1.await;

    // 模拟冷重启：全新 AppState 打开同一 DiskDataset（缓存初始为空）
    let (base2, h2) = spawn_router(disk_router(dir.path(), false, None)).await;
    let list_json: Value = client
        .get(format!("{base2}/$/datasets/demo/rulesets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_json["rulesets"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["rulesets"][0]["id"], "persist-reach");

    let get_json: Value = client
        .get(format!("{base2}/$/datasets/demo/rulesets/persist-reach"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_json["srl"], srl);
    assert_eq!(get_json["description"], "durable");

    let eval_json: Value = client
        .post(format!(
            "{base2}/$/datasets/demo/rulesets/persist-reach/evaluate"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_json["readOnly"], true);
    assert_eq!(eval_json["derived"].as_array().unwrap().len(), 1);
    assert_eq!(
        eval_json["derived"][0]["object"]["value"],
        format!("{EX}n2")
    );

    h2.abort();
    let _ = h2.await;
}

#[tokio::test]
async fn srl_rulesets_evaluate_default_named_multi_and_union_excluding_sys_readonly() {
    let dir = tempfile::tempdir().unwrap();
    // unionDefaultGraph = true
    let (base, h) = spawn_router(disk_router(dir.path(), true, None)).await;
    let client = reqwest::Client::new();

    // 插入默认图与两个命名图数据
    sparql_update(
        &client,
        &base,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            INSERT DATA {{
                ex:sDef ex:tag "def" .
                GRAPH <{EX}g1> {{ ex:sG1 ex:tag "g1" }}
                GRAPH <{EX}g2> {{ ex:sG2 ex:tag "g2" }}
            }}
            "#
        ),
    )
    .await;

    // 规则①：抄写任意 tag，验证默认图/named/multi/union；规则②：探针匹配系统命名图谓词 srl:text
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        PREFIX srl: <https://rena.dev/srl#>
        RULE {{ ?s ex:seen ?t }} WHERE {{ ?s ex:tag ?t }}
        RULE {{ ?s ex:leakedSys ?txt }} WHERE {{ ?s srl:text ?txt }}
        "#
    );
    let post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "scope-test", "srl": srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 201);

    let v_before = committed_version(&client, &base).await;

    // 互斥校验：同时传 graph 与 defaultGraphs -> 400
    let both = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/scope-test/evaluate"
        ))
        .json(&json!({ "graph": format!("{EX}g1"), "defaultGraphs": [format!("{EX}g2")] }))
        .send()
        .await
        .unwrap();
    assert_eq!(both.status(), 400);

    // 1. unionDefaultGraph 下默认评估：包含 def+g1+g2，绝不包含 urn:rena:sys:rulesets:demo 中的 srl:text
    let union_res: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/scope-test/evaluate"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let derived_union = union_res["derived"].as_array().unwrap();
    assert_eq!(
        derived_union.len(),
        3,
        "union must see def+g1+g2 only: {derived_union:?}"
    );
    assert!(
        !derived_union
            .iter()
            .any(|d| d["predicate"]["value"] == format!("{EX}leakedSys")),
        "system named graphs must be excluded from union evaluation"
    );

    // 2. 单命名图 graph=g1
    let g1_res: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/scope-test/evaluate"
        ))
        .json(&json!({ "graph": format!("{EX}g1") }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(g1_res["derived"].as_array().unwrap().len(), 1);
    assert_eq!(g1_res["derived"][0]["object"]["value"], "g1");

    // 3. 多图 defaultGraphs=[g1, g2]
    let multi_res: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/scope-test/evaluate"
        ))
        .json(&json!({ "defaultGraphs": [format!("{EX}g1"), format!("{EX}g2")] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(multi_res["derived"].as_array().unwrap().len(), 2);

    // 4. 关闭 unionDefaultGraph 时仅扫默认图
    let h_no_union_dir = tempfile::tempdir().unwrap();
    let (base_no_union, h_nu) = spawn_router(disk_router(h_no_union_dir.path(), false, None)).await;
    sparql_update(
        &client,
        &base_no_union,
        &format!("PREFIX ex: <{EX}> INSERT DATA {{ ex:sDef ex:tag \"def\" . GRAPH <{EX}g1> {{ ex:sG1 ex:tag \"g1\" }} }}"),
    )
    .await;
    client
        .post(format!("{base_no_union}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "scope-test", "srl": srl }))
        .send()
        .await
        .unwrap();
    let def_only: Value = client
        .post(format!(
            "{base_no_union}/$/datasets/demo/rulesets/scope-test/evaluate"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(def_only["derived"].as_array().unwrap().len(), 1);
    assert_eq!(def_only["derived"][0]["object"]["value"], "def");

    // 严格只读：evaluate 后 committedVersion 未变且图中无任何写入的 ex:seen 三元组
    assert_eq!(committed_version(&client, &base).await, v_before);
    let ask_res: Value = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .body(format!("PREFIX ex: <{EX}> ASK {{ ?s ex:seen ?o }}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ask_res["boolean"], false);

    h_nu.abort();
    let _ = h_nu.await;
    h.abort();
    let _ = h.await;
}

#[tokio::test]
async fn srl_rulesets_evaluate_pinned_snapshot_isolation_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let (base, h) = spawn_router(disk_router(dir.path(), false, None)).await;
    let client = reqwest::Client::new();

    // 注册传递闭包规则与 v1 数据
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE ex:base {{ ?x ex:reach ?y }} WHERE {{ ?x ex:edge ?y }}
        RULE ex:step {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:edge ?z }}
        "#
    );
    sparql_update(
        &client,
        &base,
        &format!("PREFIX ex: <{EX}> INSERT DATA {{ ex:a ex:edge ex:b }}"),
    )
    .await;
    let pin_res: Value = client
        .post(format!("{base}/dataset/demo/pins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = pin_res["ticketId"].as_u64().unwrap();
    let v1_ver = pin_res["version"].as_u64().unwrap();

    // 在 v2 之后再注册规则集与追加图边，确保规则集与数据变更都不污染 v1 快照
    sparql_update(
        &client,
        &base,
        &format!("PREFIX ex: <{EX}> INSERT DATA {{ ex:b ex:edge ex:c }}"),
    )
    .await;
    let post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "reach", "srl": srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 201);
    let v_latest = committed_version(&client, &base).await;
    assert!(v_latest > v1_ver);

    // 评估 v1 快照：仅得出 a->b（1 条），且 snapshotVersion == v1_ver（而非 v_latest！）
    let eval_v1: Value = client
        .post(format!("{base}/$/datasets/demo/rulesets/reach/evaluate"))
        .json(&json!({ "version": ticket }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_v1["snapshotVersion"].as_u64().unwrap(), v1_ver);
    assert_eq!(eval_v1["derived"].as_array().unwrap().len(), 1);

    // 评估当前最新态：得出 a->b, b->c, a->c（3 条），snapshotVersion == v_latest
    let eval_now: Value = client
        .post(format!("{base}/$/datasets/demo/rulesets/reach/evaluate"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_now["snapshotVersion"].as_u64().unwrap(), v_latest);
    assert_eq!(eval_now["derived"].as_array().unwrap().len(), 3);

    // 释放钉扎票后返回 410 Gone
    let del = client
        .delete(format!("{base}/dataset/demo/pins/{ticket}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    let stale = client
        .post(format!("{base}/$/datasets/demo/rulesets/reach/evaluate"))
        .json(&json!({ "version": ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 410);

    // MemoryDataset 指定 version -> 400
    let (mem_base, h_mem) = spawn_router(mem_router(false)).await;
    client
        .post(format!("{mem_base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "reach", "srl": srl }))
        .send()
        .await
        .unwrap();
    let mem_pin = client
        .post(format!(
            "{mem_base}/$/datasets/demo/rulesets/reach/evaluate"
        ))
        .json(&json!({ "version": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(mem_pin.status(), 400);

    h_mem.abort();
    let _ = h_mem.await;
    h.abort();
    let _ = h.await;
}

#[tokio::test]
async fn srl_rulesets_evaluate_ec_temporal_filter_proof_path() {
    let (base, h) = spawn_router(mem_router(false)).await;
    let client = reqwest::Client::new();

    sparql_update(
        &client,
        &base,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            PREFIX ec: <https://rena.dev/ec#>
            INSERT DATA {{
                ex:unit1 ex:candidate true .
                ex:ev1 ec:happensAt 2 ; ec:initiates ex:fl1 .
                ex:ev2 ec:happensAt 8 ; ec:terminates ex:fl1 .
                ex:fl1 ec:fluentOf ex:unit1 ; ec:prop ex:status ; ec:value ex:armed .
            }}
            "#
        ),
    )
    .await;

    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        PREFIX fn: <https://rena.dev/fn#>
        RULE ex:rTemporal {{ ?u ex:readyAtT5 true }} WHERE {{
            ?u ex:candidate true .
            FILTER(fn:holdsAt(?u, ex:status, ex:armed, 5))
        }}
        "#
    );
    let post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "ec-temporal", "srl": srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 201);

    let eval_res = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/ec-temporal/evaluate"
        ))
        .json(&json!({
            "targets": [{
                "subject": format!("{EX}unit1"),
                "predicate": format!("{EX}readyAtT5"),
                "object": "\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>"
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(eval_res.status(), 200);
    let eval_json: Value = eval_res.json().await.unwrap();
    assert_eq!(eval_json["derived"].as_array().unwrap().len(), 1);
    let target_proof = &eval_json["targets"][0]["proof"];
    assert_eq!(target_proof["kind"], "Derived");
    assert_eq!(target_proof["ruleId"], format!("{EX}rTemporal"));
    let guards = target_proof["filterGuards"].as_array().unwrap();
    assert_eq!(guards.len(), 1);
    assert_eq!(guards[0]["kind"], "ec_temporal");
    assert_eq!(guards[0]["satisfied"], true);
    assert_eq!(target_proof["premises"][0]["kind"], "Asserted");

    h.abort();
    let _ = h.await;
}

#[tokio::test]
async fn explain_get_rebuilds_derivations_strictly_readonly() {
    let dir = tempfile::tempdir().unwrap();
    let (base1, h1) =
        spawn_router(disk_router(dir.path(), false, Some(ReasonerConfig::Rdfs))).await;
    let client = reqwest::Client::new();

    // 插入子纲公理与实例（RDFS 物化写入 ex:alice a ex:Animal）
    sparql_update(
        &client,
        &base1,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
            INSERT DATA {{
                ex:Cat rdfs:subClassOf ex:Animal .
                ex:alice a ex:Cat .
            }}
            "#
        ),
    )
    .await;
    let v_after_update = committed_version(&client, &base1).await;

    // 1. 首次与重复 explain 均在缺少 derivations 侧表时走只读重建（rebuild_derivations_readonly），
    //    返回 200 且 committedVersion 严格不变
    for round in 0..2 {
        let ex = client
            .get(format!("{base1}/dataset/demo/explain"))
            .query(&[
                ("s", format!("<{EX}alice>")),
                (
                    "p",
                    "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_string(),
                ),
                ("o", format!("<{EX}Animal>")),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(ex.status(), 200, "round {round} explain should succeed");
        let ttl = ex.text().await.unwrap();
        assert!(ttl.contains("derivedBy") || ttl.contains("Animal"));
        assert_eq!(
            committed_version(&client, &base1).await,
            v_after_update,
            "GET /explain round {round} must never increment committedVersion"
        );
    }

    // 2. 断言三元组 fail-closed 返回 404，committedVersion 仍不变
    let ex_asserted = client
        .get(format!("{base1}/dataset/demo/explain"))
        .query(&[
            ("s", format!("<{EX}alice>")),
            (
                "p",
                "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_string(),
            ),
            ("o", format!("<{EX}Cat>")),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(ex_asserted.status(), 404);
    assert_eq!(committed_version(&client, &base1).await, v_after_update);

    h1.abort();
    let _ = h1.await;

    // 3. 冷重启新 AppState（无内存 DerivedState 时 fail-closed 返回 404，同样零 WriteTx）
    let (base2, h2) =
        spawn_router(disk_router(dir.path(), false, Some(ReasonerConfig::Rdfs))).await;
    let ex2 = client
        .get(format!("{base2}/dataset/demo/explain"))
        .query(&[
            ("s", format!("<{EX}alice>")),
            (
                "p",
                "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_string(),
            ),
            ("o", format!("<{EX}Animal>")),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(ex2.status(), 404);
    assert_eq!(
        committed_version(&client, &base2).await,
        v_after_update,
        "cold fail-closed GET /explain must never start WriteTx or increment committedVersion"
    );

    h2.abort();
    let _ = h2.await;
}

struct HeaderUserAuth;

impl AuthPolicy for HeaderUserAuth {
    fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
        if headers.get("x-user").is_some() {
            Ok(())
        } else {
            Err("missing x-user".into())
        }
    }

    fn authenticate(&self, headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
        let user = headers
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "missing x-user".to_string())?;
        Ok(VerifiedUser {
            tenant: DEFAULT_TENANT.to_string(),
            user: user.to_string(),
        })
    }
}

struct ReaderWriterAcl;

impl AclPolicy for ReaderWriterAcl {
    fn authorize(&self, _tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        if dataset != "demo" {
            return false;
        }
        match user {
            "alice-reader" => op == Op::Read,
            "bob-writer" => op <= Op::Write,
            _ => false,
        }
    }
}

#[tokio::test]
async fn srl_rulesets_acl_read_vs_write_permissions() {
    let mut datasets = HashMap::new();
    datasets.insert("demo".to_string(), MemoryDataset::new(1));
    let mut st = AppState::new(datasets, Vec::<PathBuf>::new());
    st.auth = Some(Arc::new(HeaderUserAuth));
    st.acl = Some(Arc::new(ReaderWriterAcl));
    let (base, h) = spawn_router(router(st)).await;
    let client = reqwest::Client::new();

    let srl = format!("PREFIX ex: <{EX}> RULE {{ ?x ex:out ?y }} WHERE {{ ?x ex:in ?y }}");

    // 1. Reader 禁止 POST/PUT/DELETE (Write 档 -> 403)
    let r_post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .header("x-user", "alice-reader")
        .json(&json!({ "id": "r1", "srl": srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_post.status(), 403);

    // 2. Writer 允许 POST 注册 -> 201
    let w_post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .header("x-user", "bob-writer")
        .json(&json!({ "id": "r1", "srl": srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(w_post.status(), 201);

    // 3. Reader 允许 GET list / GET detail / POST evaluate (Read 档 -> 200)
    assert_eq!(
        client
            .get(format!("{base}/$/datasets/demo/rulesets"))
            .header("x-user", "alice-reader")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("{base}/$/datasets/demo/rulesets/r1"))
            .header("x-user", "alice-reader")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .post(format!("{base}/$/datasets/demo/rulesets/r1/evaluate"))
            .header("x-user", "alice-reader")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // 4. Reader 禁止 PUT/DELETE -> 403
    assert_eq!(
        client
            .put(format!("{base}/$/datasets/demo/rulesets/r1"))
            .header("x-user", "alice-reader")
            .json(&json!({ "srl": srl }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .delete(format!("{base}/$/datasets/demo/rulesets/r1"))
            .header("x-user", "alice-reader")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // 5. Writer 允许 PUT/DELETE -> 200 / 204
    assert_eq!(
        client
            .put(format!("{base}/$/datasets/demo/rulesets/r1"))
            .header("x-user", "bob-writer")
            .json(&json!({ "srl": srl }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .delete(format!("{base}/$/datasets/demo/rulesets/r1"))
            .header("x-user", "bob-writer")
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    h.abort();
    let _ = h.await;
}

#[tokio::test]
async fn srl_rulesets_sparql_rl_media_and_group_ground_eval() {
    let (base, h) = spawn_router(mem_router(false)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    sparql_update(
        &client,
        &base,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            INSERT DATA {{
                ex:a ex:seed true .
                ex:i1 ex:group ex:g1 ; ex:val 2 .
                ex:i2 ex:group ex:g1 ; ex:val 5 .
            }}
            "#
        ),
    )
    .await;

    let srl = format!(
        r#"
PREFIX ex: <{EX}>
RULE ex:r0 {{ ex:d ex:seed true }} WHERE {{ }}
RULE ex:r1 {{ ?x ex:ok ?x }} WHERE GROUND {{
    ?x ex:seed true .
    NOT GROUND {{ ?x ex:blocked true }}
}}
RULE ex:r2 {{ ?g ex:sum ?s }} WHERE {{
    GROUP BY ?g {{
        ?item ex:group ?g .
        ?item ex:val ?v .
    }} [ ?s := SUM(?v) ]
}}
"#
    );

    let post_resp = client
        .post(format!("{base}/$/datasets/demo/rulesets?id=rl-media"))
        .header("Content-Type", "application/sparql-rl")
        .body(srl.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 201);

    let put_resp = client
        .put(format!("{base}/$/datasets/demo/rulesets/rl-media"))
        .header("Content-Type", "application/sparql-rl")
        .body(srl.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 200);

    let get_srl = client
        .get(format!("{base}/$/datasets/demo/rulesets/rl-media"))
        .header("Accept", "application/sparql-rl")
        .send()
        .await
        .unwrap();
    assert_eq!(get_srl.status(), 200);
    assert_eq!(get_srl.text().await.unwrap(), srl);

    let eval_resp = client
        .post(format!("{base}/$/datasets/demo/rulesets/rl-media/evaluate"))
        .json(&json!({ "includeProofs": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(eval_resp.status(), 200);
    let eval_json: Value = eval_resp.json().await.unwrap();
    let derived = eval_json["derived"].as_array().unwrap();
    assert!(derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}a") && t["predicate"]["value"] == format!("{EX}ok")
    }));
    assert!(!derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}d") && t["predicate"]["value"] == format!("{EX}ok")
    }));
    assert!(derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}g1")
            && t["predicate"]["value"] == format!("{EX}sum")
            && t["object"]["value"] == "7"
    }));
    assert!(derived.iter().any(|t| {
        t["proof"]["negativeGuards"]
            .as_array()
            .is_some_and(|gs| gs.iter().any(|g| g["groundOnly"] == true))
    }));
    assert!(derived.iter().any(|t| {
        t["proof"]["filterGuards"]
            .as_array()
            .is_some_and(|gs| gs.iter().any(|g| g["kind"] == "group"))
    }));

    h.abort();
    let _ = h.await;
}

/// `#152` `T-03, T-07` (`SRL-HTTP`):
/// - `DiskDataset` 原生无解码谓词裁剪下精确还原 `stats.baseTriples`（含未涉及噪声谓词）；
/// - `includeProofs=false` + `targets=None` 时返回 `proofTruncated=false` 且 `proofRecords=0`；
/// - `includeProofs=false` + `targets=Some(...)` 时保留 `targets[].proof`（含被裁剪谓词断言核对）；
/// - `Collection`（`rdf:first`/`rdf:rest`）在裁剪下不丢失、内置 SPARQL 函数走无 EC 桥接正常、`FN_NS` 出现在 `SET` 内也触发 EC 构建。
#[tokio::test]
async fn i152_srl_native_eval_pruned_base_triples_include_proofs_collection_and_ec_fn() {
    let dir = tempfile::tempdir().unwrap();
    let (base, h) = spawn_router(disk_router(dir.path(), false, None)).await;
    let client = reqwest::Client::new();

    // 写入 3 个规则有效三元组 + 4 个完全无关谓词的噪声三元组 + RDF list + EC 事件
    sparql_update(
        &client,
        &base,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
            PREFIX ec: <https://rena.dev/ec#>
            INSERT DATA {{
                ex:a ex:edge ex:b .
                ex:b ex:edge ex:c .
                ex:c ex:edge ex:d .
                ex:a ex:name "Alice" .
                ex:b ex:name "Bob" .
                ex:c ex:name "Carol" .
                ex:noise1 ex:noisePred "unrelated1" .
                ex:noise2 ex:noisePred "unrelated2" .
                ex:noise3 ex:otherNoise 99 .
                ex:bag ex:items (ex:x1 ex:x2) .
                ex:u1 ex:candidate true .
                ex:ev1 ec:happensAt 1 ; ec:initiates ex:fl1 .
                ex:fl1 ec:fluentOf ex:u1 ; ec:prop ex:state ; ec:value ex:on .
            }}
            "#
        ),
    )
    .await;

    // 1) 传递闭包规则 + 内置 SPARQL 函数 SET/FILTER（无 EC，应走 native pruned fast path）
    let reach_srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE ex:r1 {{ ?x ex:reach ?y }} WHERE {{ ?x ex:edge ?y }}
        RULE ex:r2 {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:edge ?z }}
        RULE ex:rBuiltIn {{ ?x ex:tag ?lbl }} WHERE {{
            ?x ex:edge ?y .
            ?x ex:name ?n .
            SET (?lbl := CONCAT("tag:", ?n))
            FILTER(STRLEN(?n) >= 3)
        }}
        "#
    );
    let r_post = client
        .post(format!("{base}/$/datasets/demo/rulesets"))
        .json(&json!({ "id": "pruned-fast", "srl": reach_srl }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_post.status(), 201);

    // 1a) includeProofs=false + maxProofSteps=1 + targets=None:
    //     total derived > 1, 但 proofRecords 必须为 0 且 proofTruncated 必须为 false！
    //     同时 baseTriples 必须包含全部默认图断言三元组（含 ex:noisePred / ex:items / ex:ev1 等），而非仅 ex:edge/ex:name！
    let eval_no_proof: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/pruned-fast/evaluate"
        ))
        .json(&json!({
            "includeProofs": false,
            "maxProofSteps": 1
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // 精确计数默认图实际三元组数（应与 SELECT COUNT 相同且远大于仅 edge/name 的 6 条）
    let count_resp: Value = client
        .post(format!("{base}/dataset/demo/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected_base: usize = count_resp["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(expected_base >= 15);
    assert_eq!(
        eval_no_proof["stats"]["baseTriples"].as_u64().unwrap() as usize,
        expected_base,
        "pruned native scan must preserve exact baseTriples: {eval_no_proof}"
    );
    assert_eq!(
        eval_no_proof["stats"]["proofRecords"].as_u64().unwrap(),
        0,
        "includeProofs=false with targets=None must record 0 proofs"
    );
    assert_eq!(
        eval_no_proof["stats"]["proofTruncated"], false,
        "includeProofs=false with targets=None must set proofTruncated=false"
    );
    let derived_arr = eval_no_proof["derived"].as_array().unwrap();
    assert!(derived_arr.iter().any(|row| {
        row["predicate"]["value"] == format!("{EX}tag") && row["object"]["value"] == "tag:Alice"
    }));
    assert!(derived_arr.iter().all(|row| row["proof"].is_null()));

    // 1b) includeProofs=false + targets=Some([derived triple, pruned asserted noise triple]):
    //     targets[].proof 必须完整保留，且被谓词裁剪的噪声断言三元组 asserted=true, proof.kind="Asserted"
    let eval_with_targets: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/pruned-fast/evaluate"
        ))
        .json(&json!({
            "includeProofs": false,
            "targets": [
                {
                    "subject": format!("{EX}a"),
                    "predicate": format!("{EX}reach"),
                    "object": format!("{EX}c")
                },
                {
                    "subject": format!("{EX}noise1"),
                    "predicate": format!("{EX}noisePred"),
                    "object": "\"unrelated1\""
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_with_targets["targets"][0]["derived"], true);
    assert_eq!(eval_with_targets["targets"][0]["proof"]["kind"], "Derived");
    assert_eq!(eval_with_targets["targets"][1]["asserted"], true);
    assert_eq!(eval_with_targets["targets"][1]["derived"], false);
    assert_eq!(eval_with_targets["targets"][1]["proof"]["kind"], "Asserted");

    // 2) Collection 规则（rdf:first / rdf:rest 自动纳入 static_meta 谓词集不被裁剪）
    let list_srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE ex:rList {{ ?b ex:headItem ?h }} WHERE {{ ?b ex:items (?h ?t) }}
        "#
    );
    assert_eq!(
        client
            .post(format!("{base}/$/datasets/demo/rulesets"))
            .json(&json!({ "id": "list-rule", "srl": list_srl }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    let eval_list: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/list-rule/evaluate"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_list["derived"].as_array().unwrap().len(), 1);
    assert_eq!(
        eval_list["derived"][0]["object"]["value"],
        format!("{EX}x1")
    );

    // 3) FN_NS 出现在 ASSIGN (SET) 内也触发 EC 上下文构建
    let ec_set_srl = format!(
        r#"
        PREFIX ex: <{EX}>
        PREFIX fn: <https://rena.dev/fn#>
        RULE ex:rEcSet {{ ?u ex:armedFlag ?ok }} WHERE {{
            ?u ex:candidate true .
            SET (?ok := fn:holdsAt(?u, ex:state, ex:on, 5))
            FILTER(?ok = true)
        }}
        "#
    );
    assert_eq!(
        client
            .post(format!("{base}/$/datasets/demo/rulesets"))
            .json(&json!({ "id": "ec-in-set", "srl": ec_set_srl }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    let eval_ec_set: Value = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/ec-in-set/evaluate"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eval_ec_set["derived"].as_array().unwrap().len(), 1);
    assert_eq!(eval_ec_set["derived"][0]["object"]["value"], "true");

    h.abort();
    let _ = h.await;
}

/// `#152` 零 DOM 流式 JSON 编码与转义/RDF 1.2/DataBlock/DepthTruncated/guards 等价锁
#[tokio::test]
async fn i152_streaming_json_proof_parity_escaping_triple_term_depth_and_guards() {
    let (base, h) = spawn_router(mem_router(false)).await;
    let client = reqwest::Client::new();

    sparql_update(
        &client,
        &base,
        &format!(
            r#"
            PREFIX ex: <{EX}>
            INSERT DATA {{
                ex:n1 ex:raw "a\"b\\c\n中文" .
                ex:n1 ex:rtl "مرحبا"@ar--rtl .
                ex:n1 ex:qt <<( ex:s0 ex:label "q\"v" )>> .
                ex:n1 ex:edge ex:n2 .
                ex:n2 ex:edge ex:n3 .
            }}
            "#
        ),
    )
    .await;

    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        DATA {{ ex:d0 ex:seed "data\"ok" . }}
        RULE ex:r1 {{ ?x ex:reach ?y }} WHERE {{ ?x ex:edge ?y }}
        RULE ex:r2 {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:edge ?z }}
        RULE ex:rGuard {{ ?x ex:tagged ?out }} WHERE {{
            ?x ex:raw ?r .
            ex:d0 ex:seed ?ds .
            NOT {{ ?x ex:blocked true }}
            SET (?out := CONCAT(?r, "|", ?ds))
            FILTER(STRLEN(?r) > 2)
        }}
        RULE ex:rMeta {{ ?x ex:sawRtl ?rtl ; ex:sawQt ?qt }} WHERE {{
            ?x ex:rtl ?rtl ; ex:qt ?qt .
        }}
        "#
    );
    assert_eq!(
        client
            .post(format!("{base}/$/datasets/demo/rulesets"))
            .json(&json!({ "id": "stream-parity", "srl": srl }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let resp = client
        .post(format!(
            "{base}/$/datasets/demo/rulesets/stream-parity/evaluate"
        ))
        .json(&json!({
            "includeProofs": true,
            "maxProofDepth": 1,
            "targets": [
                { "subject": format!("{EX}n1"), "predicate": format!("{EX}reach"), "object": format!("{EX}n3") },
                { "subject": format!("{EX}n1"), "predicate": format!("{EX}edge"), "object": format!("{EX}n2") },
                { "subject": format!("{EX}n1"), "predicate": format!("{EX}missingPred"), "object": format!("{EX}n9") }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let body: Value = resp.json().await.unwrap();
    let derived = body["derived"].as_array().unwrap();

    // Escaping + SET + NOT + FILTER + DataBlock premise
    let tagged = derived
        .iter()
        .find(|d| d["predicate"]["value"] == format!("{EX}tagged"))
        .expect("tagged derived");
    assert_eq!(tagged["object"]["value"], "a\"b\\c\n中文|data\"ok");
    assert_eq!(tagged["proof"]["kind"], "Derived");
    assert_eq!(tagged["proof"]["ruleId"], format!("{EX}rGuard"));
    assert_eq!(
        tagged["proof"]["bindings"]["out"]["value"],
        "a\"b\\c\n中文|data\"ok"
    );
    assert!(tagged["proof"]["negativeGuards"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["groundOnly"] == false));
    let filter_guards = tagged["proof"]["filterGuards"].as_array().unwrap();
    assert_eq!(filter_guards.len(), 1);
    assert!(!filter_guards[0]["expression"]
        .as_str()
        .unwrap_or("")
        .is_empty());
    assert_eq!(filter_guards[0]["satisfied"], true);
    assert!(tagged["proof"]["premises"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["kind"] == "DataBlock"));

    // RDF 1.2 dirLangString & quoted TripleTerm
    let saw_rtl = derived
        .iter()
        .find(|d| d["predicate"]["value"] == format!("{EX}sawRtl"))
        .unwrap();
    assert_eq!(saw_rtl["object"]["xml:lang"], "ar");
    assert_eq!(saw_rtl["object"]["its:dir"], "rtl");
    let saw_qt = derived
        .iter()
        .find(|d| d["predicate"]["value"] == format!("{EX}sawQt"))
        .unwrap();
    assert_eq!(saw_qt["object"]["type"], "triple");
    assert_eq!(saw_qt["object"]["object"]["value"], "q\"v");

    // DepthTruncated at maxProofDepth=1 for 2-hop reach & targets matrix
    let targets = body["targets"].as_array().unwrap();
    assert_eq!(targets[0]["derived"], true);
    assert_eq!(targets[0]["proof"]["kind"], "Derived");
    assert!(targets[0]["proof"]["premises"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["kind"] == "DepthTruncated"));
    assert_eq!(targets[1]["asserted"], true);
    assert_eq!(targets[1]["proof"]["kind"], "Asserted");
    assert_eq!(targets[2]["derived"], false);
    assert_eq!(targets[2]["asserted"], false);
    assert_eq!(targets[2]["proof"]["kind"], "RecordMissing");

    h.abort();
    let _ = h.await;
}
