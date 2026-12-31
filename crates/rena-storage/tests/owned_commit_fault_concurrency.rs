#![cfg(feature = "owned-io-fault-tests")]
use rena_rdf::{NamedNode, Quad, Term};
use rena_storage::disk::{OwnedCommitDiagnosticPhase, OwnedCommitFault};
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, WriteTx};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
fn q(name: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new("urn:fence:concurrency")),
        s: Term::NamedNode(NamedNode::new(format!("urn:{name}"))),
        p: NamedNode::new("urn:p"),
        o: Term::NamedNode(NamedNode::new("urn:o")),
    }
}
fn refusal(
    result: Result<(), StorageError>,
    family: &'static str,
    operation: u8,
    expected: &'static str,
) {
    // Only fixture-controlled fixed classifications are emitted. Never dump a
    // StorageError payload/path/RDF value into failure diagnostics.
    let observed = match &result {
        Err(StorageError::Corruption(code))
            if code == "WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE" =>
        {
            "wal_reopen"
        }
        Err(StorageError::Corruption(code)) if code == "OWNED_DIAGNOSTIC_REOPEN_REQUIRED" => {
            "diagnostic_reopen"
        }
        Err(StorageError::Corruption(_)) => "unexpected_corruption",
        Err(_) => "unexpected_error_kind",
        Ok(()) => "unexpected_success",
    };
    eprintln!("owned_fence_refusal family={family} operation={operation} observed={observed}");
    assert!(matches!(result,Err(StorageError::Corruption(ref code))if code==expected),"exact original guard-order refusal failed: family={family} operation={operation} observed={observed}");
}

#[test]
fn actual_mutation_waiter_passes_entry_gate_then_commit_lock_recheck_preserves_durable_unapplied_wal(
) {
    // Each real mutation method has its own real race, not an API-surface grep.
    for operation in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let data = Arc::new(DiskDataset::open(dir.path(), 994).unwrap());
        let original = q("original");
        let one = q("durable-one");
        let two = q("durable-two");
        let mut tx = data.begin_write().unwrap();
        tx.insert(&original).unwrap();
        tx.commit().unwrap();
        let (durable_tx, durable_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let (entered_tx, entered_rx) = mpsc::channel();
        data.set_owned_commit_phase_hook(Some(Arc::new(move |phase| match phase {
            OwnedCommitDiagnosticPhase::DurableBeforeFence => {
                durable_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            OwnedCommitDiagnosticPhase::MutationEntryLive => {
                entered_tx.send(()).unwrap();
            }
            OwnedCommitDiagnosticPhase::TicketEntryLive => {}
        })))
        .unwrap();
        data.arm_owned_commit_fault(OwnedCommitFault::AfterDurableBeforeApply)
            .unwrap();
        let producer = data.clone();
        let one_for_tx = one.clone();
        let two_for_tx = two.clone();
        let original_for_tx = original.clone();
        let committed = std::thread::spawn(move || {
            let mut tx = producer.begin_write().unwrap();
            tx.remove(&original_for_tx).unwrap();
            tx.insert(&one_for_tx).unwrap();
            tx.insert(&two_for_tx).unwrap();
            tx.commit()
        });
        durable_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let durable_bytes = std::fs::read(dir.path().join("wal.log")).unwrap();
        let waiter = data.clone();
        let attempted = q("forbidden-waiter");
        let waiter_original = original.clone();
        let waiting = std::thread::spawn(move || match operation {
            0 => waiter.checkpoint(),
            1 => waiter.debug_write_committed(&[attempted]),
            2 => waiter.debug_remove_committed(&[waiter_original]),
            _ => waiter.debug_write_uncommitted(&[attempted]),
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(); // actual method already checked Live; producer still owns real commit lock
        release_tx.send(()).unwrap();
        assert!(
            matches!(committed.join().unwrap(),Err(StorageError::Corruption(ref code))if code=="OWNED_DIAGNOSTIC_DURABLE_CRASH_WINDOW")
        );
        let expected = if operation == 3 {
            "OWNED_DIAGNOSTIC_REOPEN_REQUIRED"
        } else {
            "WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE"
        };
        // debug-uncommitted's feature-only locked diagnostic gate precedes
        // its normal WAL gate; the other three original mutation methods
        // check the WAL gate first after the authoritative commit lock.
        refusal(waiting.join().unwrap(), "mutation", operation, expected);
        assert!(
            std::fs::read(dir.path().join("wal.log")).unwrap() == durable_bytes,
            "waiting mutation may not append/truncate any durable WAL byte after original fence"
        );
        data.set_owned_commit_phase_hook(None).unwrap();
        assert_eq!(
            Arc::strong_count(&data),
            1,
            "both actual threads really joined"
        );
        drop(data);
        let recovered = DiskDataset::open(dir.path(), 994).unwrap();
        let rows: Vec<_> = recovered
            .default_graph()
            .unwrap()
            .quads_in_graph(&NamedNode::new("urn:fence:concurrency"), None, None, None)
            .collect();
        assert!(
            rows.len() == 2
                && rows.contains(&one)
                && rows.contains(&two)
                && !rows.contains(&original),
            "true samepath cold atomic durable replay survives the real mutation race"
        );
    }
}

#[test]
fn actual_ticket_waiters_crossing_durable_fence_cannot_read_or_release_original_pin_or_create_new_ticket(
) {
    for operation in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let data = Arc::new(DiskDataset::open(dir.path(), 995).unwrap());
        let mut tx = data.begin_write().unwrap();
        tx.insert(&q("old")).unwrap();
        tx.commit().unwrap();
        let ticket = data.pin_snapshot().unwrap();
        let (durable_tx, durable_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let (entered_tx, entered_rx) = mpsc::channel();
        data.set_owned_commit_phase_hook(Some(Arc::new(move |phase| match phase {
            OwnedCommitDiagnosticPhase::DurableBeforeFence => {
                durable_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            OwnedCommitDiagnosticPhase::TicketEntryLive => {
                entered_tx.send(()).unwrap();
            }
            _ => {}
        })))
        .unwrap();
        data.arm_owned_commit_fault(OwnedCommitFault::AfterDurableBeforeApply)
            .unwrap();
        let producer = data.clone();
        let committed = std::thread::spawn(move || {
            let mut tx = producer.begin_write().unwrap();
            tx.insert(&q("new")).unwrap();
            tx.commit()
        });
        durable_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let bytes = std::fs::read(dir.path().join("wal.log")).unwrap();
        let waiter = data.clone();
        let waiting = std::thread::spawn(move || match operation {
            0 => waiter.default_graph().map(|_| ()),
            1 => waiter.pin_snapshot().map(|_| ()),
            2 => waiter.read_pinned(ticket.id).map(|_| ()),
            _ => waiter.release_pinned(ticket.id),
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        release_tx.send(()).unwrap();
        assert!(
            matches!(committed.join().unwrap(),Err(StorageError::Corruption(ref code))if code=="OWNED_DIAGNOSTIC_DURABLE_CRASH_WINDOW")
        );
        // All four existing ticket methods run the locked diagnostic gate
        // before their final ordinary WAL/snapshot/registry observations.
        refusal(
            waiting.join().unwrap(),
            "ticket",
            operation,
            "OWNED_DIAGNOSTIC_REOPEN_REQUIRED",
        );
        assert_eq!(
            data.pinned_count(),
            1,
            "waiting release cannot manufacture original ticket retirement after durable fence"
        );
        assert!(std::fs::read(dir.path().join("wal.log")).unwrap() == bytes);
        data.set_owned_commit_phase_hook(None).unwrap();
        assert_eq!(Arc::strong_count(&data), 1);
        drop(data);
        let recovered = DiskDataset::open(dir.path(), 995).unwrap();
        assert_eq!(recovered.pinned_count(), 0);
        assert_eq!(
            recovered
                .default_graph()
                .unwrap()
                .quads_in_graph(&NamedNode::new("urn:fence:concurrency"), None, None, None)
                .count(),
            2
        );
    }
}
