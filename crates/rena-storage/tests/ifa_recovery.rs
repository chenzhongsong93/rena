//! IFA 装配进 DiskDataset 的恢复/MVCC 测试（批 B T6）：
//! WAL 回放恢复 + checkpoint 页状态与增量 WAL 混合 + 超点切换状态恢复 + IFA 快照隔离
//! 覆盖测试设计§2.5 STO-023~032 / STO-039~050

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
        g: None,
    }
}

// 覆盖:测试设计§2.5 STO-023~032（IFA 经 WAL 回放恢复：已提交事务的邻接关系重开一致）
#[test]
fn ifa_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/s1", "http://e/p", "http://e/o1"))
            .unwrap();
        tx.insert(&quad("http://e/s1", "http://e/p", "http://e/o2"))
            .unwrap();
        tx.insert(&quad("http://e/s2", "http://e/p", "http://e/o1"))
            .unwrap();
        tx.commit().unwrap();
    }
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        // IFA 邻接经 WAL 回放恢复
        let neighbors = ds.debug_ifa_neighbors_out("http://e/s1", None);
        assert!(neighbors.contains(&nn("http://e/o1")), "IFA 出边 o1 恢复");
        assert!(neighbors.contains(&nn("http://e/o2")), "IFA 出边 o2 恢复");
        // 入边镜像同样恢复（o1 的入边含 s1/s2）
        let inn = ds.debug_ifa_neighbors_in("http://e/o1", None);
        assert_eq!(inn.len(), 2, "IFA 入边镜像经 WAL 回放恢复");
    }
}

// 覆盖:测试设计§2.5 STO-023~032（checkpoint 后 IFA 页状态恢复 + 增量 WAL 混合）
#[test]
fn ifa_checkpoint_and_incremental_wal() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/s1", "http://e/p", "http://e/o1"))
            .unwrap();
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
        let mut tx2 = ds.begin_write().unwrap();
        tx2.insert(&quad("http://e/s1", "http://e/p", "http://e/o2"))
            .unwrap();
        tx2.commit().unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let neighbors = ds.debug_ifa_neighbors_out("http://e/s1", None);
    assert_eq!(neighbors.len(), 2, "checkpoint 页状态 + 增量 WAL 混合恢复");
}

// 覆盖:测试设计§2.5 STO-031（超点切换经 WAL 回放恢复：切换状态持久化）
#[test]
fn edge_page_switch_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..55 {
            tx.insert(&quad(
                "http://e/s1",
                "http://e/p",
                &format!("http://e/o{i}"),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let neighbors = ds.debug_ifa_neighbors_out("http://e/s1", None);
    assert_eq!(neighbors.len(), 55, "超点邻接经 WAL 回放恢复");
    assert!(
        ds.debug_is_edge_page("http://e/s1"),
        "Edge Page 切换状态恢复"
    );

    // checkpoint 后重开：dense_nodes 标记经 Edge Page 页状态（vot 主体集）恢复
    ds.checkpoint().unwrap();
    drop(ds);
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    assert!(
        ds.debug_is_edge_page("http://e/s1"),
        "checkpoint 后 Edge Page 切换状态经页状态恢复"
    );
    assert_eq!(ds.debug_ifa_neighbors_out("http://e/s1", None).len(), 55);
}

// 覆盖:测试设计§2.5 STO-039~050（IFA MVCC：快照隔离——读事务期间并发写不影响 IFA 视图）
#[test]
fn ifa_snapshot_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("http://e/s1", "http://e/p", "http://e/o1"))
            .unwrap();
        tx.commit().unwrap();
    }
    // 持有当前已提交快照（等价读事务视图；子计划草稿用 debug_ifa_neighbors_out 直接
    // 断言旧视图，但 debug 钩子每次取新快照无法验证隔离——改为显式持有快照 Arc
    // 并在该快照上查询，与 DiskGraph 持 Arc 的读路径同一机制）
    let snap = ds.debug_snapshot();
    let ds2 = std::sync::Arc::clone(&ds);
    let writer = std::thread::spawn(move || {
        let mut tx = ds2.begin_write().unwrap();
        tx.insert(&quad("http://e/s1", "http://e/p", "http://e/o2"))
            .unwrap();
        tx.commit().unwrap();
    });
    writer.join().unwrap();
    // 快照持有期间 IFA 视图只有 o1（并发提交换的是指针，本快照内容不动）
    let neighbors = ds.debug_ifa_neighbors_out_at(&snap, "http://e/s1", None);
    assert_eq!(neighbors.len(), 1, "快照隔离：并发写不影响 IFA 读视图");
    drop(snap);
    // 新快照可见 o2
    let neighbors2 = ds.debug_ifa_neighbors_out("http://e/s1", None);
    assert_eq!(neighbors2.len(), 2, "提交后新快照可见");
}
