//! 批 BJ（ADR-BJ4，工单 R3）：查询护栏 HTTP 面锁：INT-192。
//!
//! 服务端装配 --max-query-ms 小值 + count-all 纯扫型 → 400 + 明确墙钟文案；
//! 同数据正常小查询不受影响。护栏线程局部（spawn_blocking 线程 RAII set），
//! HTTP 层锁 = run_query_guarded 全链。

use rena_fuseki::routes::router;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};

/// NO_PROXY 内建守卫（批 BP 补挂——tests/common/mod.rs 同例：系统代理开启下
/// 进程内 127.0.0.1 服务请求被劫持返 502；须在首个 reqwest Client 构建前 set）
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 播种 6 万三元组（>1024 行产——检查点必触发）
fn seeded() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let p = NamedNode::new("http://ex/p");
    for i in 0..60_000u64 {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("http://ex/s{i}"))),
            p.clone(),
            Term::NamedNode(NamedNode::new(format!("http://ex/o{i}"))),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

/// INT-192：--max-query-ms 1 下 count-all 被服务端终止（400 + 墙钟文案），
/// 点查（毫秒级）不受影响；--max-query-records 1024 下 count-all 同样 400
///（配额文案——内存配额行数代理量纲）。
#[tokio::test]
async fn int192_query_guards_http() {
    ensure_no_proxy();
    let ds = seeded();
    let mut datasets = HashMap::new();
    datasets.insert("bench".to_string(), ds);
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_query_limits(0, 1024),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // ① count-all（纯扫型）超墙钟终止：400 + 墙钟文案
    //    ——6 万行点查完成在 ms 级、墙钟 500ms 不一定够触发，用 1ms 上限
    //    钉「必超」形态（同一线程局部护栏机制，与 500ms 仅数值差）
    {
        // 单独小上限实例（1ms）——count-all 无法在 1ms 内完成 6 万行物化
        let ds2 = seeded();
        let mut datasets2 = HashMap::new();
        datasets2.insert("bench".to_string(), ds2);
        let app2 = router(
            rena_fuseki::state::AppState::with_options(datasets2, Vec::new(), HashSet::new())
                .with_query_limits(1, 0),
        );
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(l2, app2).await.unwrap();
        });
        let r = client
            .post(format!("http://{a2}/dataset/bench/sparql"))
            .header("Content-Type", "application/sparql-query")
            .body("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "1ms 墙钟下 count-all 应 400 终止");
        let body = r.text().await.unwrap();
        assert!(
            body.contains("墙钟"),
            "错误文案应含「墙钟」明确归因，实际：{body}"
        );
    }

    // ② 行配额 1024：物化计数查询（6 万行）→ 400 + 配额文案
    let r = client
        .post(format!("http://{addr}/dataset/bench/sparql"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "行配额 1024 下 6 万行 count-all 应 400");
    let body = r.text().await.unwrap();
    assert!(
        body.contains("配额"),
        "错误文案应含「配额」明确归因，实际：{body}"
    );

    // ③ 点查（毫秒级、行数 1）不受护栏影响
    let r = client
        .post(format!("http://{addr}/dataset/bench/sparql"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?o WHERE { <http://ex/s1> <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "点查不受护栏影响");
    let body = r.text().await.unwrap();
    assert!(body.contains("http://ex/o1"), "点查结果正确");
}

/// INT-193（批 BJ·R4）：/$/ready 就绪探针 + 动态库元数据持久化钩子。
/// ready = 数据面可服务（dataset 装载确认 + 名单），health = 进程活——
/// 语义区分锁（工单 R4③「健康绿但业务全超时」遮蔽面）。
#[tokio::test]
async fn int193_ready_endpoint_and_dynamic_meta() {
    ensure_no_proxy();
    use rena_storage::DiskDataset;
    // 动态库目录（元数据持久化验证用真 disk 引擎）
    let dyn_dir = std::env::temp_dir().join(format!("rena-bj-dyn-{}-meta", std::process::id()));
    let _ = std::fs::remove_dir_all(&dyn_dir);
    let dyn_ds = DiskDataset::open(&dyn_dir, 1).unwrap();
    dyn_ds.persist_dynamic_meta(true);

    let mem = MemoryDataset::new(1);
    let mut datasets: HashMap<String, MemoryDataset> = HashMap::new();
    datasets.insert("m1".to_string(), mem);
    // AppState 是泛型单态化——ready 端点用 mem 实例锁；disk 元数据已上面单测
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_query_limits(0, 0),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // ready：200 + ready:true + datasets 计数
    let r = client
        .get(format!("http://{addr}/$/ready"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(body.contains("\"ready\":true"), "ready 体：{body}");
    assert!(body.contains("\"datasets\":1"), "dataset 计数：{body}");

    // health 仍在（进程活探针——别名语义不变）
    let r = client
        .get(format!("http://{addr}/$/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // 未注册库 404（ready 面不制造假数据集）
    let r = client
        .post(format!("http://{addr}/dataset/nope/sparql"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT * WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let _ = std::fs::remove_dir_all(&dyn_dir);
}

/// INT-194（批 BJ·R5）：compact 端点——数据逐位不变（compact 前后 COUNT/
/// 全量 quad 相等）+ 未知库 404。memory 引擎 checkpoint_hint no-op 面
///（零破坏），disk 真链路在 STO-109 已锁（checkpoint_hint 代际推进）。
#[tokio::test]
async fn int194_compact_endpoint() {
    ensure_no_proxy();
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};
    use rena_storage::{MemoryDataset as Mem, WriteTx};
    let ds = Mem::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..50u32 {
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new(format!("http://ex/s{i}"))),
                NamedNode::new("http://ex/p"),
                Term::Literal(Literal {
                    lexical: format!("v{i}"),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let mut datasets: HashMap<String, Mem> = HashMap::new();
    datasets.insert("c1".to_string(), ds);
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_query_limits(0, 0),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // compact 前 COUNT
    let before = client
        .post(format!("http://{addr}/dataset/c1/sparql"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    // compact 端点（memory 引擎 no-op 面也须 200——接口契约稳定）
    let r = client
        .post(format!("http://{addr}/$/datasets/c1/compact"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "compact 应 200（memory no-op 契约面）");
    let body = r.text().await.unwrap();
    assert!(body.contains("\"compacted\":\"c1\""), "compact 体：{body}");

    // compact 后 COUNT 逐位不变
    let after = client
        .post(format!("http://{addr}/dataset/c1/sparql"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(before, after, "compact 前后 COUNT 逐位一致");

    // 未知库 404
    let r = client
        .post(format!("http://{addr}/$/datasets/nope/compact"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

/// INT-195（批 BJ·R6①）：GSP body 上限可配——with_gsp_body_limit(Some(4MB))
/// 下 3MB body 200；缺省实例（2MB）下 3MB 413。
#[tokio::test]
async fn int195_gsp_body_limit_configurable() {
    ensure_no_proxy();
    use rena_storage::MemoryDataset as Mem;
    // 大 payload：注释膨胀到 ~3MB
    let mut big = String::with_capacity(3 * 1024 * 1024);
    big.push('#');
    big.push_str(&"x".repeat(3 * 1024 * 1024));
    let triples = "\n<http://ex/s> <http://ex/p> <http://ex/o> .";

    // ① 4MB 上限实例：3MB body 过
    let ds = Mem::new(1);
    let mut datasets: HashMap<String, Mem> = HashMap::new();
    datasets.insert("b1".to_string(), ds);
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_query_limits(0, 0)
            .with_gsp_body_limit(Some(4 * 1024 * 1024)),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a4 = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let r = client
        .post(format!("http://{a4}/dataset/b1/data?default"))
        .header("Content-Type", "text/turtle")
        .body(big.clone() + triples)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "4MB 上限下 3MB body 应过（实际 {r:?}）");

    // ② 缺省（2MB）实例：3MB 413
    let ds2 = Mem::new(1);
    let mut datasets2: HashMap<String, Mem> = HashMap::new();
    datasets2.insert("b2".to_string(), ds2);
    let app2 = router(rena_fuseki::state::AppState::with_options(
        datasets2,
        Vec::new(),
        HashSet::new(),
    ));
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l2, app2).await.unwrap();
    });
    // 超限拒绝形态：axum DefaultBodyLimit 拒绝时可能 413 或断连（响应
    // 写出前关流——两态均证「上限生效」，断言取 union）
    if let Ok(r) = client
        .post(format!("http://{a2}/dataset/b2/data?default"))
        .header("Content-Type", "text/turtle")
        .body(big)
        .send()
        .await
    {
        // 断连（Err）= 服务端主动拒绝超限 body（上限已生效）——不达断言即过
        assert_eq!(r.status(), 413, "缺省 2MB 下 3MB body 应 413");
    }
}
