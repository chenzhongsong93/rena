//! DiskDataset trait 层端到端测试（P1 批 A T7）
//! 红线 4 编译期核验（同一 Dataset trait 边界下 Memory/Disk 双实现可插拔）+
//! STO-001~015 trait 层复测（写→查→删→查链路，INT-001~008 存储层等价）+
//! STO-033~038 trait 层（命名图不进默认图视图，重开后命名图枚举保持）。
//! 构造器按现状适配：rena_rdf::term 路径、NamedNode::new 非 Result。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn quad(s: &str, p: &str, o: &str, g: Option<&str>) -> Quad {
    Quad {
        g: g.map(NamedNode::new),
        s: nn(s),
        p: NamedNode::new(p),
        o: nn(o),
    }
}

// 红线 4 编译期核验：泛型静态断言（trait 签名未动才会编译通过）
fn assert_dataset<D: Dataset>() {}

#[test]
fn trait_static_assert_both_impls() {
    assert_dataset::<MemoryDataset>();
    assert_dataset::<DiskDataset>();
}

// 覆盖:测试设计§2.5 STO-001~015 trait 层复测 + INT-001~008 存储层等价（写→查→删→查链路）
#[test]
fn dataset_trait_roundtrip_disk() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx
            .insert(&quad("http://e/s", "http://e/p", "http://e/o", None))
            .unwrap());
        assert!(
            !tx.insert(&quad("http://e/s", "http://e/p", "http://e/o", None))
                .unwrap(),
            "重复插入幂等 false"
        );
        assert!(tx
            .insert(&quad(
                "http://e/s",
                "http://e/p",
                "http://e/o2",
                Some("http://e/g1")
            ))
            .unwrap());
        tx.commit().unwrap();
    }
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 1, "默认图视图不含命名图 quad（ADR-A6）");
    assert_eq!(g.quads(Some(&nn("http://e/s")), None, None).count(), 1);
    assert_eq!(
        g.quads(None, Some(&NamedNode::new("http://e/p")), None)
            .count(),
        1
    );
    assert_eq!(g.quads(None, None, Some(&nn("http://e/o"))).count(), 1);
    let graphs: Vec<_> = g.named_graphs().collect();
    assert_eq!(graphs, vec![NamedNode::new("http://e/g1")]);
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx
            .remove(&quad("http://e/s", "http://e/p", "http://e/o", None))
            .unwrap());
        tx.commit().unwrap();
    }
    assert_eq!(ds.default_graph().unwrap().len(), 0, "删除后默认图为空");
}

// 覆盖:测试设计§2.5 STO-033~038 trait 层（命名图写入不进默认图视图；重开命名图枚举保持）
#[test]
fn named_graph_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad(
            "http://e/s",
            "http://e/p",
            "http://e/o",
            Some("http://e/g9"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    // drop 后重开：WAL 回放恢复命名图，默认图仍为空
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 0, "命名图 quad 不进默认图视图");
    assert_eq!(g.named_graphs().count(), 1, "重开后命名图枚举保持");
}

// 覆盖:批 B/D 接口调和（quads_in_graph 命名图读视图：Disk/Memory 双引擎 trait 层等价）
#[test]
fn quads_in_graph_both_engines() {
    // 同一断言体泛型跑双引擎：默认图 1 条 + g1 2 条 + g2 1 条
    fn verify<D: Dataset>(ds: &D) {
        {
            let mut tx = ds.begin_write().unwrap();
            tx.insert(&quad("http://e/s0", "http://e/p", "http://e/o0", None))
                .unwrap();
            tx.insert(&quad(
                "http://e/s1",
                "http://e/p",
                "http://e/o1",
                Some("http://e/g1"),
            ))
            .unwrap();
            tx.insert(&quad(
                "http://e/s2",
                "http://e/p2",
                "http://e/o2",
                Some("http://e/g1"),
            ))
            .unwrap();
            tx.insert(&quad(
                "http://e/s3",
                "http://e/p",
                "http://e/o3",
                Some("http://e/g2"),
            ))
            .unwrap();
            tx.commit().unwrap();
        }
        let g = ds.default_graph().unwrap();
        let g1 = NamedNode::new("http://e/g1");
        // 全自由：只返回 g1 内 2 条，不混入默认图/g2
        let all: Vec<_> = g.quads_in_graph(&g1, None, None, None).collect();
        assert_eq!(all.len(), 2, "g1 内 2 条: {all:?}");
        assert!(all.iter().all(|q| q.g.as_ref() == Some(&g1)), "图名正确");
        assert!(
            all.iter()
                .all(|q| q.s != nn("http://e/s0") && q.s != nn("http://e/s3")),
            "不混入默认图/g2"
        );
        // s 绑定 + p 绑定
        assert_eq!(
            g.quads_in_graph(
                &g1,
                Some(&nn("http://e/s1")),
                Some(&NamedNode::new("http://e/p")),
                None
            )
            .count(),
            1
        );
        // s 绑定未登记 → 空（不 panic）
        assert_eq!(
            g.quads_in_graph(&g1, Some(&nn("http://e/s404")), None, None)
                .count(),
            0
        );
        // g 未登记 → 空
        assert_eq!(
            g.quads_in_graph(&NamedNode::new("http://e/g404"), None, None, None)
                .count(),
            0
        );
    }
    verify(&MemoryDataset::new(1));
    let dir = tempfile::tempdir().unwrap();
    verify(&DiskDataset::open(dir.path(), 1).unwrap());
}
