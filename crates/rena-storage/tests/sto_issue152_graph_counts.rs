//! Issue #152 Phase 1 TDD：Graph::count_graph_triples、O(1) DiskGraph::len 与 H5 错误传播。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, StorageError, WriteTx,
};
use std::io::{Read, Seek, SeekFrom, Write};

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("urn:test:i152:{local}"))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn verify_counts_on_dataset<D: Dataset>(ds: &D) {
    let g_empty = ds.default_graph().unwrap();
    assert_eq!(g_empty.len(), 0);
    assert_eq!(g_empty.count_graph_triples(None), Some(0));

    let g1 = nn("graph-one");
    let g2 = nn("graph-empty");
    let g_unseen = nn("graph-unseen");

    let mut tx = ds.begin_write().unwrap();
    assert!(tx.create_graph(&g2).unwrap());
    for i in 0..3 {
        tx.insert(&Quad {
            g: None,
            s: Term::NamedNode(nn(&format!("s{i}"))),
            p: nn("p-default"),
            o: lit(&format!("v{i}")),
        })
        .unwrap();
    }
    for i in 0..2 {
        tx.insert(&Quad {
            g: Some(g1.clone()),
            s: Term::NamedNode(nn(&format!("ns{i}"))),
            p: nn("p-named"),
            o: lit(&format!("nv{i}")),
        })
        .unwrap();
    }
    tx.commit().unwrap();

    let snap = ds.default_graph().unwrap();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap.count_graph_triples(None), Some(3));
    assert_eq!(snap.count_graph_triples(Some(&g1)), Some(2));
    assert_eq!(snap.count_graph_triples(Some(&g2)), Some(0));
    assert_eq!(snap.count_graph_triples(Some(&g_unseen)), Some(0));

    let g1_gen_before_drop = snap.graph_generation(Some(&g1)).unwrap();
    assert!(g1_gen_before_drop > 0);

    let mut tx_drop = ds.begin_write().unwrap();
    assert!(tx_drop.drop_graph(&g1).unwrap());
    tx_drop.commit().unwrap();

    let snap_after = ds.default_graph().unwrap();
    assert_eq!(snap_after.count_graph_triples(Some(&g1)), Some(0));
    assert!(
        snap_after.graph_generation(Some(&g1)).unwrap() > g1_gen_before_drop,
        "DROP GRAPH 仍须保留递增后的 generation（防 ABA）"
    );
    assert_eq!(snap_after.len(), 3);
    assert_eq!(snap_after.count_graph_triples(None), Some(3));
    assert!(snap_after.take_scan_error().is_none());
}

#[test]
fn count_graph_triples_and_len_match_across_disk_and_memory() {
    let mem = MemoryDataset::new(1);
    verify_counts_on_dataset(&mem);

    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 1).unwrap();
    verify_counts_on_dataset(&disk);
}

#[test]
fn disk_graph_len_matches_exact_count_after_delete_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    {
        let disk = DiskDataset::open(dir.path(), 1).unwrap();
        let mut tx = disk.begin_write().unwrap();
        for i in 0..10 {
            tx.insert(&Quad {
                g: None,
                s: Term::NamedNode(nn(&format!("ds{i}"))),
                p: nn("p"),
                o: lit("val"),
            })
            .unwrap();
        }
        tx.commit().unwrap();

        let mut tx2 = disk.begin_write().unwrap();
        for i in 0..4 {
            tx2.remove(&Quad {
                g: None,
                s: Term::NamedNode(nn(&format!("ds{i}"))),
                p: nn("p"),
                o: lit("val"),
            })
            .unwrap();
        }
        tx2.commit().unwrap();
        disk.checkpoint().unwrap();

        let g = disk.default_graph().unwrap();
        let actual = g.quads(None, None, None).count();
        assert_eq!(actual, 6);
        assert_eq!(g.len(), actual);
        assert_eq!(g.count_graph_triples(None), Some(actual));
    }

    let reopened = DiskDataset::open(dir.path(), 1).unwrap();
    let g = reopened.default_graph().unwrap();
    assert_eq!(g.len(), 6);
    assert_eq!(g.count_graph_triples(None), Some(6));
}

#[test]
fn disk_pred_ord_to_term_id_propagates_cold_page_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(
        dir.path(),
        1,
        DiskOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
            enable_ifa: false,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let p = nn("long-predicate-for-cold-read");
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        g: None,
        s: Term::NamedNode(nn("s-cold")),
        p: p.clone(),
        o: lit("o-cold"),
    })
    .unwrap();
    tx.commit().unwrap();
    ds.checkpoint().unwrap();

    let g_ok = ds.default_graph().unwrap();
    let (_gid, p_ord) = match g_ok.resolve_graph_pred_ids(None, &p) {
        rena_storage::ResolvedGraphPred::Found(gid, p_ord) => (gid, p_ord),
        other => panic!("unexpected resolve_graph_pred_ids result: {other:?}"),
    };
    assert!(g_ok.pred_ord_to_term_id(p_ord).unwrap().is_some());

    // 破坏 nodes.dat 尾部字节后清理缓存，验证 pred_ord_to_term_id 显式报错而非静默返回 Ok(None)
    ds.debug_nodes().debug_clear_caches().unwrap();
    let nodes_path = dir.path().join("nodes.dat");
    let len = std::fs::metadata(&nodes_path).unwrap().len();
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&nodes_path)
        .unwrap();
    f.seek(SeekFrom::Start(len - 8)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(len - 8)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();

    let g_bad = ds.default_graph().unwrap();
    let res = g_bad.pred_ord_to_term_id(p_ord);
    assert!(
        matches!(res, Err(StorageError::Corruption(_))),
        "expected Corruption error on corrupted nodes.dat, got {res:?}"
    );
}
