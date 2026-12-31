//! Issue #94 单事务原子 SPARQL Update / 乐观锁版本 / 提交前 SHACL 门禁集成测试

use rena_fuseki::build_router;
use rena_fuseki::state::{AppState, ReasonerConfig};
use rena_storage::MemoryDataset;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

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

fn app_default() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    build_router(datasets)
}

fn app_with_rdfs() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let mut state = AppState::new(datasets, Vec::<PathBuf>::new());
    state.reasoner = Some(ReasonerConfig::Rdfs);
    rena_fuseki::routes::router(state)
}

async fn get_version(client: &reqwest::Client, base: &str) -> u64 {
    let r = client
        .get(format!("{base}/dataset/default/version"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    j["committedVersion"].as_u64().unwrap()
}

async fn ask_query(client: &reqwest::Client, base: &str, sparql: &str) -> bool {
    let r = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    j["boolean"].as_bool().unwrap()
}

#[tokio::test]
async fn atomic_update_http_commit_rollback_version_conflict_and_shacl_gate() {
    let base = spawn(app_default()).await;
    let client = reqwest::Client::new();

    // 1. 基础校验：非 atomic 模式携带 X-Rena-Expected-Version / X-Rena-Shapes-Graph 返回 400
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Expected-Version", "0")
        .body("INSERT DATA { <http://ex/x> <http://ex/p> \"v\" }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // 2. 未知 X-Rena-Transaction 返回 400
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "magic")
        .body("INSERT DATA { <http://ex/x> <http://ex/p> \"v\" }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // 3. 默认模式（无头）保持既有逐操作部分提交向后兼容
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("CREATE GRAPH <http://ex/existing>")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);

    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body(
            "INSERT DATA { <http://ex/partial> <http://ex/p> \"kept\" . } ;
             CREATE GRAPH <http://ex/existing>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    assert!(
        ask_query(
            &client,
            &base,
            "ASK { <http://ex/partial> <http://ex/p> \"kept\" }"
        )
        .await
    );

    // 4. Atomic 模式：op2 失败（Eval -> 500；非 SILENT 远程 LOAD Unsupported -> 400）时 op1 完全回滚，版本号不变
    let ver_before_fail = get_version(&client, &base).await;
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .body(
            "INSERT DATA { <http://ex/atomic_fail> <http://ex/p> \"no\" . } ;
             CREATE GRAPH <http://ex/existing>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    assert_eq!(get_version(&client, &base).await, ver_before_fail);
    assert!(
        !ask_query(
            &client,
            &base,
            "ASK { <http://ex/atomic_fail> <http://ex/p> \"no\" }"
        )
        .await
    );

    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .body(
            "INSERT DATA { <http://ex/atomic_load_fail> <http://ex/p> \"no\" . } ;
             LOAD <http://example.invalid/x.ttl>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(get_version(&client, &base).await, ver_before_fail);
    assert!(
        !ask_query(
            &client,
            &base,
            "ASK { <http://ex/atomic_load_fail> <http://ex/p> \"no\" }"
        )
        .await
    );

    // 5. Atomic + 正确版本号：多操作一次提交
    let v = get_version(&client, &base).await;
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Expected-Version", v.to_string())
        .body(
            "INSERT DATA { <http://ex/a1> <http://ex/p> \"v1\" . } ;
             INSERT DATA { <http://ex/a2> <http://ex/p> \"v2\" . }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(get_version(&client, &base).await, v + 1);

    // 6. 版本冲突返回 409 JSON {"error":"version_conflict","expected":v,"actual":v+1}
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Expected-Version", v.to_string())
        .body("INSERT DATA { <http://ex/stale> <http://ex/p> \"x\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    let conflict: Value = r.json().await.unwrap();
    assert_eq!(conflict["error"], "version_conflict");
    assert_eq!(conflict["expected"], v);
    assert_eq!(conflict["actual"], v + 1);
    assert!(
        !ask_query(
            &client,
            &base,
            "ASK { <http://ex/stale> <http://ex/p> \"x\" }"
        )
        .await
    );

    // 7. 写入 SHACL shapes 图并用 X-Rena-Shapes-Graph + X-Rena-Shapes-Target-Graph 校验
    let shapes_ttl = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://ex/> .
        ex:PersonShape a sh:NodeShape ;
            sh:targetClass ex:Person ;
            sh:property [
                sh:path ex:name ;
                sh:minCount 1 ;
            ] .
    "#;
    let r = client
        .put(format!(
            "{base}/dataset/default/data?graph=http%3A%2F%2Fex%2Fshapes"
        ))
        .header("Content-Type", "text/turtle")
        .body(shapes_ttl)
        .send()
        .await
        .unwrap();
    assert!(r.status() == 200 || r.status() == 201);

    // 违规提交：Alice 没有 ex:name -> 返回 422 SHACL 报告，零写入且版本不变
    let ver_before_shacl = get_version(&client, &base).await;
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .header("X-Rena-Shapes-Target-Graph", "http://ex/data")
        .body("INSERT DATA { GRAPH <http://ex/data> { <http://ex/alice> a <http://ex/Person> . } }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    let report: Value = r.json().await.unwrap();
    assert_eq!(report["head"]["conforms"], false);
    assert_eq!(get_version(&client, &base).await, ver_before_shacl);
    assert!(
        !ask_query(
            &client,
            &base,
            "ASK { GRAPH <http://ex/data> { <http://ex/alice> a <http://ex/Person> } }"
        )
        .await
    );

    // 合规提交：带 ex:name -> 204 提交成功
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .header("X-Rena-Shapes-Target-Graph", "http://ex/data")
        .body(
            "INSERT DATA { GRAPH <http://ex/data> {
                <http://ex/alice> a <http://ex/Person> ;
                                  <http://ex/name> \"Alice\" .
             } }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert!(
        ask_query(
            &client,
            &base,
            "ASK { GRAPH <http://ex/data> { <http://ex/alice> <http://ex/name> \"Alice\" } }"
        )
        .await
    );
}

#[tokio::test]
async fn atomic_update_http_integrates_with_rdfs_reasoning_and_rolls_back_cleanly() {
    let base = spawn(app_with_rdfs()).await;
    let client = reqwest::Client::new();

    // 1. 失败的原子更新不触发也不泄露 DerivedState
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .body(
            "INSERT DATA {
                <http://ex/Sub> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/Sup> .
                <http://ex/x> a <http://ex/Sub> .
             } ;
             DROP GRAPH <http://ex/missing>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    assert!(!ask_query(&client, &base, "ASK { <http://ex/x> a <http://ex/Sup> }").await);

    // 2. 成功的原子更新一次性原子物化 RDFS 派生三元组
    let r = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .body(
            "INSERT DATA {
                <http://ex/Sub> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/Sup> .
                <http://ex/x> a <http://ex/Sub> .
             }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert!(ask_query(&client, &base, "ASK { <http://ex/x> a <http://ex/Sup> }").await);
}

#[tokio::test]
async fn i152_atomic_update_incremental_shacl_cache_guards_and_reasoner_eviction() {
    use std::time::Instant;

    // 1. Standalone (reasoner = None): incremental SHACL caches baseline, handles shapes mutation,
    //    422, 409, CLEAR DEFAULT, and interleaved non-atomic writes cleanly
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let state =
        AppState::new(datasets, Vec::<PathBuf>::new()).with_aux_cache_limits(8 * 1024 * 1024, 64);
    let base = spawn(rena_fuseki::routes::router(state.clone())).await;
    let client = reqwest::Client::new();

    let shapes_ttl = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://ex/> .
        ex:PersonShape a sh:NodeShape ;
            sh:targetClass ex:Person ;
            sh:property [ sh:path ex:name ; sh:minCount 1 ] .
    "#;
    assert!(matches!(
        client
            .put(format!(
                "{base}/dataset/default/data?graph=http://ex/shapes"
            ))
            .header("Content-Type", "text/turtle")
            .body(shapes_ttl)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200 | 201
    ));

    // Seed 100 valid Persons atomically (establishes SHACL cache baseline)
    let mut bulk = String::from("INSERT DATA { ");
    for i in 0..100 {
        bulk.push_str(&format!(
            "<http://ex/p{i}> a <http://ex/Person> ; <http://ex/name> \"N{i}\" . "
        ));
    }
    bulk.push('}');
    let r_seed = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body(bulk)
        .send()
        .await
        .unwrap();
    assert_eq!(r_seed.status(), 204);
    assert_eq!(
        state.aux_cache_extra_counts().0,
        1,
        "successful atomic commit must publish ShaclIncrementalCacheEntry"
    );

    // 5 sequential incremental atomic updates should reuse SHACL cache and run rapidly
    let t0 = Instant::now();
    for k in 0..5 {
        let r = client
            .post(format!("{base}/dataset/default/update"))
            .header("Content-Type", "application/sparql-update")
            .header("X-Rena-Transaction", "atomic")
            .header("X-Rena-Shapes-Graph", "http://ex/shapes")
            .body(format!(
                "INSERT DATA {{ <http://ex/inc{k}> a <http://ex/Person> ; <http://ex/name> \"Inc{k}\" . }}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 204);
    }
    let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 5.0;
    assert!(
        avg_ms < 250.0,
        "sanity latency bound on CI debug build ({avg_ms:.2}ms)"
    );

    // 422 Violation must NOT pollute cache or advance dataset
    let ver_before_422 = get_version(&client, &base).await;
    let r_422 = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body("INSERT DATA { <http://ex/bad> a <http://ex/Person> . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_422.status(), 422);
    assert_eq!(get_version(&client, &base).await, ver_before_422);

    // 409 Expected-Version mismatch must NOT pollute cache
    let r_409 = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .header("X-Rena-Expected-Version", "999999")
        .body(
            "INSERT DATA { <http://ex/good409> a <http://ex/Person> ; <http://ex/name> \"Ok\" . }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_409.status(), 409);

    // Next valid commit after 422+409 still succeeds accurately
    let r_ok_after_err = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body("INSERT DATA { <http://ex/bad> a <http://ex/Person> ; <http://ex/name> \"Fixed\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok_after_err.status(), 204);

    // Mutate Shapes graph inside atomic batch (require ex:email too) -> immediately rejects existing Person missing ex:email!
    let r_shape_mod = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body(
            "INSERT DATA { GRAPH <http://ex/shapes> { \
                <http://ex/PersonShape> <http://www.w3.org/ns/shacl#property> [ \
                    <http://www.w3.org/ns/shacl#path> <http://ex/email> ; \
                    <http://www.w3.org/ns/shacl#minCount> 1 \
                ] . \
            } }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_shape_mod.status(),
        422,
        "shapes graph modification inside atomic update must bypass cached Shapes and catch existing missing ex:email"
    );

    // Interleaved non-atomic update invalidates version -> next atomic check sees it via FallbackFull and catches violation!
    let r_non_atomic = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://ex/sneak> a <http://ex/Person> . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_non_atomic.status(), 204);
    let r_catch_sneak = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body("INSERT DATA { <http://ex/other> <http://ex/tag> \"x\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_catch_sneak.status(), 422);

    // CLEAR DEFAULT; INSERT valid Person -> resets cleanly and conforms 204!
    let r_clear = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body("CLEAR DEFAULT ; INSERT DATA { <http://ex/fresh> a <http://ex/Person> ; <http://ex/name> \"Fresh\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_clear.status(), 204);

    // 2. With Reasoner (Rdfs):
    //    - Named target graph (`X-Rena-Shapes-Target-Graph`) publishes SHACL cache (`extra_counts.0 == 1`);
    //    - Subsequent default-graph atomic update (`shapes_target_graph.is_none()`) suppresses pre-reasoning baseline
    //      publish AND evicts existing Shacl entry (`invalidate_shacl_default_graph` -> `extra_counts.0 == 0`)
    //      and deducts full budget bytes!
    let mut ds_reasoner = HashMap::new();
    ds_reasoner.insert("default".to_string(), MemoryDataset::new(1));
    let mut st_r = AppState::new(ds_reasoner, Vec::<PathBuf>::new())
        .with_aux_cache_limits(8 * 1024 * 1024, 64);
    st_r.reasoner = Some(ReasonerConfig::Rdfs);
    let base_r = spawn(rena_fuseki::routes::router(st_r.clone())).await;

    assert!(matches!(
        client
            .put(format!(
                "{base_r}/dataset/default/data?graph=http://ex/shapes"
            ))
            .header("Content-Type", "text/turtle")
            .body(shapes_ttl)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200 | 201
    ));

    // Step A: named target graph with RDFS reasoner -> allowed to publish SHACL cache entry
    let r_named = client
        .post(format!("{base_r}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .header("X-Rena-Shapes-Target-Graph", "http://ex/namedData")
        .body("INSERT DATA { GRAPH <http://ex/namedData> { <http://ex/n1> a <http://ex/Person> ; <http://ex/name> \"N1\" . } }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_named.status(), 204);
    assert_eq!(st_r.aux_cache_extra_counts().0, 1);

    // Step B: default graph atomic update with RDFS reasoner -> MUST NOT publish baseline AND MUST evict prior Shacl entry cleanly!
    let r_def_reasoner = client
        .post(format!("{base_r}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body(
            "INSERT DATA { \
                <http://ex/teaches> <http://www.w3.org/2000/01/rdf-schema#range> <http://ex/Person> . \
                <http://ex/u> <http://ex/teaches> <http://ex/s1> . \
            }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_def_reasoner.status(), 204);
    assert_eq!(
        st_r.aux_cache_extra_counts().0,
        0,
        "default-graph atomic update under reasoner must suppress baseline publish AND invalidate existing Shacl entry"
    );

    // Step C: subsequent default-graph atomic check must NOT use stale pre-reasoning baseline;
    //         it must scan real post-RDFS default graph and reject `s1 a Person` (missing ex:name)!
    let r_post_rdfs_check = client
        .post(format!("{base_r}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .header("X-Rena-Transaction", "atomic")
        .header("X-Rena-Shapes-Graph", "http://ex/shapes")
        .body("INSERT DATA { <http://ex/unrelated> <http://ex/p> \"ok\" . }")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_post_rdfs_check.status(),
        422,
        "post-RDFS derived <ex:s1 a ex:Person> without name must be caught on next atomic check"
    );
}
