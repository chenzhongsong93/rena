//! Unit storage regression: dataset-fixes design §5/§7 inventory and durability.
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, StorageError, WriteTx};

fn name(s: &str) -> NamedNode {
    NamedNode::new(format!("urn:{s}"))
}
fn quad(g: &str) -> Quad {
    Quad {
        g: Some(name(g)),
        s: Term::NamedNode(name("s")),
        p: name("p"),
        o: Term::NamedNode(name("o")),
    }
}
fn identities<D: Dataset>(ds: &D) -> Vec<NamedNode> {
    ds.default_graph().unwrap().named_graphs().collect()
}

fn lifecycle<D: Dataset>(ds: &D) {
    let mut tx = ds.begin_write().unwrap();
    assert!(tx.create_graph(&name("empty")).unwrap());
    assert!(!tx.create_graph(&name("empty")).unwrap());
    tx.commit().unwrap();
    assert_eq!(identities(ds), vec![name("empty")]);
    let mut abandoned = ds.begin_write().unwrap();
    abandoned.drop_graph(&name("empty")).unwrap();
    abandoned.create_graph(&name("abandoned")).unwrap();
    assert_eq!(
        ds.default_graph()
            .unwrap()
            .named_graph_exists(&name("empty")),
        Some(true)
    );
    assert_eq!(
        ds.default_graph()
            .unwrap()
            .named_graph_exists(&name("abandoned")),
        Some(false)
    );
    drop(abandoned);
    assert_eq!(identities(ds), vec![name("empty")]);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("implicit")).unwrap();
    tx.commit().unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.remove(&quad("implicit")).unwrap();
    tx.commit().unwrap();
    let names = identities(ds);
    assert!(names.contains(&name("empty")) && names.contains(&name("implicit")));
    let mut tx = ds.begin_write().unwrap();
    assert!(tx.drop_graph(&name("implicit")).unwrap());
    assert!(!tx.drop_graph(&name("missing")).unwrap());
    tx.commit().unwrap();
    assert_eq!(identities(ds), vec![name("empty")]);
}

#[test]
fn disk_and_memory_transactional_empty_identity() {
    lifecycle(&MemoryDataset::new(0));
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    lifecycle(&ds);
    drop(ds);
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    assert_eq!(identities(&ds), vec![name("empty")]);
    ds.checkpoint().unwrap();
    drop(ds);
    assert_eq!(
        identities(&DiskDataset::open(dir.path(), 0).unwrap()),
        vec![name("empty")]
    );
}

#[test]
fn last_quad_deletion_identity_survives_wal_and_checkpoint_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("last")).unwrap();
    tx.commit().unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.remove(&quad("last")).unwrap();
    tx.commit().unwrap();
    drop(ds);
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    assert_eq!(identities(&ds), vec![name("last")]);
    assert!(ds
        .default_graph()
        .unwrap()
        .physical_quads(0)
        .unwrap()
        .is_empty());
    ds.checkpoint().unwrap();
    drop(ds);
    assert_eq!(
        identities(&DiskDataset::open(dir.path(), 0).unwrap()),
        vec![name("last")]
    );
}

#[test]
fn pinned_and_old_read_view_keep_same_registry_and_quads() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.create_graph(&name("a")).unwrap();
    tx.insert(&quad("b")).unwrap();
    tx.commit().unwrap();
    let pin = ds.pin_snapshot().unwrap();
    let original = ds.default_graph().unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.drop_graph(&name("a")).unwrap();
    tx.drop_graph(&name("b")).unwrap();
    tx.create_graph(&name("c")).unwrap();
    tx.commit().unwrap();
    for view in [original, ds.read_pinned(pin.id).unwrap()] {
        assert_eq!(view.snapshot_txid(), pin.version);
        assert_eq!(view.complete_named_graphs(2).unwrap().len(), 2);
        assert_eq!(view.physical_quads(1).unwrap(), vec![quad("b")]);
    }
    assert_eq!(identities(&ds), vec![name("c")]);
}

#[test]
fn bounded_export_and_guard_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("a")).unwrap();
    tx.create_graph(&name("b")).unwrap();
    tx.commit().unwrap();
    let view = ds.default_graph().unwrap();
    assert!(view.inventory_complete());
    assert_eq!(view.storage_format(), Some(8));
    assert!(matches!(
        view.complete_named_graphs(1),
        Err(StorageError::ExportLimitExceeded(_))
    ));
    assert!(matches!(
        view.physical_quads(0),
        Err(StorageError::ExportLimitExceeded(_))
    ));
    assert!(matches!(
        view.physical_quads_guarded(10, &mut || Err(StorageError::ExportCancelled)),
        Err(StorageError::ExportCancelled)
    ));
    assert!(matches!(
        MemoryDataset::new(0)
            .default_graph()
            .unwrap()
            .physical_quads(10),
        Err(StorageError::Unsupported)
    ));
}

#[test]
fn legacy_v5_readonly_and_explicit_copy_keep_unknown_provenance() {
    let dir = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(dir.path(), 0, 5, 1, 0, &[quad("a")], &[], false)
        .unwrap();
    let mut wal = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("wal.log"))
        .unwrap();
    use std::io::Write;
    wal.write_all(b"torn tail").unwrap();
    drop(wal);
    let before = directory_bytes(dir.path());
    let legacy = DiskDataset::open_legacy_v5_readonly(dir.path(), 0).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    assert!(!legacy.default_graph().unwrap().inventory_complete());
    assert!(legacy.begin_write().is_err());
    assert_eq!(
        legacy
            .default_graph()
            .unwrap()
            .quads_in_graph(&name("a"), None, None, None)
            .count(),
        1
    );
    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("migrated");
    legacy.copy_legacy_v5_to(&target).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    let migrated = DiskDataset::open(&target, 0).unwrap();
    let view = migrated.default_graph().unwrap();
    assert_eq!(view.storage_format(), Some(8));
    assert!(!view.inventory_complete());
    assert_eq!(identities(&migrated), vec![name("a")]);
    let mut tx = migrated.begin_write().unwrap();
    tx.create_graph(&name("new")).unwrap();
    tx.commit().unwrap();
    drop(migrated);
    assert!(!DiskDataset::open(&target, 0)
        .unwrap()
        .default_graph()
        .unwrap()
        .inventory_complete());
}

fn directory_bytes(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().to_string(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn readonly_v5_refuses_missing_empty_and_wrong_format_without_source_mutation() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    assert!(DiskDataset::open_legacy_v5_readonly(&missing, 0).is_err());
    assert!(!missing.exists());
    let empty = root.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(DiskDataset::open_legacy_v5_readonly(&empty, 0).is_err());
    assert!(directory_bytes(&empty).is_empty());
    let current = root.path().join("current");
    let ds = DiskDataset::open(&current, 0).unwrap();
    ds.checkpoint().unwrap();
    drop(ds);
    let before = directory_bytes(&current);
    assert!(DiskDataset::open_legacy_v5_readonly(&current, 0).is_err());
    assert_eq!(directory_bytes(&current), before);
}

#[test]
fn readonly_v4_missing_optional_stores_and_torn_tail_source_bytes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let default_q = Quad {
        g: None,
        s: Term::NamedNode(name("s")),
        p: name("p"),
        o: Term::NamedNode(name("o")),
    };
    rena_storage::write_legacy_dir_for_tests(dir.path(), 0, 4, 1, 0, &[default_q], &[], false)
        .unwrap();
    let _ = std::fs::remove_file(dir.path().join("tt.dat"));
    let _ = std::fs::remove_file(dir.path().join("rix.dat"));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("str_store.dat"))
        .unwrap();
    file.write_all(b"torn tail").unwrap();
    drop(file);
    let before = directory_bytes(dir.path());
    let source = DiskDataset::open_legacy_v4_readonly(dir.path(), 0).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    let target_root = tempfile::tempdir().unwrap();
    source
        .copy_legacy_to(&target_root.path().join("v8"))
        .unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    let fresh = tempfile::tempdir().unwrap();
    let missing = fresh.path().join("missing");
    assert!(DiskDataset::open_legacy_v4_readonly(&missing, 0).is_err());
    assert!(!missing.exists());
}

#[test]
fn migration_refuses_undecodable_quad_before_creating_target() {
    let dir = tempfile::tempdir().unwrap();
    let default_q = Quad {
        g: None,
        s: Term::NamedNode(name("s")),
        p: name("p"),
        o: Term::NamedNode(name("o")),
    };
    rena_storage::write_legacy_dir_for_tests(dir.path(), 0, 5, 1, 0, &[default_q], &[], false)
        .unwrap();
    let nodes = rena_storage::node::NodeStore::open_legacy_v4(
        dir.path(),
        rena_rdf::encoded::tenant_salt(0),
    )
    .unwrap();
    nodes.remove_term(&Term::NamedNode(name("s"))).unwrap();
    nodes.flush().unwrap();
    drop(nodes);
    let source = DiskDataset::open_legacy_v5_readonly(dir.path(), 0).unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("refused");
    assert!(matches!(
        source.copy_legacy_to(&target),
        Err(StorageError::Corruption(_))
    ));
    assert!(!target.exists());
}

#[test]
fn interrupted_checkpoint_mixed_registry_and_indexes_replay_to_one_state() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("old")).unwrap();
    tx.create_graph(&name("old-empty")).unwrap();
    tx.commit().unwrap();
    ds.checkpoint().unwrap();
    let old = directory_bytes(dir.path());
    let mut tx = ds.begin_write().unwrap();
    tx.drop_graph(&name("old")).unwrap();
    tx.drop_graph(&name("old-empty")).unwrap();
    tx.insert(&quad("new")).unwrap();
    tx.create_graph(&name("new-empty")).unwrap();
    tx.commit().unwrap();
    let wal = std::fs::read(dir.path().join("wal.log")).unwrap();
    let txid = ds.committed_version();
    ds.checkpoint().unwrap();
    drop(ds);
    let new = directory_bytes(dir.path());
    for include_stage1_orphans in [false, true] {
        let interrupted = tempfile::tempdir().unwrap();
        for (file, bytes) in &old {
            std::fs::write(interrupted.path().join(file), bytes).unwrap();
        }
        if include_stage1_orphans {
            for (file, bytes) in &new {
                if !old.contains_key(file) && file != "wal.log" {
                    std::fs::write(interrupted.path().join(file), bytes).unwrap();
                }
            }
        }
        std::fs::write(interrupted.path().join("wal.log"), &wal).unwrap();
        let restored = DiskDataset::open(interrupted.path(), 0).unwrap();
        let view = restored.default_graph().unwrap();
        assert_eq!(view.snapshot_txid(), txid);
        let mut names = view.complete_named_graphs(2).unwrap();
        names.sort();
        assert_eq!(names, vec![name("new"), name("new-empty")]);
        assert_eq!(view.physical_quads(1).unwrap(), vec![quad("new")]);
    }
}

#[test]
fn concurrent_snapshot_registry_and_quads_never_mix_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(DiskDataset::open(dir.path(), 0).unwrap());
    let writer = std::sync::Arc::clone(&ds);
    let worker = std::thread::spawn(move || {
        for i in 0..40 {
            let mut tx = writer.begin_write().unwrap();
            if i > 0 {
                tx.drop_graph(&name(&format!("data{}", i - 1))).unwrap();
                tx.drop_graph(&name(&format!("empty{}", i - 1))).unwrap();
            }
            tx.insert(&quad(&format!("data{i}"))).unwrap();
            tx.create_graph(&name(&format!("empty{i}"))).unwrap();
            tx.commit().unwrap();
        }
    });
    for _ in 0..200 {
        let view = ds.default_graph().unwrap();
        let names = view.complete_named_graphs(2).unwrap();
        let quads = view.physical_quads(1).unwrap();
        if quads.is_empty() {
            assert!(names.is_empty());
        } else {
            let graph = quads[0].g.as_ref().unwrap();
            let suffix = graph.0.strip_prefix("urn:data").unwrap();
            assert_eq!(names.len(), 2);
            assert!(names.contains(graph));
            assert!(names.contains(&name(&format!("empty{suffix}"))));
        }
    }
    worker.join().unwrap();
}

#[cfg(feature = "raft")]
#[test]
fn backup_restore_preserves_empty_graph_and_drop_in_incremental_wal() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.create_graph(&name("empty")).unwrap();
    tx.create_graph(&name("deleted")).unwrap();
    tx.commit().unwrap();
    ds.checkpoint().unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.drop_graph(&name("deleted")).unwrap();
    tx.commit().unwrap();
    let file = dir.path().join("backup.rnbk");
    ds.backup_to(&file).unwrap();
    let restored = tempfile::tempdir().unwrap();
    rena_storage::restore_from_file(&file, restored.path(), None).unwrap();
    let ds = DiskDataset::open(restored.path(), 0).unwrap();
    assert_eq!(identities(&ds), vec![name("empty")]);
    assert!(ds.default_graph().unwrap().inventory_complete());
}

#[cfg(feature = "raft")]
#[test]
fn raft_transaction_codec_apply_restart_and_checkpoint_preserve_registry() {
    let leader_dir = tempfile::tempdir().unwrap();
    let leader = DiskDataset::open(leader_dir.path(), 0).unwrap();
    let mut tx = leader.begin_write().unwrap();
    tx.create_graph(&name("empty")).unwrap();
    tx.insert(&quad("data")).unwrap();
    let (ops, _) = tx.export_txn_ops();
    let bytes = rena_storage::raft::codec::encode_txn_entry(1, &ops).unwrap();
    let decoded = rena_storage::raft::TxnEntryDecoder::decode_ops(&bytes).unwrap();
    let follower_dir = tempfile::tempdir().unwrap();
    let follower = DiskDataset::open(follower_dir.path(), 0).unwrap();
    follower
        .apply_cluster_txn(decoded.txid, &decoded.ops)
        .unwrap();
    follower.checkpoint().unwrap();
    drop(follower);
    let follower = DiskDataset::open(follower_dir.path(), 0).unwrap();
    assert_eq!(
        follower
            .default_graph()
            .unwrap()
            .complete_named_graphs(2)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        follower.default_graph().unwrap().physical_quads(1).unwrap(),
        vec![quad("data")]
    );
}

#[test]
fn readonly_v4_missing_zero_byte_companion_files_migrates_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let default_q = Quad {
        g: None,
        s: Term::NamedNode(name("s")),
        p: name("p"),
        o: Term::NamedNode(name("o")),
    };
    rena_storage::write_legacy_dir_for_tests(
        dir.path(),
        0,
        4,
        1,
        0,
        std::slice::from_ref(&default_q),
        &[],
        false,
    )
    .unwrap();
    let mut removed_zero = Vec::new();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.metadata().unwrap().len() == 0 {
            removed_zero.push(entry.file_name().to_string_lossy().to_string());
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    assert!(
        removed_zero.iter().any(|n| n == "gspo.dat")
            && removed_zero.iter().any(|n| n == "edge_page.dat"),
        "expected unpopulated 0-byte companion files to be pruned, got {removed_zero:?}"
    );
    let before = directory_bytes(dir.path());
    let source = DiskDataset::open_legacy_v4_readonly(dir.path(), 0).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("v8");
    source.copy_legacy_to(&target).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    drop(source);
    let migrated = DiskDataset::open(&target, 0).unwrap();
    let quads: Vec<_> = migrated
        .default_graph()
        .unwrap()
        .quads(None, None, None)
        .collect();
    assert_eq!(quads, vec![default_q]);
}

#[test]
fn readonly_v4_empty_dataset_without_nodes_or_str_store_migrates_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(dir.path(), 0, 4, 0, 0, &[], &[], false).unwrap();
    for name in [
        "graphs.dat",
        "graph_gen.dat",
        "nodes.dat",
        "str_store.dat",
        "tt.dat",
        "rix.dat",
        "wal.log",
        "spo.dat",
        "pos.dat",
        "osp.dat",
        "gspo.dat",
        "gosp.dat",
        "ifa_out.dat",
        "ifa_in.dat",
        "edge_page.dat",
        "vertex_offset.dat",
    ] {
        let _ = std::fs::remove_file(dir.path().join(name));
    }
    let before = directory_bytes(dir.path());
    assert_eq!(
        before.keys().cloned().collect::<Vec<_>>(),
        vec!["superblock.dat"]
    );
    let source = DiskDataset::open_legacy_v4_readonly(dir.path(), 0).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("v8-empty");
    source.copy_legacy_to(&target).unwrap();
    assert_eq!(directory_bytes(dir.path()), before);
    drop(source);
    let migrated = DiskDataset::open(&target, 0).unwrap();
    assert_eq!(
        migrated
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .count(),
        0
    );
}

#[test]
fn readonly_v4_missing_nonempty_index_fails_closed_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let default_q = Quad {
        g: None,
        s: Term::NamedNode(name("s")),
        p: name("p"),
        o: Term::NamedNode(name("o")),
    };
    rena_storage::write_legacy_dir_for_tests(dir.path(), 0, 4, 1, 0, &[default_q], &[], false)
        .unwrap();
    std::fs::remove_file(dir.path().join("spo.dat")).unwrap();
    let before = directory_bytes(dir.path());
    let err = DiskDataset::open_legacy_v4_readonly(dir.path(), 0)
        .err()
        .expect("missing non-empty spo.dat must fail closed");
    assert!(
        matches!(err, StorageError::Corruption(_)),
        "expected StorageError::Corruption, got {err:?}"
    );
    assert_eq!(directory_bytes(dir.path()), before);
}
