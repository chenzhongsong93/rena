//! 批 AK（向量·其三：fuseki 跨查询 HNSW 索引缓存，ADR-AK3）集成锁：
//! INT-141~142。
//!
//! - **INT-141** 跨查询复用：同查询二次执行命中缓存——可观测锚 = 手工
//!   把缓存条目换成「同世代锚点索引」（只含 1 个远点 decoy），二次查询
//!   响应必须返回 decoy（证明消费的是缓存索引而非重建）；
//! - **INT-142** 写后失效重建（惰性世代对齐）：/update INSERT DATA 新增
//!   embedding（计数世代漂移）→ 下次查询重建（decoy/top 序翻正 + 缓存
//!   世代 = 新计数）。
//!
//! 运行前置（Windows 系统代理）：`NO_PROXY=127.0.0.1,localhost`（本文件
//! spawn 内已设）。

use rena_fuseki::routes::router;
use rena_fuseki::state::AppState;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::hnsw::{HnswIndex, HnswParams, SplitMix64, RENA_EMBEDDING};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Once;

static ONCE: Once = Once::new();

fn ensure_no_proxy() {
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

const DS: &str = "ak";

/// 播种：N 点 dim=2 embedding（固定种子确定性）
fn seed(n: usize) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut rng = SplitMix64::new(0x0141);
    let mut tx = ds.begin_write().unwrap();
    for i in 0..n {
        let v: Vec<String> = (0..2)
            .map(|_| {
                let f = rng.next_u64() as f64 / u64::MAX as f64 * 2.0 - 1.0;
                format!("{f:?}")
            })
            .collect();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("urn:ak:n{i}"))),
            NamedNode::new(RENA_EMBEDDING),
            Term::Literal(Literal {
                lexical: v.join(","),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

/// 装配：手工建 AppState（持克隆观测 hnsw_cache）+ router
fn app(n: usize) -> (AppState<MemoryDataset>, axum::Router) {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), seed(n));
    let st = AppState::new(datasets, Vec::new());
    (st.clone(), router(st))
}

async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

const QUERY: &str =
    "PREFIX fn: <https://rena.dev/fn#> SELECT ?node WHERE { ?node fn:knn_ann \"0.9,0.9|3\" }";

/// 执行 knn_ann 查询 → 依序取 ?node 值（top-k 升序行序保持）
async fn query_nodes(base: &str) -> Vec<String> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("Content-Type", "application/sparql-query")
        .body(QUERY.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    body["results"]["bindings"]
        .as_array()
        .expect("bindings 数组")
        .iter()
        .map(|b| b["node"]["value"].as_str().unwrap_or_default().to_string())
        .collect()
}

// 覆盖:测试设计批 AK 段 INT-141（跨查询复用：二次执行命中缓存——decoy
// 换锚可观测：同世代手工替换缓存条目 → 二次查询返回 decoy 内容）
#[tokio::test]
async fn int141_cross_query_cache_hit() {
    let (st, app) = app(30);
    let base = spawn(app).await;

    // 首查：缓存建图入槽（世代 = 30）
    let first = query_nodes(&base).await;
    assert_eq!(first.len(), 3, "top-3");
    let key = AppState::<MemoryDataset>::hnsw_cache_key(
        DS,
        &rena_sparql::algebra::GraphName::Default,
        rena_storage::hnsw::RENA_EMBEDDING,
        2,
    );
    {
        let cache = st.hnsw_cache.lock().unwrap();
        let idx = cache.get(&key).expect("首查后缓存条目在槽");
        assert_eq!(idx.generation(), 30, "世代 = embedding 计数");
        assert_eq!(idx.len(), 30);
    }

    // 换锚：同世代 decoy 索引（只含 1 个远点）替换缓存条目
    let mut decoy: HnswIndex<Term> = HnswIndex::new(HnswParams::default());
    decoy.insert(
        vec![9.9, 9.9],
        Term::NamedNode(NamedNode::new("urn:ak:decoy")),
    );
    decoy.set_generation(30);
    st.hnsw_cache
        .lock()
        .unwrap()
        .insert(key.clone(), Arc::new(decoy));

    // 二查：若命中缓存 → 返回 decoy 单行；若重建 → 返回真数据 3 行
    //（黑盒观测：不依赖计数器探针/耗时弱化断言）
    let second = query_nodes(&base).await;
    assert_eq!(
        second,
        vec!["urn:ak:decoy".to_string()],
        "二次执行消费缓存索引（decoy 锚）——跨查询复用成立"
    );
    // 三查：仍命中（换锚后未再重建）
    assert_eq!(query_nodes(&base).await, vec!["urn:ak:decoy".to_string()]);
}

// 覆盖:测试设计批 AK 段 INT-142（写后失效重建——惰性世代对齐：/update
// INSERT DATA 新增 embedding → 计数世代漂移 → 下次查询重建翻正 + 缓存
// 世代回填新计数）
#[tokio::test]
async fn int142_write_invalidates_and_rebuilds() {
    let (st, app) = app(20);
    let base = spawn(app).await;

    // 首查：缓存世代 = 20
    let first = query_nodes(&base).await;
    assert_eq!(first.len(), 3);
    let key = AppState::<MemoryDataset>::hnsw_cache_key(
        DS,
        &rena_sparql::algebra::GraphName::Default,
        rena_storage::hnsw::RENA_EMBEDDING,
        2,
    );
    assert_eq!(st.hnsw_cache.lock().unwrap()[&key].generation(), 20);

    // 换锚（同 INT-141 手法）证明缓存生效，随后写入观察失效
    let mut decoy: HnswIndex<Term> = HnswIndex::new(HnswParams::default());
    decoy.insert(
        vec![9.9, 9.9],
        Term::NamedNode(NamedNode::new("urn:ak:decoy")),
    );
    decoy.set_generation(20);
    st.hnsw_cache
        .lock()
        .unwrap()
        .insert(key.clone(), Arc::new(decoy));
    assert_eq!(query_nodes(&base).await, vec!["urn:ak:decoy".to_string()]);

    // 写路径：/update INSERT DATA 新 embedding（查询点正上方 → 距离 0 恒 top-1）
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!(
            "INSERT DATA {{ <urn:ak:new> <{RENA_EMBEDDING}> \"0.9,0.9\" }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "INSERT DATA 成功 204");

    // 写后查询：世代 20 → 21 漂移 → 惰性重建（decoy 翻正、new 恒 top-1）
    let after = query_nodes(&base).await;
    assert_eq!(
        after.first().map(String::as_str),
        Some("urn:ak:new"),
        "世代漂移触发重建：新增点（查询点正上方）恒 top-1"
    );
    assert_eq!(after.len(), 3, "重建后 top-3 满额");
    assert!(
        !after.contains(&"urn:ak:decoy".to_string()),
        "decoy 缓存条目已被重建覆盖"
    );
    {
        let cache = st.hnsw_cache.lock().unwrap();
        assert_eq!(cache[&key].generation(), 21, "缓存世代回填新计数");
        assert_eq!(cache[&key].len(), 21, "重建索引含新点");
    }
}

#[tokio::test]
async fn int_137_hnsw_inplace_overwrite_no_stale_read_and_incremental_reuse() {
    use rena_storage::DiskDataset;

    let tmp = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(tmp.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..20usize {
            let lex = if i == 0 {
                "0.9,0.9".to_string()
            } else {
                format!(
                    "{:.3},{:.3}",
                    -0.9 + (i as f64) * 0.02,
                    -0.9 + (i as f64) * 0.01
                )
            };
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("urn:ak:d{i}"))),
                NamedNode::new(RENA_EMBEDDING),
                Term::Literal(Literal {
                    lexical: lex,
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::new(datasets, Vec::new());
    let base = spawn(router(st.clone())).await;
    let key = AppState::<DiskDataset>::hnsw_cache_key(
        DS,
        &rena_sparql::algebra::GraphName::Default,
        RENA_EMBEDDING,
        2,
    );

    // 1. Cold query populates cache with 20 points.
    let first = query_nodes(&base).await;
    assert_eq!(first.first().map(String::as_str), Some("urn:ak:d0"));
    let arc1 = Arc::clone(&st.hnsw_cache.lock().unwrap()[&key]);
    assert_eq!(arc1.live_len(), 20);
    assert_eq!(arc1.deleted_len(), 0);

    // 2. Unrelated non-embedding write bumps snapshot txid, but Arc must be reused unchanged!
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <urn:ak:meta> <urn:ak:label> \"unrelated\" }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    let after_unrelated = query_nodes(&base).await;
    assert_eq!(after_unrelated, first);
    let arc2 = Arc::clone(&st.hnsw_cache.lock().unwrap()[&key]);
    assert!(
        Arc::ptr_eq(&arc1, &arc2),
        "unrelated write must reuse exact HNSW Arc without rebuilding"
    );

    // 3. In-place overwrite of urn:ak:d0 keeps count == 20, yet moves d0 far away and d1 near (0.9,0.9).
    // Incremental update applies (changed=4 < 20/2, tombstone_ratio=2/22 <= 25%) with zero stale read!
    let resp = client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!(
            "DELETE DATA {{ <urn:ak:d0> <{RENA_EMBEDDING}> \"0.9,0.9\" . \
                           <urn:ak:d1> <{RENA_EMBEDDING}> \"-0.880,-0.890\" }} ; \
             INSERT DATA {{ <urn:ak:d0> <{RENA_EMBEDDING}> \"-1.0,-1.0\" . \
                           <urn:ak:d1> <{RENA_EMBEDDING}> \"0.9,0.9\" }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    let after_overwrite = query_nodes(&base).await;
    assert_eq!(
        after_overwrite.first().map(String::as_str),
        Some("urn:ak:d1"),
        "in-place overwrite must reflect new embedding immediately (zero stale read)"
    );
    assert!(
        !after_overwrite.contains(&"urn:ak:d0".to_string()),
        "old d0 position must not remain in top-3"
    );
    let arc3 = Arc::clone(&st.hnsw_cache.lock().unwrap()[&key]);
    assert!(!Arc::ptr_eq(&arc2, &arc3));
    assert_eq!(arc3.generation(), 20);
    assert_eq!(
        arc3.deleted_len(),
        2,
        "incremental path soft-deletes old slots"
    );
    assert_eq!(arc3.len(), 22, "incremental path appends updated slots");
    assert_eq!(arc3.live_len(), 20);

    // 4. Exceed >25% tombstones -> triggers full rebuild resetting deleted_len to 0.
    let mut dels = String::from("DELETE DATA { ");
    for i in 2..10usize {
        let lex = format!(
            "{:.3},{:.3}",
            -0.9 + (i as f64) * 0.02,
            -0.9 + (i as f64) * 0.01
        );
        dels.push_str(&format!("<urn:ak:d{i}> <{RENA_EMBEDDING}> \"{lex}\" . "));
    }
    dels.push('}');
    let resp = client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("Content-Type", "application/sparql-update")
        .body(dels)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    let _ = query_nodes(&base).await;
    let arc4 = Arc::clone(&st.hnsw_cache.lock().unwrap()[&key]);
    assert_eq!(
        arc4.deleted_len(),
        0,
        ">25% tombstones must trigger full rebuild"
    );
    assert_eq!(arc4.live_len(), 12);
}

#[tokio::test]
async fn int_137_hnsw_lru_evicts_by_max_entries_and_max_bytes() {
    let mut datasets = HashMap::new();
    datasets.insert("d1".to_string(), seed(8));
    datasets.insert("d2".to_string(), seed(8));
    datasets.insert("d3".to_string(), seed(8));

    let st = AppState::new(datasets, Vec::new()).with_hnsw_cache_limits(2, 512 * 1024 * 1024);
    let g_def = rena_sparql::algebra::GraphName::Default;

    assert!(st.resolve_hnsw("d1", &g_def, RENA_EMBEDDING, 2).is_some());
    assert!(st.resolve_hnsw("d2", &g_def, RENA_EMBEDDING, 2).is_some());
    // Touch d1 so d2 becomes LRU.
    assert!(st.resolve_hnsw("d1", &g_def, RENA_EMBEDDING, 2).is_some());
    // Insert d3 -> evicts d2!
    assert!(st.resolve_hnsw("d3", &g_def, RENA_EMBEDDING, 2).is_some());

    let k1 = AppState::<MemoryDataset>::hnsw_cache_key("d1", &g_def, RENA_EMBEDDING, 2);
    let k2 = AppState::<MemoryDataset>::hnsw_cache_key("d2", &g_def, RENA_EMBEDDING, 2);
    let k3 = AppState::<MemoryDataset>::hnsw_cache_key("d3", &g_def, RENA_EMBEDDING, 2);
    {
        let cache = st.hnsw_cache.lock().unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&k1));
        assert!(!cache.contains_key(&k2), "d2 should be evicted as LRU");
        assert!(cache.contains_key(&k3));
    }

    // Now test byte cap: constrain bytes to 100 bytes -> only most-recent single entry stays.
    let mut datasets_b = HashMap::new();
    datasets_b.insert("b1".to_string(), seed(8));
    datasets_b.insert("b2".to_string(), seed(8));
    let st_b = AppState::new(datasets_b, Vec::new()).with_hnsw_cache_limits(64, 100);
    assert!(st_b.resolve_hnsw("b1", &g_def, RENA_EMBEDDING, 2).is_some());
    assert!(st_b.resolve_hnsw("b2", &g_def, RENA_EMBEDDING, 2).is_some());
    let kb1 = AppState::<MemoryDataset>::hnsw_cache_key("b1", &g_def, RENA_EMBEDDING, 2);
    let kb2 = AppState::<MemoryDataset>::hnsw_cache_key("b2", &g_def, RENA_EMBEDDING, 2);
    let cache_b = st_b.hnsw_cache.lock().unwrap();
    assert_eq!(cache_b.len(), 1);
    assert!(!cache_b.contains_key(&kb1));
    assert!(cache_b.contains_key(&kb2));
}

#[tokio::test]
async fn int_137_http_ppr_pipe_single_request_knn_ann_to_ppr() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (node, vec_s) in [
            ("urn:p:s0", "1.0,0.0"),
            ("urn:p:s1", "0.9,0.1"),
            ("urn:p:s2", "-1.0,0.0"),
        ] {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(node)),
                NamedNode::new(RENA_EMBEDDING),
                Term::Literal(Literal {
                    lexical: vec_s.to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        for (s, o) in [("urn:p:s0", "urn:p:target"), ("urn:p:s1", "urn:p:target")] {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(s)),
                NamedNode::new("urn:p:rel"),
                Term::NamedNode(NamedNode::new(o)),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::new(datasets, Vec::new());
    let base = spawn(router(st)).await;

    let client = reqwest::Client::new();
    let pipe_q = "PREFIX fn: <https://rena.dev/fn#> \
                  SELECT ?node ?rena_score WHERE { \
                    ?seed fn:knn_ann \"1.0,0.0|2|50\" . \
                    ?node fn:ppr \"?seed|0.5\" . \
                  }";
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("Content-Type", "application/sparql-query")
        .body(pipe_q.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let nodes: Vec<String> = body["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["node"]["value"].as_str().unwrap().to_string())
        .collect();
    assert!(nodes.contains(&"urn:p:s0".to_string()));
    assert!(nodes.contains(&"urn:p:s1".to_string()));
    assert!(nodes.contains(&"urn:p:target".to_string()));
    assert!(!nodes.contains(&"urn:p:s2".to_string()));
}
