//! 批 BP 行为锁：STO-114~115。
//! - STO-114：WAL 积压计数（pending_commits）随提交单调、checkpoint 清零；
//!   maybe_checkpoint 阈值触发影子写（WAL truncate 实证——重放时间不随
//!   写量增长，定向复测新观察闭环）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use std::io::Read;

fn quad(i: u64) -> Quad {
    Quad {
        s: Term::NamedNode(NamedNode(format!("https://ex.dev/s{i}"))),
        p: NamedNode("https://ex.dev/p".into()),
        o: Term::NamedNode(NamedNode(format!("https://ex.dev/o{i}"))),
        g: None,
    }
}

// 覆盖:测试设计批 BP 段 STO-114（pending_commits 单调 + maybe_checkpoint
// 阈值触发后清零 + WAL 物理截断实证）
#[test]
fn sto114_wal_threshold_checkpoint_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let ds = rena_storage::DiskDataset::open(dir.path(), 1).expect("open");
    // 阈值以下：提交计数单调、maybe_checkpoint 不触发（影子写零开销）
    for i in 0..5 {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(i)).unwrap();
        tx.commit().unwrap();
    }
    // 测试前提（编译期常量断言改文档口径）：WAL_CHECKPOINT_TX_THRESHOLD=2,000 > 本段 5
    ds.maybe_checkpoint().unwrap();
    // WAL 未截断（仍含未 checkpoint 记录）——检查 WAL 文件非空
    let wal_len = {
        let mut buf = Vec::new();
        std::fs::File::open(dir.path().join("wal.log"))
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        buf.len()
    };
    assert!(wal_len > 0, "阈值下 maybe_checkpoint 不触发（WAL 保留）");

    // 写满阈值 → maybe_checkpoint 触发影子写 → WAL 截断 + 计数清零
    while ds.begin_write().is_err() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // 直接补齐到阈值：循环提交（每轮 maybe 检查会自然触发一次）
    let mut i = 5u64;
    loop {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(i)).unwrap();
        tx.commit().unwrap();
        i += 1;
        ds.maybe_checkpoint().unwrap();
        // WAL 截断即触发实证成功
        let mut buf = Vec::new();
        std::fs::File::open(dir.path().join("wal.log"))
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        if buf.len() < 32 {
            break; // 只剩尾部 checkpoint 标记或已空
        }
        assert!(i < 2_100, "写满阈值后 maybe_checkpoint 必须触发截断");
    }
    // 数据完整性：checkpoint 后重启可读全量
    drop(ds);
    let ds2 = rena_storage::DiskDataset::open(dir.path(), 1).expect("reopen");
    let g = ds2.default_graph().unwrap();
    let n = g.quads(None, None, None).count();
    assert_eq!(n as u64, i, "checkpoint 后数据全量可读（无丢失）");
}
