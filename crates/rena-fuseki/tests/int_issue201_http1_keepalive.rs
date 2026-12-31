//! `#201`（`RENA-DATASET-I201-01`）HTTP/1.1 Keep-Alive 连续复用与 `LeasedPayload` (`Bytes::from_owner`) 租约回归测试。
//!
//! 覆盖：
//! - 对齐典型 HTTP/1.1 长连接客户端配置（`http1_only().no_gzip().no_deflate().no_brotli().no_proxy()`）连续执行
//!   `POST /$/datasets`、atomic `update` (`204`)、`<= 1024 B` JSON `SELECT`、`HEAD`（非零 `Content-Length`）
//!   同连接紧接 `GET`/`POST`、以及 `> 1024 B` chunked 流式 `SELECT`；
//! - `tower::ServiceExt::oneshot` 确定性验证 `finalize_full_response` 的 `LeasedPayload` 在未消费响应体前
//!   保持 `GlobalQueryMemoryPool::used_bytes() > 0`，并在读取完成或直接丢弃响应体后精确归零；
//! - 满池 `503 Service Unavailable (Retry-After: 1)` 拒绝后，同一 HTTP/1.1 Keep-Alive 客户端可恢复后续 `200 OK`。

use axum::body::{to_bytes, Body, HttpBody as _};
use axum::http::{header, Method, Request, StatusCode};
use axum::serve::ListenerExt as _;
use rena_fuseki::routes::router as build_app_router;
use rena_fuseki::state::AppState;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, DiskOptions, WriteTx};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt as _;

async fn spawn_nodelay_server(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = listener.tap_io(|tcp_stream| {
        let _ = tcp_stream.set_nodelay(true);
    });
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

fn build_http1_client() -> reqwest::Client {
    reqwest::Client::builder()
        .http1_only()
        .no_gzip()
        .no_deflate()
        .no_brotli()
        .no_proxy()
        .build()
        .unwrap()
}

async fn wait_pool_zero(
    pool: &rena_sparql::exec::guard::GlobalQueryMemoryPool,
    timeout: Duration,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pool.used_bytes() == 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool.used_bytes() == 0
}

fn make_disk_state(dir: &std::path::Path, pool_bytes: u64) -> AppState<DiskDataset> {
    let default_dir = dir.join("default_root");
    let ds = DiskDataset::open_with_options(&default_dir, 1, DiskOptions::default()).unwrap();
    let mut map = HashMap::new();
    map.insert("default".to_string(), ds);
    let data_root = dir.to_path_buf();
    let factory = Arc::new(
        move |db_type: &str, name: &str| -> Result<DiskDataset, String> {
            if db_type != "rena-disk" {
                return Err(format!("unexpected dbType: {db_type}"));
            }
            DiskDataset::open_with_options(&data_root.join(name), 1, DiskOptions::default())
                .map_err(|e| format!("open dynamic disk dataset `{name}` failed: {e}"))
        },
    );
    AppState::with_admin(map, Vec::new(), HashSet::new(), Some(factory), false, None)
        .with_global_query_memory_bytes(pool_bytes)
}

#[tokio::test]
async fn int_issue201_http1_keepalive_sequential_reuse_and_head_framing() {
    let tmp = tempfile::tempdir().unwrap();
    let state = make_disk_state(tmp.path(), 64 * 1024 * 1024);
    let pool = Arc::clone(state.global_query_memory_pool());
    let base = spawn_nodelay_server(build_app_router(state)).await;
    let client = build_http1_client();

    for i in 0..20usize {
        let db_name = format!("dyn-k-{i:02}");
        let r_create = client
            .post(format!(
                "{base}/dataset/$/datasets?dbName={db_name}&dbType=rena-disk"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r_create.status(),
            reqwest::StatusCode::OK,
            "round {i} create"
        );

        let r_upd_small = client
            .post(format!("{base}/dataset/{db_name}/update"))
            .header("Content-Type", "application/sparql-update")
            .body(format!(
                "INSERT DATA {{ <urn:k:{i}:s> <urn:k:p> \"small-val-{i}\" . }}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r_upd_small.status(),
            reqwest::StatusCode::NO_CONTENT,
            "round {i} small atomic update"
        );

        let small_q = format!("SELECT ?o WHERE {{ <urn:k:{i}:s> <urn:k:p> ?o }}");
        let r_small = client
            .post(format!("{base}/dataset/{db_name}/sparql"))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", "application/sparql-results+json")
            .body(small_q.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r_small.status(), reqwest::StatusCode::OK);
        let cl = r_small
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok());
        assert!(
            matches!(cl, Some(n) if n > 0 && n <= 1024),
            "round {i} small SELECT should set explicit Content-Length <= 1024, got {cl:?}"
        );
        assert!(
            r_small
                .headers()
                .get(reqwest::header::TRANSFER_ENCODING)
                .is_none(),
            "round {i} small SELECT should use Full single-write without chunked transfer encoding"
        );
        let small_body = r_small.bytes().await.unwrap();
        assert_eq!(small_body.len(), cl.unwrap());
        let parsed: serde_json::Value = serde_json::from_slice(&small_body).unwrap();
        assert_eq!(
            parsed["results"]["bindings"][0]["o"]["value"],
            format!("small-val-{i}")
        );

        // HEAD（非零 Content-Length）紧接 GET / POST 同连接复用，严禁帧损坏或挂死
        let encoded_q = small_q
            .replace(' ', "%20")
            .replace('<', "%3C")
            .replace('>', "%3E");
        let r_head = client
            .request(
                reqwest::Method::HEAD,
                format!("{base}/dataset/{db_name}/sparql?query={encoded_q}"),
            )
            .header("Accept", "application/sparql-results+json")
            .send()
            .await
            .unwrap();
        assert_eq!(r_head.status(), reqwest::StatusCode::OK);
        let head_cl = r_head
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok());
        assert_eq!(
            head_cl, cl,
            "HEAD must preserve exact non-zero Content-Length of Full response"
        );
        assert!(r_head.bytes().await.unwrap().is_empty());

        let r_after_head = client
            .get(format!("{base}/dataset/{db_name}/sparql?query={encoded_q}"))
            .header("Accept", "application/sparql-results+json")
            .send()
            .await
            .unwrap();
        assert_eq!(r_after_head.status(), reqwest::StatusCode::OK);
        let after_json: serde_json::Value = r_after_head.json().await.unwrap();
        assert_eq!(
            after_json["results"]["bindings"][0]["o"]["value"],
            format!("small-val-{i}")
        );

        // 大结果集 > 1024 B 走 chunked 流式响应，随后同客户端下轮继续新建库复用连接
        let mut batch = String::from("INSERT DATA {\n");
        let pad = "keepalive-chunked-".repeat(3);
        for j in 0..32usize {
            batch.push_str(&format!(
                "  <urn:big:{i}:{j}> <urn:k:big> \"{pad}{i}-{j}\" .\n"
            ));
        }
        batch.push('}');
        let r_upd_big = client
            .post(format!("{base}/dataset/{db_name}/update"))
            .header("Content-Type", "application/sparql-update")
            .body(batch)
            .send()
            .await
            .unwrap();
        assert_eq!(r_upd_big.status(), reqwest::StatusCode::NO_CONTENT);

        let r_big = client
            .post(format!("{base}/dataset/{db_name}/sparql"))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", "application/sparql-results+json")
            .body("SELECT ?s ?o WHERE { ?s <urn:k:big> ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(r_big.status(), reqwest::StatusCode::OK);
        let big_bytes = r_big.bytes().await.unwrap();
        assert!(big_bytes.len() > 1024, "expected >1024 B streamed JSON");
        let big_json: serde_json::Value = serde_json::from_slice(&big_bytes).unwrap();
        assert_eq!(
            big_json["results"]["bindings"].as_array().unwrap().len(),
            32
        );
    }

    assert!(
        wait_pool_zero(&pool, Duration::from_secs(2)).await,
        "global query memory pool must drain to 0 after HTTP/1.1 Keep-Alive sequence (used={})",
        pool.used_bytes()
    );
}

#[tokio::test]
async fn int_issue201_leased_payload_oneshot_retains_memory_until_body_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let state = make_disk_state(tmp.path(), 16 * 1024 * 1024);
    {
        let ds_map = state.datasets.read().unwrap();
        let ds = ds_map.get("default").unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("urn:lease:s1")),
            NamedNode::new("urn:lease:p"),
            Term::Literal(Literal {
                lexical: "lease-value".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let pool = Arc::clone(state.global_query_memory_pool());
    let app = build_app_router(state);

    let make_req = || {
        Request::builder()
            .method(Method::POST)
            .uri("/dataset/default/sparql")
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .header(header::ACCEPT, "application/sparql-results+json")
            .body(Body::from(
                "SELECT ?o WHERE { <urn:lease:s1> <urn:lease:p> ?o }",
            ))
            .unwrap()
    };

    // 1. 读取消费完成：读前 used_bytes() > 0 且带准确非零 Content-Length；消费后精准归零
    let resp1 = app.clone().oneshot(make_req()).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let cl1 = resp1
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    assert!(
        cl1 > 0 && cl1 <= 1024,
        "expected small Full Content-Length, got {cl1}"
    );
    assert_eq!(
        resp1.body().size_hint().exact(),
        Some(cl1 as u64),
        "LeasedPayload via Bytes::from_owner must expose exact Body SizeHint for single-writev"
    );
    assert!(
        pool.used_bytes() > 0,
        "LeasedPayload must retain QueryMemoryLease until body bytes are consumed"
    );
    let bytes1 = to_bytes(resp1.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes1.len(), cl1);
    let v1: serde_json::Value = serde_json::from_slice(&bytes1).unwrap();
    assert_eq!(v1["results"]["bindings"][0]["o"]["value"], "lease-value");
    // Bytes::from_owner 为零拷贝所有权托管，bytes1 仍持有底层缓冲，drop(bytes1) 后必须立刻精确归零
    drop(bytes1);
    assert_eq!(
        pool.used_bytes(),
        0,
        "pool must return to 0 immediately after dropping LeasedPayload bytes"
    );

    // 2. 直接 Drop 响应体（模拟连接中途销毁）：Drop 前 > 0，Drop 后精确归零
    let resp2 = app.oneshot(make_req()).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert!(pool.used_bytes() > 0, "unconsumed resp2 must retain lease");
    drop(resp2);
    assert_eq!(
        pool.used_bytes(),
        0,
        "pool must return to 0 immediately upon dropping unconsumed LeasedPayload response"
    );
}

#[tokio::test]
async fn int_issue201_global_pool_503_fail_closed_preserves_keepalive_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    // 64 KiB 池容量仅容 1 份租约
    let state = make_disk_state(tmp.path(), 64 * 1024);
    let pool = Arc::clone(state.global_query_memory_pool());
    let base = spawn_nodelay_server(build_app_router(state)).await;
    let client = build_http1_client();

    let held = pool.try_acquire_lease().unwrap().unwrap();
    let r_503 = client
        .post(format!("{base}/dataset/default/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_503.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        r_503
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let _ = r_503.bytes().await.unwrap();

    drop(held);
    assert_eq!(pool.used_bytes(), 0);

    // 同一 HTTP/1.1 Keep-Alive 客户端在租约释放后应无缝恢复 200 OK
    let r_ok = client
        .post(format!("{base}/dataset/default/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("ASK { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = r_ok.json().await.unwrap();
    assert_eq!(body["boolean"], false);
    assert!(wait_pool_zero(&pool, Duration::from_secs(2)).await);
}
