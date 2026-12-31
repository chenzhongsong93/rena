//! Issue `#200`（`RENA-DATASET-I200-01` / `T-08`）Phase 1 TDD 测试：
//! 验证 `AppState::resolve_stats_versioned_for` 对 `< 256`、`256..=10_000` 命名图稳态微增、
//! `> ±20%` 突发增删与并发读写的精确节流/穿透与无嵌套锁序。

use axum::http::StatusCode;
use rena_fuseki::routes::router as build_app_router;
use rena_fuseki::state::AppState;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

fn iri(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri_term(s: &str) -> Term {
    Term::NamedNode(iri(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn spawn_server(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

fn seed_named_triples<D: Dataset>(ds: &D, g: &str, count: usize, tag: &str) {
    let g_nn = iri(g);
    let mut tx = ds.begin_write().unwrap();
    for i in 0..count {
        tx.insert(&Quad {
            g: Some(g_nn.clone()),
            s: iri_term(&format!("urn:tq:{tag}:{i}")),
            p: iri(&format!("urn:tq:p:{}", i % 12)),
            o: lit(&format!("v-{tag}-{i}")),
        })
        .unwrap();
    }
    tx.commit().unwrap();
}

async fn post_update(client: &reqwest::Client, base: &str, ds: &str, sparql_update: &str) {
    let r = client
        .post(format!("{base}/dataset/{ds}/update"))
        .header("Content-Type", "application/sparql-update")
        .body(sparql_update.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
}

async fn run_count_query(client: &reqwest::Client, base: &str, ds: &str, g: &str) -> usize {
    let q = format!("SELECT (COUNT(*) AS ?c) WHERE {{ GRAPH <{g}> {{ ?s ?p ?o }} }}");
    let r = client
        .get(format!(
            "{base}/dataset/{ds}/query?query={}",
            url_encode(&q)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    body["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

fn make_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn verify_throttle_lifecycle<D>(ds_small: D, ds_mid: D)
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let client = make_client();
    let mut map = HashMap::new();
    map.insert("small".to_string(), ds_small);
    map.insert("mid".to_string(), ds_mid);
    let state = AppState::new(map, Vec::new());
    let base = spawn_server(build_app_router(state.clone())).await;

    // 1) 极小图 (< 256，包含 0 -> 1)：每次写入必须立即刷新 stats（绝不返回 stale 旧统计）
    let small_g = "urn:tq:small:data";
    let stats_0 = state.resolve_stats("small");
    assert_eq!(stats_0.total_triples(), 0);
    post_update(
        &client,
        &base,
        "small",
        &format!("INSERT DATA {{ GRAPH <{small_g}> {{ <urn:s:0> <urn:p:0> \"v0\" }} }}"),
    )
    .await;
    let (rebuilds_before_1, _) = state.stats_and_plan_counters();
    let stats_1 = state.resolve_stats("small");
    let (rebuilds_after_1, _) = state.stats_and_plan_counters();
    assert!(
        !Arc::ptr_eq(&stats_0, &stats_1),
        "<256 (0->1) must rebuild stats"
    );
    assert_eq!(rebuilds_after_1, rebuilds_before_1 + 1);

    // 再写 5 条（仍然 < 256），每次单写后 resolve 都要立即刷新
    for k in 1..=5 {
        let (r0, _) = state.stats_and_plan_counters();
        post_update(
            &client,
            &base,
            "small",
            &format!("INSERT DATA {{ GRAPH <{small_g}> {{ <urn:s:{k}> <urn:p:0> \"v{k}\" }} }}"),
        )
        .await;
        let _ = state.resolve_stats("small");
        let (r1, _) = state.stats_and_plan_counters();
        assert_eq!(r1, r0 + 1, "<256 incremental write #{k} must rebuild");
    }

    // 2) 中小命名图 (956 triples ∈ [256, 10_000]，类似典型 10 章叙事库，默认图 len == 0)：
    // 预热后 12 次微增写入（总增 < 20%）必须节流复用 stats_cache，plan_cache 与 stats_rebuilds 零抖动，且查询立即可见
    let mid_g = "urn:tq:proj10:data";
    let cnt0 = run_count_query(&client, &base, "mid", mid_g).await;
    assert_eq!(cnt0, 956);
    let (rebuilds_warm, recompiles_warm) = state.stats_and_plan_counters();

    for k in 0..12 {
        post_update(
            &client,
            &base,
            "mid",
            &format!(
                "INSERT DATA {{ GRAPH <{mid_g}> {{ <urn:inc:{k}> <urn:tq:p:0> \"i-{k}\" }} }}"
            ),
        )
        .await;
        let seen = run_count_query(&client, &base, "mid", mid_g).await;
        assert_eq!(
            seen,
            956 + k + 1,
            "MVCC read must immediately see committed triple"
        );
    }
    let (rebuilds_after_inc, recompiles_after_inc) = state.stats_and_plan_counters();
    assert_eq!(
        rebuilds_after_inc, rebuilds_warm,
        "256..10_000 named-graph incremental writes must throttle stats_rebuilds"
    );
    assert_eq!(
        recompiles_after_inc, recompiles_warm,
        "256..10_000 named-graph incremental writes must keep plan_cache warm"
    );

    // 3) 突发 > +20% 写入：一次性插入 250 条（> 20% * 956）必须立即穿透重建（绝不滞留 stale）
    let mut bulk = String::from(&format!("INSERT DATA {{ GRAPH <{mid_g}> {{ "));
    for k in 0..250 {
        bulk.push_str(&format!("<urn:bulk:{k}> <urn:tq:p:1> \"b-{k}\" . "));
    }
    bulk.push_str("} }");
    post_update(&client, &base, "mid", &bulk).await;

    let (rebuilds_before_jump, _) = state.stats_and_plan_counters();
    let stats_after_jump = state.resolve_stats("mid");
    let (rebuilds_after_jump, _) = state.stats_and_plan_counters();
    assert_eq!(
        rebuilds_after_jump,
        rebuilds_before_jump + 1,
        ">20% bulk insert drift must immediately invalidate and rebuild stats (must NOT return stale)"
    );
    assert!(stats_after_jump.total_triples() >= 956 + 12 + 250);

    // 4) 突发 > -20% 删除：整图删除后 count_all_triples() == 0 -> abs_diff * 5 > cached -> 必须穿透重建
    post_update(&client, &base, "mid", &format!("CLEAR GRAPH <{mid_g}>")).await;
    let (rebuilds_before_clear, _) = state.stats_and_plan_counters();
    let stats_after_clear = state.resolve_stats("mid");
    let (rebuilds_after_clear, _) = state.stats_and_plan_counters();
    assert_eq!(
        rebuilds_after_clear,
        rebuilds_before_clear + 1,
        ">20% bulk clear drift must immediately invalidate and rebuild stats"
    );
    assert_eq!(stats_after_clear.total_triples(), 0);
}

#[tokio::test]
async fn int_issue200_adaptive_stats_throttle_disk_and_memory() {
    // DiskDataset（冷热分层 / 原生 named_ix）
    let d_small = tempfile::tempdir().unwrap();
    let d_mid = tempfile::tempdir().unwrap();
    let disk_small = DiskDataset::open(d_small.path(), 2001).unwrap();
    let disk_mid = DiskDataset::open(d_mid.path(), 2002).unwrap();
    seed_named_triples(&disk_mid, "urn:tq:proj10:data", 956, "d");
    verify_throttle_lifecycle(disk_small, disk_mid).await;

    // MemoryDataset
    let mem_small = MemoryDataset::new(2003);
    let mem_mid = MemoryDataset::new(2004);
    seed_named_triples(&mem_mid, "urn:tq:proj10:data", 956, "m");
    verify_throttle_lifecycle(mem_small, mem_mid).await;
}

#[tokio::test]
async fn int_issue200_stats_resolve_concurrent_lock_safety() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 2005).unwrap();
    seed_named_triples(&ds, "urn:tq:proj10:data", 512, "c");
    let mut map = HashMap::new();
    map.insert("ds".to_string(), ds);
    let state = AppState::new(map, Vec::new());
    let base = spawn_server(build_app_router(state.clone())).await;

    let mut handles = Vec::new();
    for tid in 0..4usize {
        let st = state.clone();
        let b = base.clone();
        handles.push(tokio::spawn(async move {
            let client = make_client();
            for step in 0..10 {
                if tid == 0 {
                    post_update(
                        &client,
                        &b,
                        "ds",
                        &format!("INSERT DATA {{ GRAPH <urn:tq:proj10:data> {{ <urn:conc:{step}> <urn:tq:p:0> \"x\" }} }}"),
                    )
                    .await;
                }
                let st2 = st.clone();
                let total = tokio::task::spawn_blocking(move || st2.resolve_stats("ds").total_triples())
                    .await
                    .unwrap();
                assert!(total >= 512);
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
}
