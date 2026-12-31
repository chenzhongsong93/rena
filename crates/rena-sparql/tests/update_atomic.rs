use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::parser::parse_update;
use rena_sparql::update_atomic::{
    execute_update_atomic, AtomicUpdateError, AtomicUpdateLimits, OverlayGraph,
};
use rena_sparql::QueryError;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};

fn no_hook(_tx: &mut dyn WriteTx, _del: &[Quad], _ins: &[Quad]) -> Result<(), QueryError> {
    Ok(())
}

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

#[test]
fn atomic_update_commits_multiple_ops_in_single_version_bump() {
    let ds = MemoryDataset::new(0);
    let initial = parse_update("INSERT DATA { <http://ex/s0> <http://ex/p> \"old\" . }").unwrap();
    execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &initial,
        Some(0),
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap();
    assert_eq!(ds.committed_version(), Some(1));

    let upd = parse_update(
        "DELETE DATA { <http://ex/s0> <http://ex/p> \"old\" . } ;
         INSERT DATA { <http://ex/s1> <http://ex/p> \"v1\" . } ;
         INSERT DATA { <http://ex/s2> <http://ex/p> \"v2\" . }",
    )
    .unwrap();
    execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &upd,
        Some(1),
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap();

    // 全部 3 个操作应在同一个 WriteTx 中提交：版本号只递增 1（1 -> 2）
    assert_eq!(ds.committed_version(), Some(2));
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 2);
    assert!(g
        .quads(Some(&Term::NamedNode(nn("http://ex/s0"))), None, None)
        .next()
        .is_none());
    assert!(g
        .quads(Some(&Term::NamedNode(nn("http://ex/s1"))), None, None)
        .next()
        .is_some());
    assert!(g
        .quads(Some(&Term::NamedNode(nn("http://ex/s2"))), None, None)
        .next()
        .is_some());
}

#[test]
fn atomic_update_rolls_back_first_op_when_second_op_fails_on_mem_and_disk() {
    fn assert_rollback<D: Dataset>(ds: &D) {
        let seed = parse_update("CREATE GRAPH <http://ex/existing>").unwrap();
        execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
            ds,
            &seed,
            None,
            AtomicUpdateLimits::default(),
            None,
            &mut no_hook,
        )
        .unwrap();
        let ver_before = ds.committed_version();

        // op1 插入默认图与命名图，op2 因无 SILENT 重复 CREATE GRAPH 失败
        let failing = parse_update(
            "INSERT DATA { <http://ex/orphan> <http://ex/p> \"should-rollback\" . } ;
             CREATE GRAPH <http://ex/existing>",
        )
        .unwrap();
        let err =
            execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
                ds,
                &failing,
                None,
                AtomicUpdateLimits::default(),
                None,
                &mut no_hook,
            )
            .unwrap_err();
        assert!(matches!(err, AtomicUpdateError::Query(_)));
        assert_eq!(ds.committed_version(), ver_before);
        let g = ds.default_graph().unwrap();
        assert_eq!(g.len(), 0);
        assert!(g
            .quads(Some(&Term::NamedNode(nn("http://ex/orphan"))), None, None)
            .next()
            .is_none());
    }

    assert_rollback(&MemoryDataset::new(0));
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 0).unwrap();
    assert_rollback(&disk);
}

#[test]
fn atomic_update_enforces_expected_version_and_pre_commit_validation() {
    let ds = MemoryDataset::new(0);
    let seed = parse_update("INSERT DATA { <http://ex/a> <http://ex/p> \"1\" . }").unwrap();
    execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &seed,
        Some(0),
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap();
    assert_eq!(ds.committed_version(), Some(1));

    // 版本冲突（expected=0 vs actual=1）必须零写入
    let conflict = parse_update("INSERT DATA { <http://ex/b> <http://ex/p> \"2\" . }").unwrap();
    let err = execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &conflict,
        Some(0),
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        AtomicUpdateError::VersionConflict {
            expected: 0,
            actual: Some(1)
        }
    ));
    assert_eq!(ds.committed_version(), Some(1));
    assert_eq!(ds.default_graph().unwrap().len(), 1);

    // pre_commit 在叠层全量执行后看到新三元组；若校验拒绝则整批回滚
    let batch = parse_update(
        "INSERT DATA { <http://ex/b> <http://ex/p> \"2\" . } ;
         INSERT DATA { <http://ex/c> <http://ex/p> \"3\" . }",
    )
    .unwrap();
    let mut reject = |g: &OverlayGraph<'_, _>| -> Result<(), String> {
        assert_eq!(g.len(), 3, "提交前校验必须看到合并后的完整叠层状态");
        Err("rejected by shacl gate".to_string())
    };
    let err = execute_update_atomic(
        &ds,
        &batch,
        Some(1),
        AtomicUpdateLimits::default(),
        Some(&mut reject),
        &mut no_hook,
    )
    .unwrap_err();
    assert!(
        matches!(err, AtomicUpdateError::ValidationFailed(ref m) if m == "rejected by shacl gate")
    );
    assert_eq!(ds.committed_version(), Some(1));
    assert_eq!(ds.default_graph().unwrap().len(), 1);
}

#[test]
fn atomic_update_enforces_limits_and_graph_drop_recreate_net_diff() {
    let ds = MemoryDataset::new(0);
    let seed = parse_update(
        "INSERT DATA { GRAPH <http://ex/g1> { <http://ex/s1> <http://ex/p> \"old\" . } }",
    )
    .unwrap();
    execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &seed,
        None,
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap();

    // max_operations 超限拒绝
    let too_many_ops = parse_update(
        "INSERT DATA { <http://ex/1> <http://ex/p> \"1\" . } ;
         INSERT DATA { <http://ex/2> <http://ex/p> \"2\" . }",
    )
    .unwrap();
    let err = execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &too_many_ops,
        None,
        AtomicUpdateLimits {
            max_operations: 1,
            max_overlay_quads: 100,
        },
        None,
        &mut no_hook,
    )
    .unwrap_err();
    assert!(matches!(err, AtomicUpdateError::LimitExceeded(_)));

    // max_overlay_quads 超限拒绝
    let err = execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &too_many_ops,
        None,
        AtomicUpdateLimits {
            max_operations: 10,
            max_overlay_quads: 1,
        },
        None,
        &mut no_hook,
    )
    .unwrap_err();
    assert!(matches!(err, AtomicUpdateError::LimitExceeded(_)));

    // 同一批内 DROP -> INSERT 到同一图，净差分正确落地
    let drop_then_reinsert = parse_update(
        "DROP GRAPH <http://ex/g1> ;
         INSERT DATA { GRAPH <http://ex/g1> { <http://ex/s2> <http://ex/p> \"new\" . } }",
    )
    .unwrap();
    execute_update_atomic::<_, fn(&OverlayGraph<'_, _>) -> Result<(), String>, String>(
        &ds,
        &drop_then_reinsert,
        None,
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
    )
    .unwrap();

    let g = ds.default_graph().unwrap();
    let g1 = nn("http://ex/g1");
    assert_eq!(g.named_graph_exists(&g1), Some(true));
    let quads: Vec<Quad> = g.quads_in_graph(&g1, None, None, None).collect();
    assert_eq!(quads.len(), 1);
    assert_eq!(quads[0].s, Term::NamedNode(nn("http://ex/s2")));
}

#[test]
fn materialize_ground_data_strips_bnode_prefix_for_valid_rdf_serialization() {
    use rena_rdf::serializer::{nquads_star::NQuadsStarSerializer, RdfSerializer};
    use rena_sparql::ast::{PredicatePat, QuadPat, TermPat, TriplePat};
    use rena_sparql::update::materialize_ground_data;

    let qp = QuadPat {
        g: Some(TermPat::Iri("http://ex/shapes".into())),
        triple: TriplePat {
            s: TermPat::Iri("http://ex/PersonShape".into()),
            p: PredicatePat::Iri("http://www.w3.org/ns/shacl#property".into()),
            o: TermPat::BlankNode("_:b42-gen1".into()),
        },
    };
    let quads = materialize_ground_data(&[qp], true).unwrap();
    assert_eq!(quads.len(), 1);
    let Term::BlankNode(label) = &quads[0].o else {
        panic!("expected BlankNode, got {:?}", quads[0].o);
    };
    assert!(
        !label.starts_with("__"),
        "freshened bnode label must not start with '__' -> {label}"
    );
    assert!(
        !label.contains(':'),
        "freshened bnode label must not contain ':' -> {label}"
    );
    let mut out = Vec::new();
    NQuadsStarSerializer
        .serialize(&mut quads.into_iter(), &mut out)
        .unwrap();
    let s = String::from_utf8(out).unwrap();
    assert!(!s.contains("_:__"), "must not serialize _:__ -> {s}");
    assert!(s.contains("_:bupd_"), "expected valid bupd_ bnode -> {s}");
    let spo = s.trim().strip_suffix(" <http://ex/shapes> .").unwrap();
    let roundtrip = format!("INSERT DATA {{ GRAPH <http://ex/shapes> {{ {spo} . }} }}");
    parse_update(&roundtrip)
        .unwrap_or_else(|e| panic!("direct INSERT DATA round-trip failed: {e}\n{roundtrip}"));
}

#[test]
fn i152_overlay_graph_delta_and_shapes_modified_and_h5_scan_error() {
    use rena_sparql::update_atomic::{execute_update_atomic_with_receipt, AtomicCommitReceipt};
    use rena_storage::StorageError;
    use std::sync::Mutex;

    struct ScanErrorDataset {
        inner: MemoryDataset,
        injected_error: Mutex<Option<String>>,
    }

    struct ScanErrorGraph {
        inner: <MemoryDataset as Dataset>::G,
        injected_error: Option<String>,
    }

    impl Graph for ScanErrorGraph {
        fn quads(
            &self,
            s: Option<&Term>,
            p: Option<&NamedNode>,
            o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.inner.quads(s, p, o)
        }
        fn quads_in_graph(
            &self,
            g: &NamedNode,
            s: Option<&Term>,
            p: Option<&NamedNode>,
            o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.inner.quads_in_graph(g, s, p, o)
        }
        fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
            self.inner.named_graphs()
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn take_scan_error(&self) -> Option<StorageError> {
            self.injected_error
                .as_ref()
                .map(|m| StorageError::Corruption(m.clone()))
        }
    }

    impl Dataset for ScanErrorDataset {
        type G = ScanErrorGraph;
        type Tx = <MemoryDataset as Dataset>::Tx;

        fn tenant(&self) -> rena_storage::TenantId {
            self.inner.tenant()
        }
        fn default_graph(&self) -> Result<Self::G, StorageError> {
            Ok(ScanErrorGraph {
                inner: self.inner.default_graph()?,
                injected_error: self.injected_error.lock().unwrap().take(),
            })
        }
        fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
            self.inner.begin_write()
        }
        fn committed_version(&self) -> Option<u64> {
            self.inner.committed_version()
        }
    }

    // 1) H5 take_scan_error propagation through OverlayGraph
    let fault_ds = ScanErrorDataset {
        inner: MemoryDataset::new(0),
        injected_error: Mutex::new(Some("injected overlay scan fault".into())),
    };
    let noop_upd = parse_update("INSERT DATA { <http://ex/s> <http://ex/p> \"v\" . }").unwrap();
    let mut saw_error = None;
    let mut check_err = |overlay: &OverlayGraph<'_, ScanErrorGraph>| -> Result<(), String> {
        saw_error = overlay.take_scan_error().map(|e| e.to_string());
        Err("abort before commit".into())
    };
    let _ = execute_update_atomic_with_receipt(
        &fault_ds,
        &noop_upd,
        None,
        AtomicUpdateLimits::default(),
        Some(&mut check_err),
        &mut no_hook,
        None,
        None,
    );
    assert!(
        saw_error
            .as_deref()
            .is_some_and(|m| m.contains("injected overlay scan fault")),
        "OverlayGraph::take_scan_error must forward base error, got {saw_error:?}"
    );

    // 2) OverlayGraph::delta_for_graph + shapes_graph_modified + empty CLEAR noop parity
    let ds = MemoryDataset::new(0);
    let seed = parse_update(
        "INSERT DATA {
            <http://ex/a> <http://ex/p> \"1\" .
            GRAPH <http://ex/g1> { <http://ex/x> <http://ex/p> \"g1\" . }
            GRAPH <http://ex/shapes> { <http://ex/S> <http://ex/p> \"sh\" . }
        }",
    )
    .unwrap();
    let r_seed: AtomicCommitReceipt = execute_update_atomic_with_receipt::<
        _,
        fn(&OverlayGraph<'_, _>) -> Result<(), String>,
        String,
    >(
        &ds,
        &seed,
        None,
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
        Some(&nn("http://ex/shapes")),
        None,
    )
    .unwrap();
    assert!(!r_seed.noop);
    assert!(r_seed.exact_txid.is_some());

    // Empty CLEAR of untouched named graph -> noop receipt
    let empty_clear = parse_update("CLEAR SILENT GRAPH <http://ex/never>").unwrap();
    let r_noop = execute_update_atomic_with_receipt::<
        _,
        fn(&OverlayGraph<'_, _>) -> Result<(), String>,
        String,
    >(
        &ds,
        &empty_clear,
        None,
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
        None,
        None,
    )
    .unwrap();
    assert!(r_noop.noop, "empty SILENT CLEAR must preserve noop = true");

    // Default graph edit + net cancellation + shapes unchanged
    let shapes_nn = nn("http://ex/shapes");
    let g1_nn = nn("http://ex/g1");
    let mixed = parse_update(
        "DELETE DATA { <http://ex/a> <http://ex/p> \"1\" . } ;
         INSERT DATA { <http://ex/b> <http://ex/p> \"2\" . <http://ex/temp> <http://ex/p> \"t\" . } ;
         DELETE DATA { <http://ex/temp> <http://ex/p> \"t\" . }",
    )
    .unwrap();
    let mut inspect_mixed = |overlay: &OverlayGraph<'_, _>| -> Result<(), String> {
        assert!(!overlay.shapes_graph_modified(&shapes_nn));
        let d_def = overlay.delta_for_graph(None);
        assert!(!d_def.graph_dropped);
        assert_eq!(d_def.removed.len(), 1);
        assert_eq!(d_def.added.len(), 1);
        assert_eq!(d_def.added[0].0, Term::NamedNode(nn("http://ex/b")));
        assert_eq!(overlay.delta_for_graph(Some(&g1_nn)).added.len(), 0);
        Err("stop before commit".into())
    };
    let _ = execute_update_atomic_with_receipt(
        &ds,
        &mixed,
        None,
        AtomicUpdateLimits::default(),
        Some(&mut inspect_mixed),
        &mut no_hook,
        Some(&shapes_nn),
        None,
    );

    // DROP + INSERT to same graph must STILL flag graph_dropped = true
    let drop_reinsert = parse_update(
        "DROP GRAPH <http://ex/g1> ;
         INSERT DATA { GRAPH <http://ex/g1> { <http://ex/y> <http://ex/p> \"re\" . } }",
    )
    .unwrap();
    let mut inspect_drop_reinsert = |overlay: &OverlayGraph<'_, _>| -> Result<(), String> {
        let d_g1 = overlay.delta_for_graph(Some(&g1_nn));
        assert!(
            d_g1.graph_dropped,
            "DROP + INSERT in same batch must preserve graph_dropped = true"
        );
        assert!(!overlay.shapes_graph_modified(&shapes_nn));
        Err("stop".into())
    };
    let _ = execute_update_atomic_with_receipt(
        &ds,
        &drop_reinsert,
        None,
        AtomicUpdateLimits::default(),
        Some(&mut inspect_drop_reinsert),
        &mut no_hook,
        Some(&shapes_nn),
        Some(&g1_nn),
    );

    // CLEAR NAMED modifies shapes_nn
    let clear_named = parse_update("CLEAR NAMED").unwrap();
    let mut inspect_clear_named = |overlay: &OverlayGraph<'_, _>| -> Result<(), String> {
        assert!(overlay.shapes_graph_modified(&shapes_nn));
        assert!(overlay.delta_for_graph(Some(&shapes_nn)).graph_dropped);
        assert!(!overlay.delta_for_graph(None).graph_dropped);
        Err("stop".into())
    };
    let _ = execute_update_atomic_with_receipt(
        &ds,
        &clear_named,
        None,
        AtomicUpdateLimits::default(),
        Some(&mut inspect_clear_named),
        &mut no_hook,
        Some(&shapes_nn),
        None,
    );
}

#[test]
fn i152_atomic_commit_receipt_exact_txid_and_interleave_degrade() {
    use rena_sparql::update_atomic::execute_update_atomic_with_receipt;
    use rena_storage::StorageError;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Uninterrupted DiskDataset commit produces exact_txid == Some(ver)
    let dir = std::env::temp_dir().join(format!(
        "rena_i152_receipt_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let disk = DiskDataset::open(&dir, 0).unwrap();
        let upd = parse_update("INSERT DATA { <http://ex/d1> <http://ex/p> \"ok\" . }").unwrap();
        let receipt = execute_update_atomic_with_receipt::<
            _,
            fn(&OverlayGraph<'_, _>) -> Result<(), String>,
            String,
        >(
            &disk,
            &upd,
            Some(0),
            AtomicUpdateLimits::default(),
            None,
            &mut no_hook,
            None,
            None,
        )
        .unwrap();
        assert!(!receipt.noop);
        assert!(receipt.exact_txid.is_some());
        assert_eq!(receipt.exact_txid, receipt.committed_version);
        assert_eq!(receipt.target_gen_after, receipt.exact_txid);
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Concurrent interleave after tx.commit() advances post snapshot_txid -> exact_txid degrades to None
    struct InterleavedDataset {
        inner: MemoryDataset,
        interleave_after_commit: AtomicBool,
    }
    struct InterleavedTx<'a> {
        inner: Box<<MemoryDataset as Dataset>::Tx>,
        ds: &'a InterleavedDataset,
    }
    impl WriteTx for InterleavedTx<'_> {
        fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
            self.inner.insert(quad)
        }
        fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
            self.inner.remove(quad)
        }
        fn pending_txid(&self) -> Option<u64> {
            self.inner.pending_txid()
        }
        fn commit(self: Box<Self>) -> Result<(), StorageError> {
            self.inner.commit()?;
            if self
                .ds
                .interleave_after_commit
                .swap(false, Ordering::AcqRel)
            {
                let mut concurrent = self.ds.inner.begin_write()?;
                let _ = concurrent.insert(&Quad::triple(
                    Term::NamedNode(nn("http://ex/other")),
                    nn("http://ex/p"),
                    Term::NamedNode(nn("http://ex/v")),
                ));
                concurrent.commit()?;
            }
            Ok(())
        }
    }
    impl Dataset for InterleavedDataset {
        type G = <MemoryDataset as Dataset>::G;
        type Tx = InterleavedTx<'static>;

        fn tenant(&self) -> rena_storage::TenantId {
            self.inner.tenant()
        }
        fn default_graph(&self) -> Result<Self::G, StorageError> {
            self.inner.default_graph()
        }
        fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
            // SAFETY: lifetime erased only for local synchronous test struct living beyond Tx drop
            let ds_static: &'static InterleavedDataset = unsafe { &*(self as *const _) };
            Ok(Box::new(InterleavedTx {
                inner: self.inner.begin_write()?,
                ds: ds_static,
            }))
        }
        fn committed_version(&self) -> Option<u64> {
            self.inner.committed_version()
        }
    }

    let interleaved = InterleavedDataset {
        inner: MemoryDataset::new(0),
        interleave_after_commit: AtomicBool::new(true),
    };
    let upd = parse_update("INSERT DATA { <http://ex/s1> <http://ex/p> \"1\" . }").unwrap();
    let receipt = execute_update_atomic_with_receipt::<
        _,
        fn(&OverlayGraph<'_, _>) -> Result<(), String>,
        String,
    >(
        &interleaved,
        &upd,
        Some(0),
        AtomicUpdateLimits::default(),
        None,
        &mut no_hook,
        None,
        None,
    )
    .unwrap();
    assert!(!receipt.noop);
    assert_eq!(
        receipt.exact_txid, None,
        "interleaved commit advancing post snapshot_txid must clear exact_txid to None"
    );
}
