//! MVCC 事务集成测试（P1 批 A T6，测试设计§2.5 STO-039~050）
//! 读已提交（新语句新快照）+ 快照隔离（读视图持有期间并发写不影响）+
//! 原子性回滚 + 单写者写门（WriteConflict）+ Update 有序回放语义 + WAL 重开可见。
//! 构造器按现状适配：rena_rdf::term 路径、NamedNode::new 非 Result。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::disk::DiskDataset;
use rena_storage::{Dataset, Graph, StorageError, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: None,
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
    }
}

/// 公共前置：开库 + 提交 1 条 quad（基线 count==1）
fn setup(dir: &std::path::Path) -> DiskDataset {
    let ds = DiskDataset::open(dir, 1).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("http://e/s0", "http://e/p", "http://e/o0"))
        .unwrap();
    tx.commit().unwrap();
    ds
}

// 覆盖 STO-039~050（读已提交：未提交不可见——无脏读；提交后新视图可见）
#[test]
fn read_committed_no_dirty_read() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("http://e/dirty", "http://e/p", "http://e/x"))
        .unwrap();
    // 写事务未提交期间，新读视图看不到
    let view = ds.default_graph().unwrap();
    assert_eq!(view.quads(None, None, None).count(), 1, "未提交写入不可见");
    drop(view);
    tx.commit().unwrap();
    let view2 = ds.default_graph().unwrap();
    assert_eq!(
        view2.quads(None, None, None).count(),
        2,
        "提交后新语句新快照可见（读已提交）"
    );
}

// 覆盖 STO-039~050（快照隔离：读视图持有期间并发写不影响其视图）
#[test]
fn snapshot_isolation_concurrent() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(setup(dir.path()));
    let snap = ds.default_graph().unwrap(); // 读事务快照
    let ds2 = std::sync::Arc::clone(&ds);
    let writer = std::thread::spawn(move || {
        for i in 0..50 {
            let mut tx = ds2.begin_write().unwrap();
            tx.insert(&quad(&format!("http://e/w{i}"), "http://e/p", "http://e/y"))
                .unwrap();
            tx.commit().unwrap();
        }
    });
    // 快照持有期间并发 50 次提交
    for _ in 0..10 {
        assert_eq!(
            snap.quads(None, None, None).count(),
            1,
            "快照视图不受并发写影响"
        );
        std::thread::yield_now();
    }
    writer.join().unwrap();
    assert_eq!(snap.quads(None, None, None).count(), 1);
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        51
    );
}

// 覆盖 STO-039~050（原子性：drop 不 commit = 回滚，三视图一致）
#[test]
fn atomicity_abort_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/t1", "http://e/p", "http://e/a"))
            .unwrap();
        tx.insert(&quad("http://e/t2", "http://e/p", "http://e/b"))
            .unwrap();
        // 不 commit 直接 drop = 回滚
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.quads(None, None, None).count(), 1, "回滚后无任何部分写入");
    assert_eq!(
        g.quads(Some(&nn("http://e/t1")), None, None).count(),
        0,
        "SPO 视图一致"
    );
    assert_eq!(
        g.quads(None, None, Some(&nn("http://e/a"))).count(),
        0,
        "OSP 视图一致"
    );
}

// 覆盖 STO-039~050 反例（冲突写序列化：单写者，并发写 WriteConflict 可重试信号）
#[test]
fn write_conflict_second_writer_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    let _tx1 = ds.begin_write().unwrap();
    // unwrap_err 需要 DiskTx: Debug（实现侧不引入无义 Debug），改为 match 断言
    match ds.begin_write() {
        Err(err) => assert!(
            matches!(err, StorageError::WriteConflict),
            "第二个并发写事务被拒（可重试信号）"
        ),
        Ok(_) => panic!("第二个并发写事务必须被拒（单写者写门）"),
    }
}

// 覆盖 STO-039~050（Update 语义：同事务内 ops 有序回放，先删后插/插后再删）
#[test]
fn delete_then_insert_same_tx() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    let q = quad("http://e/s0", "http://e/p", "http://e/o0");
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.remove(&q).unwrap());
        assert!(tx.insert(&q).unwrap(), "先删后插：最终存在");
        tx.commit().unwrap();
    }
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        1
    );
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.remove(&q).unwrap());
        assert!(tx
            .insert(&quad("http://e/s0", "http://e/p", "http://e/o0"))
            .unwrap());
        assert!(tx.remove(&q).unwrap(), "插后再删：最终不存在");
        tx.commit().unwrap();
    }
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        0
    );
}

// 覆盖 STO-039~050 + STO-051~058（MVCC 提交经 WAL 重开可见）
#[test]
fn mvcc_commit_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = setup(dir.path());
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/mvcc", "http://e/p", "http://e/z"))
            .unwrap();
        tx.commit().unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        2
    );
}

// Snapshot.version 单调递增（批 A T6 审查收尾：version 字段预留审计/调试观测用途，
// 本断言防死字段——setup 已提交 1 次，再提交 1 次后 version 必须 +1）
#[test]
fn snapshot_version_increments_on_commit() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    let v0 = ds.debug_snapshot_version();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("http://e/ver", "http://e/p", "http://e/v"))
        .unwrap();
    tx.commit().unwrap();
    assert!(
        ds.debug_snapshot_version() > v0,
        "commit 后已提交快照 version 必须递增"
    );
}

// 空事务 commit 无害（批 A T6 审查收尾）：裸 Commit 记录回放为空流，
// 视图不变且 drop 重开后一致
#[test]
fn empty_tx_commit_harmless() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = setup(dir.path());
        let tx = ds.begin_write().unwrap(); // 无任何 insert/remove
        tx.commit().unwrap(); // 裸 Commit 记录
        assert_eq!(
            ds.default_graph().unwrap().quads(None, None, None).count(),
            1,
            "空事务 commit 后视图不变"
        );
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        1,
        "drop 重开后一致（裸 Commit 回放为空流）"
    );
}

// 写门在事务 drop 后复位（批 A T6 审查收尾）：tx1 drop 释放 permit，
// 后续 begin_write 必须成功（WritePermit::drop 复位门闩）
#[test]
fn write_permit_released_after_drop() {
    let dir = tempfile::tempdir().unwrap();
    let ds = setup(dir.path());
    let tx1 = ds.begin_write().unwrap();
    drop(tx1); // 不 commit 直接放弃：写门随 Drop 复位
    let mut tx2 = ds.begin_write().unwrap(); // 不得 WriteConflict
    tx2.insert(&quad("http://e/after", "http://e/p", "http://e/gate"))
        .unwrap();
    tx2.commit().unwrap();
    assert_eq!(
        ds.default_graph().unwrap().quads(None, None, None).count(),
        2
    );
}

// trait 路径 WAL + checkpoint 全链路（批 A T6 审查收尾）：
// insert commit → checkpoint → 再 insert commit → drop 重开 → 两条都在
#[test]
fn trait_path_commit_checkpoint_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/c1", "http://e/p", "http://e/a"))
            .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap(); // 第一条进页状态、WAL 截断
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/c2", "http://e/p", "http://e/b"))
            .unwrap();
        tx.commit().unwrap(); // 第二条只在新 WAL 增量里
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(
        g.quads(None, None, None).count(),
        2,
        "checkpoint 前后两条提交重开后都在（页状态 + WAL 增量）"
    );
    assert_eq!(
        g.quads(Some(&nn("http://e/c1")), None, None).count(),
        1,
        "checkpoint 前提交经页状态恢复"
    );
    assert_eq!(
        g.quads(Some(&nn("http://e/c2")), None, None).count(),
        1,
        "checkpoint 后提交经 WAL 增量回放"
    );
}
