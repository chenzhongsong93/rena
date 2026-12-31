//! Actual original private DiskDataset NodeStore; no default public Arc API.
use super::*;
use rena_rdf::Literal;
fn literal(text: String) -> Term {
    Term::Literal(Literal {
        lexical: text,
        datatype: None,
        lang: None,
        dir: None,
    })
}
fn row(text: String) -> Quad {
    Quad {
        g: Some(NamedNode::new("urn:memo:ledger")),
        s: Term::NamedNode(NamedNode::new("urn:memo:original")),
        p: NamedNode::new("urn:memo:body"),
        o: literal(text),
    }
}
fn bound(nodes: &NodeStore) -> (usize, usize) {
    let (entries, bytes, entry_cap, byte_cap) = nodes.debug_decode_memo_resources().unwrap();
    assert_eq!(entry_cap, 8192);
    assert_eq!(byte_cap, 16 * 1024 * 1024);
    assert!(entries <= entry_cap && bytes <= byte_cap);
    (entries, bytes)
}
#[test]
fn original_unpinned_graph_and_stable_ids_decode_full_old_body_after_large_body_eviction_and_exact_cold_recovery(
) {
    let directory = tempfile::tempdir().unwrap();
    let original = row(format!(
        "{{\"revision\":0,\"body\":\"{}\"}}",
        "x".repeat(60 * 1024)
    ));
    let dataset = DiskDataset::open(directory.path(), 812).unwrap();
    let mut tx = dataset.begin_write().unwrap();
    tx.insert(&original).unwrap();
    tx.commit().unwrap();
    let old = dataset.default_graph().unwrap();
    assert_eq!(dataset.pinned_count(), 0); // The actual old Graph is still strong.
    assert!(
        old.quads_in_graph(&NamedNode::new("urn:memo:ledger"), None, None, None)
            .collect::<Vec<_>>()
            == vec![original.clone()]
    );
    let nodes = Arc::clone(&dataset.nodes);
    let old_id = nodes.lookup(&original.o).unwrap();
    let mut current = original.clone();
    // Stay below the existing WAL DictEntry u16 limit while still retaining
    // more than 20 MiB of distinct historical bodies across real commits.
    for revision in 1..=360 {
        let next = row(format!(
            "{{\"revision\":{revision},\"body\":\"{}\"}}",
            "y".repeat(60 * 1024)
        ));
        let mut tx = dataset.begin_write().unwrap();
        tx.remove(&current).unwrap();
        tx.insert(&next).unwrap();
        tx.commit().unwrap();
        let graph = dataset.default_graph().unwrap();
        assert!(
            graph
                .quads_in_graph(&NamedNode::new("urn:memo:ledger"), None, None, None)
                .collect::<Vec<_>>()
                == vec![next.clone()]
        );
        bound(&nodes);
        current = next;
    }
    let current_id = nodes.lookup(&current.o).unwrap();
    assert!(nodes.lookup(&original.o) == Some(old_id));
    assert!(nodes.decode_to_term(old_id).unwrap() == Some(original.o.clone()));
    assert!(
        old.quads_in_graph(&NamedNode::new("urn:memo:ledger"), None, None, None)
            .collect::<Vec<_>>()
            == vec![original.clone()]
    );
    assert_eq!(dataset.pinned_count(), 0);
    bound(&nodes);
    let original_version = dataset.committed_version();
    dataset.checkpoint().unwrap();
    let string_bytes = std::fs::metadata(directory.path().join("str_store.dat"))
        .unwrap()
        .len();
    // Successful cache eviction deliberately preserves all dictionary text.
    assert!(string_bytes > 16 * 1024 * 1024);
    drop(old);
    drop(nodes);
    drop(dataset);
    // Every original Dataset/Graph/NodeStore owner above is gone first.
    let cold = DiskDataset::open(directory.path(), 812).unwrap();
    assert_eq!(cold.committed_version(), original_version);
    let nodes = Arc::clone(&cold.nodes);
    assert!(
        nodes.lookup(&original.o) == Some(old_id) && nodes.lookup(&current.o) == Some(current_id)
    );
    assert!(nodes.decode_to_term(old_id).unwrap() == Some(original.o.clone()));
    let graph = cold.default_graph().unwrap();
    assert!(
        graph
            .quads_in_graph(&NamedNode::new("urn:memo:ledger"), None, None, None)
            .collect::<Vec<_>>()
            == vec![current]
    );
    assert_eq!(
        std::fs::metadata(directory.path().join("str_store.dat"))
            .unwrap()
            .len(),
        string_bytes
    );
    bound(&nodes);
}
