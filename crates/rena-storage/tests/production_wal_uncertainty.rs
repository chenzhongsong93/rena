#![cfg(feature = "owned-io-fault-tests")]
use rena_rdf::{NamedNode, Quad, Term};
use rena_storage::wal::OwnedWalIoFault;
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, WriteTx};
fn q(id: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new("urn:uncertain:wal")),
        s: Term::NamedNode(NamedNode::new(format!("urn:{id}"))),
        p: NamedNode::new("urn:p"),
        o: Term::NamedNode(NamedNode::new("urn:o")),
    }
}
#[test]
fn actual_partial_record_io_fences_normal_owner_and_existing_replay_truncates_torn_tail_before_new_append(
) {
    let dir = tempfile::tempdir().unwrap();
    let data = DiskDataset::open(dir.path(), 997).unwrap();
    let original = q("original");
    let mut tx = data.begin_write().unwrap();
    tx.insert(&original).unwrap();
    tx.commit().unwrap();
    let before = std::fs::read(dir.path().join("wal.log")).unwrap();
    data.arm_owned_wal_io_fault(OwnedWalIoFault::PartialNextRecord { prefix_bytes: 7 })
        .unwrap();
    let mut tx = data.begin_write().unwrap();
    tx.insert(&q("failed")).unwrap();
    let error = tx.commit().unwrap_err();
    let StorageError::Io(error) = error else {
        panic!("actual partial physical record write returns Io")
    };
    let observation = data.owned_wal_io_observation().unwrap().unwrap();
    assert_eq!(observation.io_kind, error.kind());
    assert_eq!(observation.actual_prefix_bytes, 7);
    let torn = std::fs::read(dir.path().join("wal.log")).unwrap();
    assert!(torn.len() == before.len() + 7 && torn.starts_with(&before));
    for result in [
        data.begin_write().map(|_| ()),
        data.checkpoint(),
        data.default_graph().map(|_| ()),
    ] {
        assert!(
            matches!(result,Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE"),
            "production recovery flag refuses old-memory publication/truncate"
        );
    }
    drop(data);
    let recovered = DiskDataset::open(dir.path(), 997).unwrap();
    assert!(
        std::fs::read(dir.path().join("wal.log")).unwrap() == before,
        "existing actual open replay physically truncates torn tail at last complete CRC frame"
    );
    let rows: Vec<_> = recovered
        .default_graph()
        .unwrap()
        .quads_in_graph(&NamedNode::new("urn:uncertain:wal"), None, None, None)
        .collect();
    assert!(rows == vec![original]);
    let mut tx = recovered.begin_write().unwrap();
    tx.insert(&q("after-reopen")).unwrap();
    tx.commit().unwrap();
    drop(recovered);
    let second = DiskDataset::open(dir.path(), 997).unwrap();
    assert_eq!(
        second
            .default_graph()
            .unwrap()
            .quads_in_graph(&NamedNode::new("urn:uncertain:wal"), None, None, None)
            .count(),
        2
    );
}
#[test]
fn actual_commit_record_then_pre_sync_io_is_unknown_and_cold_receipt_writes_recover_atomically_without_old_checkpoint_truncate(
) {
    let dir = tempfile::tempdir().unwrap();
    let data = DiskDataset::open(dir.path(), 998).unwrap();
    data.arm_owned_wal_io_fault(OwnedWalIoFault::ActualWriteErrorBeforeSync)
        .unwrap();
    let one = q("instance");
    let two = q("consume-receipt");
    let mut tx = data.begin_write().unwrap();
    tx.insert(&one).unwrap();
    tx.insert(&two).unwrap();
    let error = tx.commit().unwrap_err();
    let StorageError::Io(error) = error else {
        panic!("actual readonly file write returns Io at pre-sync")
    };
    let observed = data.owned_wal_io_observation().unwrap().unwrap();
    assert_eq!(observed.io_kind, error.kind());
    assert!(
        !observed.actual_sync_called,
        "never pretend a real fsync failure occurred"
    );
    let commit_bytes = std::fs::read(dir.path().join("wal.log")).unwrap();
    for result in [
        data.checkpoint(),
        data.begin_write().map(|_| ()),
        data.default_graph().map(|_| ()),
    ] {
        assert!(
            matches!(result,Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE")
        );
    }
    assert!(std::fs::read(dir.path().join("wal.log")).unwrap() == commit_bytes);
    drop(data);
    let recovered = DiskDataset::open(dir.path(), 998).unwrap();
    let rows: Vec<_> = recovered
        .default_graph()
        .unwrap()
        .quads_in_graph(&NamedNode::new("urn:uncertain:wal"), None, None, None)
        .collect();
    assert!(rows.len()==2&&rows.contains(&one)&&rows.contains(&two),"actual visible persisted complete Commit replays coupled records together; not power-loss durability evidence");
}

#[test]
fn complete_failed_batch_partial_commit_cold_new_commit_second_cold_never_publishes_orphan_batch() {
    let dir = tempfile::tempdir().unwrap();
    let data = DiskDataset::open(dir.path(), 999).unwrap();
    let base = q("base");
    let failed = q("failed-complete-batch");
    let later = q("unrelated-later");
    let mut tx = data.begin_write().unwrap();
    tx.insert(&base).unwrap();
    tx.commit().unwrap();
    let committed = data.committed_version();
    data.arm_owned_wal_io_fault(OwnedWalIoFault::PartialCommitRecord { prefix_bytes: 7 })
        .unwrap();
    let mut tx = data.begin_write().unwrap();
    tx.insert(&failed).unwrap();
    assert!(matches!(tx.commit(), Err(StorageError::Io(_))));
    let observation = data.owned_wal_io_observation().unwrap().unwrap();
    assert_eq!(
        observation.stage,
        OwnedWalIoFault::PartialCommitRecord { prefix_bytes: 7 }
    );
    let bytes = std::fs::read(dir.path().join("wal.log")).unwrap();
    drop(data);
    let cold = DiskDataset::open(dir.path(), 999).unwrap();
    assert_eq!(
        cold.committed_version(),
        committed,
        "failed retained identity is never a committed version"
    );
    assert_eq!(
        std::fs::read(dir.path().join("wal.log")).unwrap().len() + 7,
        bytes.len()
    );
    let rows: Vec<_> = cold
        .default_graph()
        .unwrap()
        .quads_in_graph(&NamedNode::new("urn:uncertain:wal"), None, None, None)
        .collect();
    assert!(rows == vec![base.clone()]);
    let mut tx = cold.begin_write().unwrap();
    tx.insert(&later).unwrap();
    tx.commit().unwrap();
    assert!(
        cold.committed_version().unwrap() >= committed.unwrap() + 2,
        "allocation skips original failed complete frame txid"
    );
    drop(cold);
    let second = DiskDataset::open(dir.path(), 999).unwrap();
    let rows: Vec<_> = second
        .default_graph()
        .unwrap()
        .quads_in_graph(&NamedNode::new("urn:uncertain:wal"), None, None, None)
        .collect();
    assert!(
        rows.len() == 2 && rows.contains(&base) && rows.contains(&later) && !rows.contains(&failed),
        "second real cold replay must never merge retained orphan batch with unrelated new Commit"
    );
}
