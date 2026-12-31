use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, StorageError, WriteTx,
};
use std::path::Path;

fn iri(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn t_iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

#[test]
fn disk_graph_generations_monotonic_drop_and_checkpoint_recovery() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let g_data = iri("https://example.org/graphs/data");
    let g_state = iri("https://example.org/graphs/state");

    let mut expected_data_gen;
    let expected_state_gen;
    {
        let ds = DiskDataset::open_with_options(tmp.path(), 1, DiskOptions::default())
            .expect("open disk");

        // 1. 仅写入 :data，验证 pending_txid() 与提交后 snapshot_txid/graph_generation 恒等
        let mut tx1 = ds.begin_write().expect("tx1");
        let p1 = tx1.pending_txid().expect("pending_txid");
        tx1.insert(&Quad {
            g: Some(g_data.clone()),
            s: t_iri("https://example.org/a"),
            p: iri("https://example.org/p"),
            o: t_iri("https://example.org/b"),
        })
        .expect("insert");
        tx1.commit().expect("commit tx1");

        let g1 = ds.default_graph().expect("g1");
        assert_eq!(g1.snapshot_txid(), Some(p1));
        assert_eq!(g1.graph_generation(Some(&g_data)), Some(p1));
        assert_eq!(g1.graph_generation(Some(&g_state)), Some(0));
        assert_eq!(g1.graph_generation(None), Some(0));
        expected_data_gen = p1;

        // 2. 仅写入 :state，验证 :data 保持原世代不动
        let mut tx2 = ds.begin_write().expect("tx2");
        let p2 = tx2.pending_txid().expect("pending_txid");
        assert!(p2 > p1);
        tx2.insert(&Quad {
            g: Some(g_state.clone()),
            s: t_iri("https://example.org/c"),
            p: iri("https://example.org/q"),
            o: t_iri("https://example.org/d"),
        })
        .expect("insert state");
        tx2.commit().expect("commit tx2");

        let g2 = ds.default_graph().expect("g2");
        assert_eq!(g2.graph_generation(Some(&g_data)), Some(expected_data_gen));
        assert_eq!(g2.graph_generation(Some(&g_state)), Some(p2));
        expected_state_gen = p2;

        // 3. DROP :data -> 世代推进且绝不归零防 ABA
        let mut tx3 = ds.begin_write().expect("tx3");
        let p3 = tx3.pending_txid().expect("pending_txid");
        assert!(tx3.drop_graph(&g_data).expect("drop_graph"));
        tx3.commit().expect("commit tx3");

        let g3 = ds.default_graph().expect("g3");
        assert_eq!(g3.graph_generation(Some(&g_data)), Some(p3));
        assert_eq!(
            g3.graph_generation(Some(&g_state)),
            Some(expected_state_gen)
        );
        expected_data_gen = p3;

        // 4. checkpoint 写出 graph_gen.dat 并验证 WAL 截断后冷重开逐图精确一致
        ds.checkpoint().expect("checkpoint");
        assert!(Path::new(tmp.path()).join("graph_gen.dat").exists());
    }

    // 冷重开（命中 graph_gen.dat）
    {
        let ds = DiskDataset::open_with_options(tmp.path(), 1, DiskOptions::default())
            .expect("reopen with graph_gen.dat");
        let g = ds.default_graph().expect("graph");
        assert_eq!(g.graph_generation(Some(&g_data)), Some(expected_data_gen));
        assert_eq!(g.graph_generation(Some(&g_state)), Some(expected_state_gen));
        assert_eq!(g.graph_generation(None), Some(0));
    }

    // 模拟无 graph_gen.dat 旧目录/备份恢复：保守初始化至 last_ckpt，单调不倒退
    std::fs::remove_file(tmp.path().join("graph_gen.dat")).expect("remove sidecar");
    {
        let ds = DiskDataset::open_with_options(tmp.path(), 1, DiskOptions::default())
            .expect("reopen without graph_gen.dat");
        let g = ds.default_graph().expect("graph");
        let ckpt = g.snapshot_txid().expect("snapshot_txid");
        assert!(ckpt >= expected_data_gen);
        assert!(g.graph_generation(Some(&g_state)).unwrap() >= expected_state_gen);

        let mut tx4 = ds.begin_write().expect("tx4");
        let p4 = tx4.pending_txid().expect("pending_txid");
        assert!(p4 > ckpt);
        tx4.insert(&Quad::triple(
            t_iri("https://example.org/def"),
            iri("https://example.org/p"),
            t_iri("https://example.org/val"),
        ))
        .expect("insert default");
        tx4.commit().expect("commit tx4");

        let g_after = ds.default_graph().expect("graph after");
        assert_eq!(g_after.graph_generation(None), Some(p4));
    }
}

#[test]
fn memory_dataset_mvcc_tear_free_generations_and_raw_stats() {
    let ds = MemoryDataset::new(1);
    assert!(matches!(ds.pin_snapshot(), Err(StorageError::Unsupported)));

    let g_data = iri("https://example.org/graphs/data");
    let g_state = iri("https://example.org/graphs/state");

    let mut tx1 = ds.begin_write().expect("tx1");
    let p1 = tx1.pending_txid().expect("pending_txid");
    tx1.insert(&Quad {
        g: Some(g_data.clone()),
        s: t_iri("https://example.org/hero"),
        p: iri("https://example.org/locatedIn"),
        o: t_iri("https://example.org/city"),
    })
    .expect("insert");
    tx1.insert(&Quad {
        g: Some(g_state.clone()),
        s: t_iri("https://example.org/hero"),
        p: iri("https://example.org/status"),
        o: t_iri("https://example.org/safe"),
    })
    .expect("insert");
    tx1.commit().expect("commit");

    // 持旧 MVCC 快照句柄 snap1
    let snap1 = ds.default_graph().expect("snap1");
    assert_eq!(snap1.snapshot_txid(), Some(p1));
    assert_eq!(snap1.graph_generation(Some(&g_data)), Some(p1));
    assert_eq!(snap1.graph_generation(Some(&g_state)), Some(p1));

    // 并发写事务修改 :state 与删除 :data
    let mut tx2 = ds.begin_write().expect("tx2");
    let p2 = tx2.pending_txid().expect("pending_txid");
    assert!(p2 > p1);
    tx2.drop_graph(&g_data).expect("drop");
    tx2.insert(&Quad {
        g: Some(g_state.clone()),
        s: t_iri("https://example.org/hero"),
        p: iri("https://example.org/status"),
        o: t_iri("https://example.org/injured"),
    })
    .expect("insert2");
    tx2.commit().expect("commit2");

    // 老快照 snap1 仍完整读到 :data 与 :state 旧版（零幻读撕裂！）
    assert_eq!(snap1.quads_in_graph(&g_data, None, None, None).count(), 1);
    assert_eq!(snap1.quads_in_graph(&g_state, None, None, None).count(), 1);
    assert_eq!(snap1.graph_generation(Some(&g_data)), Some(p1));

    // 新快照 snap2 读到新状态与单调世代
    let snap2 = ds.default_graph().expect("snap2");
    assert_eq!(snap2.snapshot_txid(), Some(p2));
    assert_eq!(snap2.graph_generation(Some(&g_data)), Some(p2));
    assert_eq!(snap2.graph_generation(Some(&g_state)), Some(p2));
    assert_eq!(snap2.quads_in_graph(&g_data, None, None, None).count(), 0);
    assert_eq!(snap2.quads_in_graph(&g_state, None, None, None).count(), 2);

    // 验证 MemoryGraph::raw_stats() 返回精确统计
    let stats = snap2.raw_stats().expect("raw_stats");
    let state_stats = stats.named.get(&g_state.0).expect("state graph stats");
    let status_pred = iri("https://example.org/status");
    let stat = state_stats
        .per_predicate
        .get(&status_pred)
        .expect("status stat");
    assert_eq!(stat.total, 2);
    assert_eq!(stat.distinct_subject, 1);
    assert_eq!(stat.distinct_object, 2);
}
