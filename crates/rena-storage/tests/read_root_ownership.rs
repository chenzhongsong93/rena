//! Actual Arc-root foundation only. Every cohort explicitly denies dictionary
//! reclamation; exported value/index clones, standalone IDs and WAL remain OPEN.
use rena_rdf::{triple_term::TripleTerm, Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, WriteTx};
use std::{
    sync::{mpsc, Arc},
    time::Duration,
};
fn row(value: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(NamedNode::new("urn:root:subject")),
        NamedNode::new("urn:root:predicate"),
        Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new("urn:quoted:subject")),
            NamedNode::new("urn:quoted:p"),
            Term::Literal(Literal {
                lexical: value.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ))),
    )
}
fn replace(dataset: &DiskDataset, old: Option<&Quad>, next: &Quad) {
    let mut tx = dataset.begin_write().unwrap();
    if let Some(old) = old {
        tx.remove(old).unwrap();
    }
    tx.insert(next).unwrap();
    tx.commit().unwrap();
}
#[test]
fn default_constructor_has_no_tracking_retainer_or_collector_permission() {
    let directory = tempfile::tempdir().unwrap();
    let d = DiskDataset::open(directory.path(), 821).unwrap();
    replace(&d, None, &row("original"));
    let original = d.debug_snapshot();
    let weak = Arc::downgrade(&original);
    replace(&d, Some(&row("original")), &row("next"));
    drop(original);
    assert!(weak.upgrade().is_none());
    assert!(matches!(
        d.read_root_cohort(),
        Err(StorageError::Unsupported)
    ));
}
#[test]
fn actual_unpinned_graph_export_clone_named_pin_and_active_transaction_base_keep_original_quoted_root_until_real_drop(
) {
    let directory = tempfile::tempdir().unwrap();
    let d = DiskDataset::open_with_read_root_tracking(directory.path(), 822).unwrap();
    let original = row("original全文");
    replace(&d, None, &original);
    let graph = d.default_graph().unwrap();
    let exported = d.debug_snapshot();
    let cloned = exported.clone();
    let weak = Arc::downgrade(&exported);
    let ticket = d.pin_snapshot().unwrap();
    let pinned = d.read_pinned(ticket.id).unwrap();
    let tx = d.begin_write().unwrap();
    assert!(matches!(
        d.read_root_cohort(),
        Err(StorageError::WriteConflict)
    ));
    drop(tx);
    let next = row("next全文");
    replace(&d, Some(&original), &next);
    d.release_pinned(ticket.id).unwrap();
    assert_eq!(d.pinned_count(), 0);
    assert!(graph.quads(None, None, None).collect::<Vec<_>>() == vec![original.clone()]);
    assert!(pinned.quads(None, None, None).collect::<Vec<_>>() == vec![original.clone()]);
    {
        let cohort = d.read_root_cohort().unwrap();
        assert_eq!(cohort.root_count(), 2);
        assert!(cohort.contains_original(&exported) && cohort.contains_original(&cloned));
        assert!(!cohort.dictionary_reclaim_authorized());
    }
    drop(graph);
    drop(pinned);
    drop(cloned);
    {
        let cohort = d.read_root_cohort().unwrap();
        assert_eq!(cohort.root_count(), 2);
        assert!(cohort.contains_original(&exported));
    }
    drop(exported);
    {
        let cohort = d.read_root_cohort().unwrap();
        assert_eq!(cohort.root_count(), 1);
        assert!(cohort.actual_arc_retirements() > 0);
        // Weak is only corroboration AFTER actual try_unwrap retirement proof.
        assert!(weak.upgrade().is_none());
        assert!(!cohort.dictionary_reclaim_authorized());
    }
    let current = d.default_graph().unwrap();
    assert!(current.quads(None, None, None).collect::<Vec<_>>() == vec![next]);
}
#[test]
fn collector_fence_blocks_new_actual_acquisition_but_keeps_existing_arc_clones_same_original() {
    let directory = tempfile::tempdir().unwrap();
    let d = Arc::new(DiskDataset::open_with_read_root_tracking(directory.path(), 823).unwrap());
    replace(&d, None, &row("current"));
    let existing = d.debug_snapshot();
    let cohort = d.read_root_cohort().unwrap();
    let cloned = existing.clone();
    assert!(cohort.contains_original(&cloned));
    let (entered, ready) = mpsc::channel();
    let (returned, done) = mpsc::channel();
    let owner = d.clone();
    let reader = std::thread::spawn(move || {
        entered.send(()).unwrap();
        let graph = owner.default_graph().unwrap();
        assert!(graph.quads(None, None, None).collect::<Vec<_>>() == vec![row("current")]);
        returned.send(()).unwrap();
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(done.recv_timeout(Duration::from_millis(20)).is_err());
    drop(cohort);
    done.recv_timeout(Duration::from_secs(2)).unwrap();
    reader.join().unwrap();
}
#[test]
fn old_raw_snapshot_value_clone_is_not_claimed_registered_or_dictionary_safe() {
    let directory = tempfile::tempdir().unwrap();
    let d = DiskDataset::open_with_read_root_tracking(directory.path(), 824).unwrap();
    replace(&d, None, &row("old"));
    let exported = d.debug_snapshot();
    let raw_value = (*exported).clone();
    let separately_allocated = Arc::new(raw_value);
    drop(exported);
    replace(&d, Some(&row("old")), &row("new"));
    let cohort = d.read_root_cohort().unwrap();
    assert!(!cohort.contains_original(&separately_allocated));
    assert!(!cohort.dictionary_reclaim_authorized());
    // This is an explicit uncovered root contract, never an all-root proof.
}
#[test]
fn default_idle_publication_does_not_leave_unbounded_old_strong_roots_and_managed_drop_retires_exact_old_graph(
) {
    let directory = tempfile::tempdir().unwrap();
    let d = DiskDataset::open_with_read_root_tracking(directory.path(), 825).unwrap();
    for revision in 0..200 {
        let mut tx = d.begin_write().unwrap();
        tx.insert(&row(&format!("{revision}"))).unwrap();
        tx.commit().unwrap();
    }
    {
        let cohort = d.read_root_cohort().unwrap();
        assert_eq!(cohort.root_count(), 1);
        assert!(cohort.actual_arc_retirements() >= 200);
    }
    let old = d.default_graph().unwrap();
    let original = d.debug_snapshot();
    let weak = Arc::downgrade(&original);
    drop(original);
    replace(&d, None, &row("new version"));
    assert!(weak.upgrade().is_some());
    drop(old);
    // The actual managed Graph Drop attempts its exact Arc retirement even
    // before any collector call. No pin count or Weak failure triggers it.
    assert!(weak.upgrade().is_none());
    let cohort = d.read_root_cohort().unwrap();
    assert_eq!(cohort.root_count(), 1);
    assert!(!cohort.dictionary_reclaim_authorized());
}
