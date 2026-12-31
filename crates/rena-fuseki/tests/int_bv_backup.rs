//! 批 BV（ADR-BV5）：备份端点 HTTP 面锁：INT-201~204。
//!
//! - INT-201：disk 引擎备份端到端——200 + 封套文件落 --backup-dir +
//!   恢复到新目录 open 后内容一致（端点产物与 restore 命令同源闭环）；
//! - INT-202：未配 --backup-dir → 503 明确（不做静默降级）；
//! - INT-203：to 文件名白名单——路径穿越/缺参 400，未知 dataset 404；
//! - INT-204：内存引擎 backup_to = Err（默认 trait 面）→ 500 明确
//!   （不支持面诚实报错，不静默空产物）。

use rena_fuseki::routes::router;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, WriteTx};
use std::collections::{HashMap, HashSet};

/// NO_PROXY 内建守卫（批 BP 衜挂——tests/common/mod.rs 同例：系统代理开启下
/// 进程内 127.0.0.1 服务请求被劫持返 502；须在首个 reqwest Client 构建前 set）
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn seed_quads(n: u32) -> Vec<Quad> {
    (0..n)
        .map(|i| {
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("http://ex/s{i}"))),
                NamedNode::new("http://ex/p"),
                Term::NamedNode(NamedNode::new(format!("http://ex/o{i}"))),
            )
        })
        .collect()
}

async fn spawn<D: Dataset + Send + Sync + 'static>(
    datasets: HashMap<String, D>,
) -> (std::net::SocketAddr, reqwest::Client)
where
    D::G: Send + Sync,
{
    let app = router(rena_fuseki::state::AppState::with_options(
        datasets,
        Vec::new(),
        HashSet::new(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, reqwest::Client::new())
}

/// INT-201（批 BV·W1/W2 HTTP 面）：disk 引擎备份端到端——POST
/// /$/datasets/{ds}/backup?to=x.rnbk → 200 {maxTxid} + 封套文件落
/// --backup-dir + restore_from_file 恢复到新目录 open 后 COUNT 一致。
#[tokio::test]
async fn int201_backup_endpoint_disk_roundtrip() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for q in seed_quads(30) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let mut datasets: HashMap<String, DiskDataset> = HashMap::new();
    datasets.insert("b1".to_string(), ds);
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_backup_dir(Some(backup_dir.path().to_path_buf())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // 写入后备份（在线不停服——端点内部 checkpoint + 段拷贝）
    let r = client
        .post(format!(
            "http://{addr}/$/datasets/b1/backup?to=daily-001.rnbk"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "备份应 200");
    let body = r.text().await.unwrap();
    assert!(
        body.contains("\"dataset\":\"b1\"") && body.contains("\"file\":\"daily-001.rnbk\""),
        "备份体：{body}"
    );
    assert!(body.contains("\"maxTxid\":1"), "单事务备份点：{body}");

    // 封套文件落 --backup-dir（无路径漂移）
    let out = backup_dir.path().join("daily-001.rnbk");
    assert!(out.exists(), "封套文件应落 backup_dir");
    assert_eq!(&std::fs::read(&out).unwrap()[..4], b"RNBK", "封套魔数");

    // 恢复到新目录 → open → COUNT 一致（端点产物与 restore 命令同源闭环）
    let restored = tempfile::tempdir().unwrap();
    let info = rena_storage::backup::restore_from_file(&out, restored.path(), None).unwrap();
    assert_eq!(info.max_txid, 1);
    let ds2 = DiskDataset::open(restored.path(), 1).unwrap();
    let count = ds2.debug_scan_default(None, None, None).len();
    assert_eq!(count, 30, "恢复内容 = 备份点全量");
}

/// INT-202（批 BV·ADR-BV5）：未配 --backup-dir → 503 明确（能力未装配的
/// 诚实信号，不静默降级不假成功）。
#[tokio::test]
async fn int202_backup_without_dir_503() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let mut datasets: HashMap<String, DiskDataset> = HashMap::new();
    datasets.insert("b2".to_string(), ds);
    let (addr, client) = spawn(datasets).await;
    let r = client
        .post(format!("http://{addr}/$/datasets/b2/backup?to=x.rnbk"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);
    let body = r.text().await.unwrap();
    assert!(body.contains("backup-dir"), "503 文案指名装配参数：{body}");
}

/// INT-203（批 BV·ADR-BV5）：to 白名单——路径穿越/非法字符/缺参 400；
/// 未知 dataset 404（fail-closed，防任意路径写）。
#[tokio::test]
async fn int203_backup_filename_whitelist() {
    ensure_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let mut datasets: HashMap<String, DiskDataset> = HashMap::new();
    datasets.insert("b3".to_string(), ds);
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_backup_dir(Some(backup_dir.path().to_path_buf())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // 缺 to → 400
    let r = client
        .post(format!("http://{addr}/$/datasets/b3/backup"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // 路径穿越 → 400（白名单拒，不落 backup_dir 之外）
    for bad in ["../evil.rnbk", "a/b.rnbk", "a\\b.rnbk", "..", "."] {
        let r = client
            .post(format!(
                "http://{addr}/$/datasets/b3/backup?to={}",
                urlencode(bad)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "to={bad:?} 应被白名单拒");
    }
    // 未知 dataset → 404
    let r = client
        .post(format!("http://{addr}/$/datasets/nope/backup?to=x.rnbk"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    // backup_dir 内无任何产物泄漏
    assert_eq!(std::fs::read_dir(backup_dir.path()).unwrap().count(), 0);
}

/// INT-204（批 BV）：内存引擎备份 = 明确失败（Dataset::backup_to 默认面
/// Err → 500 诚实报错；不静默空产物/假成功）。
#[tokio::test]
async fn int204_backup_memory_unsupported_500() {
    ensure_no_proxy();
    use rena_storage::MemoryDataset as Mem;
    let ds = Mem::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for q in seed_quads(3) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let mut datasets: HashMap<String, Mem> = HashMap::new();
    datasets.insert("m1".to_string(), ds);
    let backup_dir = tempfile::tempdir().unwrap();
    let app = router(
        rena_fuseki::state::AppState::with_options(datasets, Vec::new(), HashSet::new())
            .with_backup_dir(Some(backup_dir.path().to_path_buf())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let r = client
        .post(format!("http://{addr}/$/datasets/m1/backup?to=x.rnbk"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    let body = r.text().await.unwrap();
    assert!(body.contains("不支持"), "不支持文案：{body}");
    // 不留半产物
    assert_eq!(std::fs::read_dir(backup_dir.path()).unwrap().count(), 0);
}

/// 极简百分号编码（测试路径段内的 / 与 \）
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'/' => out.push_str("%2F"),
            b'\\' => out.push_str("%5C"),
            _ => out.push(b as char),
        }
    }
    out
}
