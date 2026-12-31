#![cfg(feature = "owned-io-fault-tests")]
//! Actual ONE backend file write error vs explicit post-durable crash window.
use rena_rdf::{NamedNode, Quad, Term};
use rena_storage::disk::OwnedCommitFault;
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, WriteTx};
fn q(name: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new("urn:owned:fault:test")),
        s: Term::NamedNode(NamedNode::new(format!("urn:owned:{name}"))),
        p: NamedNode::new("urn:owned:value"),
        o: Term::NamedNode(NamedNode::new("urn:owned:object")),
    }
}
fn rows(d: &DiskDataset) -> Vec<Quad> {
    d.default_graph()
        .unwrap()
        .quads_in_graph(&NamedNode::new("urn:owned:fault:test"), None, None, None)
        .collect()
}
#[test]
fn actual_owned_readonly_wal_write_error_before_first_append_keeps_committed_index_and_other_owner_unchanged(
) {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let da = DiskDataset::open(a.path(), 991).unwrap();
    let db = DiskDataset::open(b.path(), 991).unwrap();
    let original = q("original");
    let added = q("failed-only");
    let mut tx = da.begin_write().unwrap();
    tx.insert(&original).unwrap();
    tx.commit().unwrap();
    let version = da.committed_version();
    let wal = std::fs::read(a.path().join("wal.log")).unwrap();
    da.arm_owned_commit_fault(OwnedCommitFault::BeforeFirstWalAppend)
        .unwrap();
    let mut tx = da.begin_write().unwrap();
    tx.remove(&original).unwrap();
    tx.insert(&added).unwrap();
    let error = tx.commit().unwrap_err();
    let StorageError::Io(error) = error else {
        panic!("actual file write must return concrete backend Io")
    };
    let observation = da.owned_commit_fault_observation().unwrap().unwrap();
    assert_eq!(observation.io_kind, Some(error.kind()));
    assert!(observation.durable_txid.is_none() && observation.requires_reopen);
    assert!(
        matches!(da.default_graph(),Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE")
    );
    assert_eq!(da.committed_version(), version);
    assert!(
        std::fs::read(a.path().join("wal.log")).unwrap() == wal,
        "zero original WAL bytes published before first failing append"
    );
    let mut other = db.begin_write().unwrap();
    other.insert(&q("other-owner")).unwrap();
    other.commit().unwrap();
    assert!(db.owned_commit_fault_observation().unwrap().is_none());
    // Actual original handle is restored, but unknown production owner stays
    // fenced. Only actual owner retirement and samepath replay clears the state.
    assert!(
        matches!(da.begin_write(),Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE")
    );
    assert!(
        matches!(da.checkpoint(),Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE")
    );
    drop(da);
    let recovered = DiskDataset::open(a.path(), 991).unwrap();
    assert!(rows(&recovered) == vec![original]);
    let mut tx = recovered.begin_write().unwrap();
    tx.insert(&added).unwrap();
    tx.commit().unwrap();
    drop(recovered);
    let recovered = DiskDataset::open(a.path(), 991).unwrap();
    assert_eq!(rows(&recovered).len(), 2);
}
#[test]
fn actual_commit_and_sync_then_injected_before_apply_fences_checkpoint_writes_pins_until_real_same_path_replay(
) {
    let dir = tempfile::tempdir().unwrap();
    let data = DiskDataset::open(dir.path(), 991).unwrap();
    let original = q("original");
    let mut tx = data.begin_write().unwrap();
    tx.insert(&original).unwrap();
    tx.commit().unwrap();
    let old = data.committed_version();
    let ticket = data.pin_snapshot().unwrap();
    data.arm_owned_commit_fault(OwnedCommitFault::AfterDurableBeforeApply)
        .unwrap();
    let first = q("atomic-instance");
    let second = q("atomic-consumption-receipt");
    let mut tx = data.begin_write().unwrap();
    tx.remove(&original).unwrap();
    tx.insert(&first).unwrap();
    tx.insert(&second).unwrap();
    assert!(
        matches!(tx.commit(),Err(StorageError::Corruption(ref code))if code=="OWNED_DIAGNOSTIC_DURABLE_CRASH_WINDOW")
    );
    let observed = data.owned_commit_fault_observation().unwrap().unwrap();
    assert!(observed.requires_reopen && observed.io_kind.is_none() && observed.durable_txid > old);
    assert!(data.begin_write().is_err());
    assert!(data.default_graph().is_err());
    assert!(data.checkpoint().is_err());
    assert!(data.read_pinned(ticket.id).is_err());
    assert!(data.release_pinned(ticket.id).is_err());
    // Old original pin/producer ownership is not claimed released by the fault.
    assert_eq!(data.pinned_count(), 1);
    drop(data);
    let recovered = DiskDataset::open(dir.path(), 991).unwrap();
    let rows = rows(&recovered);
    assert!(
        rows.len() == 2
            && rows.contains(&first)
            && rows.contains(&second)
            && !rows.contains(&original),
        "actual durable WAL atomically replays all original coupled writes"
    );
    assert_eq!(recovered.committed_version(), observed.durable_txid);
    assert_eq!(recovered.pinned_count(), 0);
    let mut tx = recovered.begin_write().unwrap();
    tx.insert(&q("after-real-reopen")).unwrap();
    tx.commit().unwrap();
}
