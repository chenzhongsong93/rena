//! 批 CA（ADR-CA1~CA4）行为锁：版本坐标跨进程持久化——committed_version = durable
//! txid（命名图/空写集 commit 均推进、重启不回退不复用）、SnapshotTicket.version 与
//! 被钉快照 last_txid 同源、snapshot_txid() 同源通道、MemoryDataset 进程内纪元维持。
//! STO-142~145。
//!
//! 背景：批 BZ 附录 live 探针「命名图写不推进 committed_version」经代码阅读证伪、
//! 本批探针机器实锤（commit_apply 无条件 +1）——STO-142 = 该误判的根治锁。
//! 同批探针捕获真 bug：空写集 commit 的孤儿 Commit 在 WAL 回放被忽略 → 重启后
//! txid 复用破口（ADR-CA2 修复——孤儿 Commit 推进 max_committed，gap 不 reuse）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn quad(s: &str, g: Option<&str>) -> Quad {
    Quad {
        g: g.map(nn),
        s: Term::NamedNode(nn(s)),
        p: nn("http://ex/p"),
        o: lit("v"),
    }
}

fn commit_one(ds: &DiskDataset, q: &Quad) {
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(q).expect("insert");
    tx.commit().expect("commit");
}

// 覆盖：测试设计批 CA 段 STO-142——命名图-only commit 同时推进 committed_version
// 与 committed_txid（BZ 附录「命名图写不推进」探针误判根治锁：commit_apply 换版
// 无条件，坐标推进与图归属无关）
#[test]
fn sto142_named_graph_commit_advances_coordinate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("open");
    let v0 = ds.committed_version().expect("version");
    let t0 = ds.committed_txid();
    commit_one(&ds, &quad("http://ex/named-only", Some("http://ex/g")));
    let v1 = ds.committed_version().expect("version");
    let t1 = ds.committed_txid();
    assert!(
        v1 > v0,
        "命名图-only commit 推进 committed_version（{v0} -> {v1}）"
    );
    assert!(
        t1 > t0,
        "命名图-only commit 推进 committed_txid（{t0} -> {t1}）"
    );
    // ADR-CA1：fresh 目录 version ≡ txid（0 起 +1/提交等价形态）
    assert_eq!(v1, t1, "fresh 目录 committed_version ≡ committed_txid");
}

// 覆盖：测试设计批 CA 段 STO-143——空写集 commit（幂等 re-insert）：①坐标进程内
// 推进；②**跨重启不回退、txid 不复用**（ADR-CA2 孤儿 Commit 修复锁——破口原形：
// 孤儿 Commit 被忽略 → 重启 max_committed 回退 → 下一事务复用已用 txid）
#[test]
fn sto143_empty_commit_txid_survives_restart_no_reuse() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("open");
    commit_one(&ds, &quad("http://ex/a", None));
    let t1 = ds.committed_txid();
    // 空写集 commit：同一 quad 幂等 re-insert（insert 返 false、零 op）
    commit_one(&ds, &quad("http://ex/a", None));
    let t2 = ds.committed_txid();
    assert!(t2 > t1, "空写集 commit 进程内推进 txid（{t1} -> {t2}）");
    assert_eq!(
        ds.committed_version().expect("version"),
        t2,
        "committed_version = txid 同推进"
    );
    drop(ds);
    // 重启：空写集 commit 的 txid 不回退（修复前 = 回退到 t1）
    let ds2 = DiskDataset::open(dir.path(), 1).expect("reopen");
    assert_eq!(
        ds2.committed_txid(),
        t2,
        "空写集 commit 后重启 committed_txid 不回退"
    );
    assert_eq!(
        ds2.committed_version().expect("version"),
        t2,
        "ADR-CA1：重启后 committed_version = 持久 txid（进程内计数复位形态废除）"
    );
    // 下一事务拿新 txid（不复用破口值）
    commit_one(&ds2, &quad("http://ex/b", None));
    let t3 = ds2.committed_txid();
    assert!(t3 > t2, "重启后 txid 单调不复用（{t2} -> {t3}）");
}

// 覆盖：测试设计批 CA 段 STO-144——ADR-CA3 同源面：SnapshotTicket.version = 被钉
// 快照 last_txid（重启后钉扎新快照票版本 = 持久坐标）；snapshot_txid() 通道 =
// 视图绑定快照同源值（与 committed_version 一致 + 钉扎冻结后仍指旧坐标）
#[test]
fn sto144_ticket_and_view_same_source_txid() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("open");
    commit_one(&ds, &quad("http://ex/a", None));
    let ticket = ds.pin_snapshot().expect("pin");
    let cur = ds.committed_txid();
    assert_eq!(
        ticket.version,
        Some(cur),
        "票版本 = 被钉快照 last_txid = 当前 committed_txid（fresh 同源）"
    );
    // 钉扎后写 → 票/钉扎视图坐标冻结在旧 txid，当前视图推进
    commit_one(&ds, &quad("http://ex/b", None));
    let pinned = ds.read_pinned(ticket.id).expect("read_pinned");
    assert_eq!(
        pinned.snapshot_txid(),
        Some(cur),
        "钉扎视图坐标冻结（last_txid 随快照本体）"
    );
    let now = ds.default_graph().expect("graph");
    assert_eq!(
        now.snapshot_txid(),
        Some(ds.committed_txid()),
        "当前视图 snapshot_txid = committed_txid 同源"
    );
    assert!(now.snapshot_txid().unwrap() > pinned.snapshot_txid().unwrap());
    drop(pinned);
    drop(now);
    ds.release_pinned(ticket.id).expect("release");
    drop(ds);
    // 重启后新 pin：票版本 = 恢复上界（跨进程持久坐标——修复前恒 0/1 复位）
    let ds2 = DiskDataset::open(dir.path(), 1).expect("reopen");
    let t2 = ds2.pin_snapshot().expect("pin after reopen");
    assert_eq!(
        t2.version,
        Some(ds2.committed_txid()),
        "重启后票版本 = 恢复上界 txid"
    );
    assert!(
        t2.version.unwrap() >= cur,
        "重启后坐标不回退（{} >= {cur})",
        t2.version.unwrap()
    );
}

// 覆盖：测试设计批 CA 段 STO-145（Wave 2 MVCC 升级对齐）：MemoryDataset 进程内纪元推进，
// MemoryGraph::snapshot_txid() 与对应提交快照世代绑定（旧视图保持冻结不漂移），
// 钉扎面 Unsupported 降级保持不变（见 sto140_memory_unsupported）
#[test]
fn sto145_memory_epoch_unchanged() {
    let ds = MemoryDataset::new(0);
    let e0 = ds.committed_version().expect("epoch");
    let g0 = ds.default_graph().expect("graph0");
    assert_eq!(g0.snapshot_txid(), Some(e0));

    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&quad("http://ex/m", None)).expect("insert");
    tx.commit().expect("commit");

    let e1 = ds.committed_version().expect("epoch");
    assert!(e1 > e0, "内存纪元进程内推进（{e0} -> {e1}）");
    let g1 = ds.default_graph().expect("graph1");
    assert_eq!(
        g1.snapshot_txid(),
        Some(e1),
        "Wave 2 MVCC 升级后 MemoryGraph 绑定提交快照坐标"
    );
    assert_eq!(
        g0.snapshot_txid(),
        Some(e0),
        "旧 MemoryGraph 快照冻结不漂移"
    );
}
