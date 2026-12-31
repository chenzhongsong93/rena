//! DiskDataset 经 HTTP 链路（批 H T1；交接轮·之十七「fuseki AppState 泛型化，
//! 支持 DiskDataset+HTTP，解锁 INT DiskDataset HTTP 路径」；详设 §3.6.8）

use rena_fuseki::build_router;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, WriteTx};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Once;

/// NO_PROXY 进程内置一次（depth_limit_http.rs / rena e2e.rs 同例）：Windows
/// 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1 进程内
/// 服务请求被劫持返 502（批 S T5 零退化轮实测复现）；任何 reqwest Client 构建前
/// 一次性写入，edition=2021 下 set_var 为安全 fn，写入值恒定无并发竞争。
fn ensure_no_proxy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 编译期锁：DiskDataset 必须 Send+Sync（axum handler 共享前提；auto trait 推导，
/// 若失败如实上报——不得 unsafe impl 强标，军规 E）
fn assert_send_sync<T: Send + Sync>() {}
#[test]
fn disk_dataset_is_send_sync() {
    assert_send_sync::<DiskDataset>();
}

/// 写入一条三元组后 drop 实例（I-1：落盘→重开全链路的「落盘」半程）
fn seed_disk(dir: &std::path::Path) {
    let ds = DiskDataset::open(dir, 1).expect("open disk dataset");
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("http://ex/s")),
        NamedNode::new("http://ex/p"),
        Term::NamedNode(NamedNode::new("http://ex/o")),
    ))
    .unwrap();
    tx.commit().unwrap();
    // ds 随函数返回 drop——后续必须重开才能读到数据
}

/// 起 127.0.0.1:0 服务，返回 (addr, server task)；调用方负责 abort（M-4：先停
/// server 释放文件句柄，再让 TempDir 清理，Windows 句柄时序）
async fn spawn_server(app: axum::Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, server)
}

// 覆盖:交接轮·之十七 批 H 任务面⑤（DiskDataset 经 HTTP：query 端点读落盘数据 200 且内容正确）
#[tokio::test]
async fn disk_dataset_query_over_http() {
    // M-4：TempDir Drop 兜底清理（原手卷 remove_dir_all 在 %TEMP% 残留目录）
    let dir = tempfile::tempdir().unwrap();
    seed_disk(dir.path());
    // I-1：seed 实例已 drop，重开再入路由——捕获「重开后数据丢失」类缺陷
    let reopened = DiskDataset::open(dir.path(), 1).expect("reopen disk dataset");
    let mut datasets = HashMap::new();
    datasets.insert("disk".to_string(), reopened);
    let (addr, server) = spawn_server(build_router(datasets)).await;
    ensure_no_proxy();
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/dataset/disk/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    // M-6：行数 + s/o 值精确断言
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["s"]["value"], "http://ex/s");
    assert_eq!(bindings[0]["o"]["value"], "http://ex/o");
    // M-4：断言完成后先停 server（drop app→drop DiskDataset 释放句柄），再让 TempDir 清理
    server.abort();
    let _ = server.await;
}

// 覆盖:同上（泛型化不破坏 MemoryDataset 路径：两类型各自单态化共存于不同 Router 实例）
// M-5：不再只编译期共存——两个 Router 各起服务真打 /$/health 断言 200
#[tokio::test]
async fn memory_and_disk_both_servable() {
    // MemoryDataset 路由（泛型 D=MemoryDataset）
    let mut mem = HashMap::new();
    mem.insert("m".to_string(), rena_storage::MemoryDataset::new(1));
    let (mem_addr, mem_server) = spawn_server(build_router(mem)).await;
    // DiskDataset 路由（泛型 D=DiskDataset）
    let dir = tempfile::tempdir().unwrap();
    let mut disk = HashMap::new();
    disk.insert("d".to_string(), DiskDataset::open(dir.path(), 1).unwrap());
    let (disk_addr, disk_server) = spawn_server(build_router(disk)).await;
    ensure_no_proxy();
    let client = reqwest::Client::new();
    for addr in [mem_addr, disk_addr] {
        let resp = client
            .get(format!("http://{addr}/$/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }
    mem_server.abort();
    let _ = mem_server.await;
    disk_server.abort();
    let _ = disk_server.await;
}
