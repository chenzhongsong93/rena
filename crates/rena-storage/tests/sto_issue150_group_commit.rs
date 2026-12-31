//! Issue #150 (`RENA-STORE-08`)：流水线 WAL 组提交（Group Commit）、快照隔离、
//! 中止零污染、检查点去惊群与 Leader I/O 故障隔离专项回归测试。

use rena_rdf::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, GraphTarget, WriteTx};
use std::sync::{Arc, Barrier};
use std::time::Duration;

const G: &str = "urn:issue150:gc";

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new(G)),
        s: Term::NamedNode(NamedNode::new(format!("urn:s:{s}"))),
        p: NamedNode::new(format!("urn:p:{p}")),
        o: Term::Literal(Literal {
            lexical: o.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    }
}

#[test]
fn sto150_group_commit_coalesces_concurrent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 150).unwrap());
    let v0 = ds.committed_version().unwrap();
    let syncs_before = ds.wal_sync_count();

    let threads = 16usize;
    let per_thread = 40usize;
    let total = threads * per_thread;
    let barrier = Arc::new(Barrier::new(threads));

    std::thread::scope(|scope| {
        for t in 0..threads {
            let ds = Arc::clone(&ds);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for i in 0..per_thread {
                    let mut tx = ds.begin_write_wait(Duration::from_secs(10)).unwrap();
                    let q = quad(&format!("t{t}-i{i}"), "val", &format!("{t}:{i}"));
                    tx.insert(&q).unwrap();
                    tx.commit().unwrap();
                }
            });
        }
    });

    let v1 = ds.committed_version().unwrap();
    let syncs_after = ds.wal_sync_count();
    let sync_delta = syncs_after - syncs_before;
    assert_eq!(
        v1 - v0,
        total as u64,
        "committed_version 须严格递增总事务数"
    );
    assert!(
        sync_delta < total as u64,
        "16 线程并发提交 {total} 笔事务应触发 WAL 组提交合批（实际 sync_delta={sync_delta}，未合批）"
    );

    // 验证当前视图与冷重开恢复后全部 640 笔数据逐条完整
    let g_nn = NamedNode::new(G);
    let live_count = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .count();
    assert_eq!(live_count, total);

    drop(ds);
    let reopened = DiskDataset::open(dir.path(), 150).unwrap();
    assert_eq!(reopened.committed_version().unwrap(), v1);
    let recovered_count = reopened
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .count();
    assert_eq!(
        recovered_count, total,
        "冷重开 WAL 回放须 100% 还原全部组提交事务"
    );
}

#[test]
fn sto150_read_your_writes_and_snapshot_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 151).unwrap());
    let g_nn = NamedNode::new(G);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("seed", "k", "v0")).unwrap();
        tx.commit().unwrap();
    }
    // 捕获老快照：后续全部并发组提交不得改变此快照内容
    let old_snap = ds.default_graph().unwrap();
    assert_eq!(old_snap.quads_in_graph(&g_nn, None, None, None).count(), 1);

    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for t in 0..8usize {
            let ds = Arc::clone(&ds);
            let barrier = Arc::clone(&barrier);
            let g_nn = g_nn.clone();
            scope.spawn(move || {
                barrier.wait();
                for i in 0..25usize {
                    let q = quad(&format!("ryw-{t}-{i}"), "p", &format!("v{i}"));
                    let mut tx = ds.begin_write_wait(Duration::from_secs(10)).unwrap();
                    tx.insert(&q).unwrap();
                    tx.commit().unwrap();
                    // commit() 返回 Ok 后必须立刻读己之写
                    let snap = ds.default_graph().unwrap();
                    let found = snap
                        .quads_in_graph(&g_nn, Some(&q.s), Some(&q.p), Some(&q.o))
                        .next()
                        .is_some();
                    assert!(found, "commit() 返回 Ok 后未读到自身写入: {q:?}");
                }
            });
        }
    });

    // 老快照视图仍严格隔离，仅含 1 条种子
    assert_eq!(old_snap.quads_in_graph(&g_nn, None, None, None).count(), 1);
    assert_eq!(
        ds.default_graph()
            .unwrap()
            .quads_in_graph(&g_nn, None, None, None)
            .count(),
        1 + 8 * 25
    );
}

#[test]
fn sto150_aborted_tx_leaves_staging_and_delta_ring_clean() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 152).unwrap();
    let g_nn = NamedNode::new(G);

    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("kept", "p", "1")).unwrap();
        tx.commit().unwrap();
    }
    let v_after_first = ds.committed_version().unwrap();

    // 开启事务并写入，随后直接 drop 中止不 commit
    {
        let mut aborted = ds.begin_write().unwrap();
        aborted.insert(&quad("aborted", "p", "ghost")).unwrap();
        aborted.remove(&quad("kept", "p", "1")).unwrap();
        drop(aborted);
    }
    assert_eq!(ds.committed_version().unwrap(), v_after_first);
    assert_eq!(ds.staging_version().unwrap(), v_after_first);

    // 紧接着提交新事务：不得携带中止事务的任何写入或删除
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("after", "p", "2")).unwrap();
        tx.commit().unwrap();
    }
    let rows: Vec<_> = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&quad("kept", "p", "1")));
    assert!(rows.contains(&quad("after", "p", "2")));
    assert!(!rows.contains(&quad("aborted", "p", "ghost")));

    drop(ds);
    let reopened = DiskDataset::open(dir.path(), 152).unwrap();
    let recovered: Vec<_> = reopened
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .collect();
    assert_eq!(recovered.len(), 2);
    assert!(!recovered.contains(&quad("aborted", "p", "ghost")));
}

#[test]
fn sto150_concurrent_checkpoint_and_group_commit_no_loss_no_storm() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 153).unwrap());
    let g_nn = NamedNode::new(G);

    // 1. 验证并发写与显式 checkpoint 交错零死锁、零丢数
    let barrier = Arc::new(Barrier::new(9));
    std::thread::scope(|scope| {
        for t in 0..8usize {
            let ds = Arc::clone(&ds);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for i in 0..30usize {
                    let mut tx = ds.begin_write_wait(Duration::from_secs(10)).unwrap();
                    tx.insert(&quad(&format!("cp-{t}-{i}"), "p", "ok")).unwrap();
                    tx.commit().unwrap();
                }
            });
        }
        {
            let ds = Arc::clone(&ds);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..6 {
                    ds.checkpoint().unwrap();
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
        }
    });

    assert_eq!(
        ds.default_graph()
            .unwrap()
            .quads_in_graph(&g_nn, None, None, None)
            .count(),
        8 * 30
    );

    // 2. 验证 maybe_checkpoint 并发惊群防护：模拟 8 线程同时以低阈值 1 并发调用，
    // 只有首个抢到 checkpoint_lock 的线程执行落盘，其余线程二次复核 pending_commits==0 跳过
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("storm-trigger", "p", "1")).unwrap();
        tx.commit().unwrap();
    }
    let cp_before = ds.checkpoint_count();
    let storm_barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let ds = Arc::clone(&ds);
            let storm_barrier = Arc::clone(&storm_barrier);
            scope.spawn(move || {
                storm_barrier.wait();
                ds.checkpoint_if_needed(1).unwrap();
            });
        }
    });
    let cp_delta = ds.checkpoint_count() - cp_before;
    assert_eq!(
        cp_delta, 1,
        "8 线程并发触发同一次阈值检查点应只执行 1 次而非惊群（实际={cp_delta}）"
    );

    drop(ds);
    let reopened = DiskDataset::open(dir.path(), 153).unwrap();
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads_in_graph(&g_nn, None, None, None)
            .count(),
        8 * 30 + 1
    );
}

#[cfg(feature = "owned-io-fault-tests")]
#[test]
fn sto150_group_commit_leader_io_fault_fences_followers_and_recovers() {
    use rena_storage::wal::OwnedWalIoFault;
    use rena_storage::StorageError;

    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 154).unwrap());
    let g_nn = NamedNode::new(G);
    let base_q = quad("base", "p", "v0");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&base_q).unwrap();
        tx.commit().unwrap();
    }

    // 挂载 WAL 刷盘前真实只读写入故障，6 线程并发提交进入组提交通道
    ds.arm_owned_wal_io_fault(OwnedWalIoFault::ActualWriteErrorBeforeSync)
        .unwrap();

    let barrier = Arc::new(Barrier::new(6));
    let mut results = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6usize)
            .map(|t| {
                let ds = Arc::clone(&ds);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let mut tx = ds.begin_write_wait(Duration::from_secs(5))?;
                    tx.insert(&quad(&format!("fault-{t}"), "p", "x"))?;
                    tx.commit()
                })
            })
            .collect();
        for h in handles {
            results.push(h.join().unwrap());
        }
    });

    // 所有线程（Leader + 全部 Follower / 后续入队者）都必须失败，严禁任何一笔返回 Ok
    assert!(
        results.iter().all(|r| r.is_err()),
        "Leader WAL I/O 故障时整批及后续排队线程必须全数 fail-closed: {results:?}"
    );
    // 之后任何读、写、checkpoint 均须被 WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE 阻断
    for res in [
        ds.default_graph().map(|_| ()),
        ds.begin_write().map(|_| ()),
        ds.checkpoint(),
    ] {
        assert!(
            matches!(res, Err(StorageError::Corruption(ref code)) if code == "WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE"),
            "故障后旧句柄必须拒绝后续读写与检查点: {res:?}"
        );
    }

    drop(ds);
    // 冷重开后基础数据完整，且可继续正常写入
    let recovered = DiskDataset::open(dir.path(), 154).unwrap();
    let rows: Vec<_> = recovered
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .collect();
    assert!(rows.contains(&base_q));
    let mut tx = recovered.begin_write().unwrap();
    tx.insert(&quad("after-recovery", "p", "ok")).unwrap();
    tx.commit().unwrap();
}

#[test]
fn sto150_prepared_batch_idempotent_dedup_and_rdf12_reifier() {
    use rena_rdf::triple_term::TripleTerm;

    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 155).unwrap());
    let g_nn = NamedNode::new(G);

    // 种子数据
    let q_keep = quad("s1", "p1", "v1");
    let q_del = quad("s2", "p1", "old");
    let q_new = quad("s2", "p1", "new");
    let tt = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new("urn:tt:s")),
        NamedNode::new("urn:tt:p"),
        Term::NamedNode(NamedNode::new("urn:tt:o")),
    )));
    let reifier = Term::NamedNode(NamedNode::new("urn:reifier:r1"));
    let q_reif = Quad {
        g: None,
        s: reifier.clone(),
        p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        o: tt.clone(),
    };

    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&q_keep).unwrap();
        tx.insert(&q_del).unwrap();
        tx.commit().unwrap();
    }

    // 写门外准备含重复项、先删后插与 RDF 1.2 rdf:reifies 的批次
    let deletes = vec![q_del.clone(), q_del.clone()];
    let inserts = vec![q_new.clone(), q_new.clone(), q_keep.clone(), q_reif.clone()];
    let prepared = ds
        .prepare_write_batch(GraphTarget::PreserveQuadGraph, &deletes, &inserts)
        .expect("prepare_write_batch");
    assert!(
        prepared.is_prepared(),
        "DiskDataset::prepare_write_batch 须返回真实预编码批次"
    );

    {
        let mut tx = ds.begin_write_wait(Duration::from_secs(5)).unwrap();
        let applied = tx
            .apply_prepared_batch(&prepared)
            .expect("apply_prepared_batch");
        assert!(applied, "DiskTx 须命中 PreparedWriteBatch 快路径");
        tx.commit().unwrap();
    }

    // 验证 commit() 返回瞬间 committed 快照与 reifiers_of 同步立即可见
    let rows: Vec<_> = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&g_nn, None, None, None)
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&q_keep));
    assert!(rows.contains(&q_new));
    assert!(!rows.contains(&q_del));
    let reifiers = ds.reifiers_of(&tt).expect("reifiers_of 须支持");
    assert_eq!(
        reifiers,
        vec![reifier.clone()],
        "commit() 发布 committed 快照瞬间 reifiers_of 须同步立即可见"
    );

    // 并发多线程写门外 prepare_write_batch + 组提交落盘
    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for t in 0..8usize {
            let ds = Arc::clone(&ds);
            let barrier = Arc::clone(&barrier);
            let g_nn = g_nn.clone();
            scope.spawn(move || {
                barrier.wait();
                let batch_quads: Vec<Quad> = (0..15usize)
                    .map(|i| quad(&format!("pb-{t}-{i}"), "p", &format!("{i}")))
                    .collect();
                let prep = ds
                    .prepare_write_batch(GraphTarget::Fixed(Some(g_nn.clone())), &[], &batch_quads)
                    .unwrap();
                let mut tx = ds.begin_write_wait(Duration::from_secs(10)).unwrap();
                assert!(tx.apply_prepared_batch(&prep).unwrap());
                tx.commit().unwrap();
            });
        }
    });

    assert_eq!(
        ds.default_graph()
            .unwrap()
            .quads_in_graph(&g_nn, None, None, None)
            .count(),
        2 + 8 * 15
    );

    drop(ds);
    let reopened = DiskDataset::open(dir.path(), 155).unwrap();
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads_in_graph(&g_nn, None, None, None)
            .count(),
        2 + 8 * 15
    );
    assert_eq!(reopened.reifiers_of(&tt).unwrap(), vec![reifier]);
}
