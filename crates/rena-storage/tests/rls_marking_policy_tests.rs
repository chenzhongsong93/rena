// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-001..006 (T-05)
// 覆盖:§dataset-storage#RENA-STORE-RLS-01 RLS-L1-001..006 (T-05)

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::rls::{
    parse_marking_header_value, CompiledMarkingMask, CompiledResourceRequirement,
    CompiledSnapshotFilter, PrincipalMarkings, RlsFilteredDataset, RlsFilteredGraph,
    RlsPrincipalTier,
};
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, StorageError, WriteTx,
};
use std::collections::BTreeSet;
use std::sync::Arc;

struct TestFilter {
    hidden_graph: String,
    hidden_pred: String,
}

impl CompiledSnapshotFilter for TestFilter {
    fn is_graph_visible(&self, graph_iri: Option<&str>) -> bool {
        graph_iri != Some(self.hidden_graph.as_str())
    }

    fn is_graph_uniformly_visible(&self, _graph_iri: Option<&str>) -> bool {
        false
    }

    fn is_quad_visible(&self, graph_iri: Option<&str>, quad: &Quad) -> bool {
        self.is_graph_visible(graph_iri) && quad.p.0 != self.hidden_pred
    }
}

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-001 (T-05)
#[test]
fn rls_l1_001_compiled_marking_mask_lo_and_overflow_ops() {
    let mut a = CompiledMarkingMask::default();
    let mut b = CompiledMarkingMask::default();
    assert!(a.is_empty());

    a.insert_bit(0);
    a.insert_bit(127);
    a.insert_bit(128);
    a.insert_bit(300);
    assert!(!a.is_empty());

    b.insert_bit(127);
    assert!(a.intersects(&b));
    assert!(b.is_subset_of(&a));
    assert!(!a.is_subset_of(&b));

    let mut c = CompiledMarkingMask::default();
    c.insert_bit(300);
    assert!(a.intersects(&c));
    assert!(c.is_subset_of(&a));
    assert!(!b.intersects(&c));

    b.union_with(&c);
    assert!(b.intersects(&c));
    assert!(b.is_subset_of(&a));

    let mut d = CompiledMarkingMask::default();
    d.insert_bit(512);
    assert!(!a.intersects(&d));
    assert!(!d.is_subset_of(&a));
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-002 (T-05)
#[test]
fn rls_l1_002_explicit_deny_precedes_system_admin_and_conjunctive_allow() {
    let mut req = CompiledResourceRequirement::default();
    req.required_allow.insert_bit(1); // REGION_EAST
    req.required_allow.insert_bit(2); // OPS
    req.explicit_deny.insert_bit(9); // EXTERNAL_VENDOR

    let mut allow_east = CompiledMarkingMask::default();
    allow_east.insert_bit(1);
    let mut allow_east_ops = allow_east.clone();
    allow_east_ops.insert_bit(2);
    let mut allow_with_deny_tag = allow_east_ops.clone();
    allow_with_deny_tag.insert_bit(9);

    let empty = CompiledMarkingMask::default();
    let mut caller_deny_east = CompiledMarkingMask::default();
    caller_deny_east.insert_bit(1);

    // Conjunctive allow: missing bit 2 must fail closed.
    assert!(!req.permits(RlsPrincipalTier::RestrictedCaller, &allow_east, &empty));
    assert!(req.permits(RlsPrincipalTier::RestrictedCaller, &allow_east_ops, &empty));

    // Resource explicit_deny overrides caller allow even for SystemAdmin.
    assert!(!req.permits(
        RlsPrincipalTier::RestrictedCaller,
        &allow_with_deny_tag,
        &empty
    ));
    assert!(!req.permits(RlsPrincipalTier::SystemAdmin, &allow_with_deny_tag, &empty));

    // Caller deny_markings overrides SystemAdmin and required_allow.
    assert!(!req.permits(
        RlsPrincipalTier::SystemAdmin,
        &allow_east_ops,
        &caller_deny_east
    ));

    // SystemAdmin with no matching deny gets implicit allow upper bound.
    assert!(req.permits(RlsPrincipalTier::SystemAdmin, &empty, &empty));

    // Header parser shared SSOT check.
    let (allow, deny) = parse_marking_header_value("allow=REGION_EAST,OPS;deny=FLOOR_PRICE")
        .expect("parse valid header");
    assert_eq!(
        allow,
        Some(BTreeSet::from(["OPS".into(), "REGION_EAST".into()]))
    );
    assert_eq!(deny, BTreeSet::from(["FLOOR_PRICE".into()]));
    assert!(parse_marking_header_value("bogus=123").is_err());
    assert!(parse_marking_header_value("allow=A;allow=B").is_err());
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-003 (T-05)
#[test]
fn rls_l1_003_filtered_graph_blocks_hidden_data_and_all_raw_side_channels() {
    let ds = MemoryDataset::new(1);
    let secret_g = NamedNode::new("urn:secret:south");
    let public_g = NamedNode::new("urn:public:east");
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        iri("urn:wh:east"),
        NamedNode::new("urn:p:stock"),
        lit("100"),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        iri("urn:wh:east"),
        NamedNode::new("urn:p:floorPrice"),
        lit("98.5"),
    ))
    .unwrap();
    tx.insert(&Quad {
        g: Some(secret_g.clone()),
        s: iri("urn:wh:south"),
        p: NamedNode::new("urn:p:stock"),
        o: lit("500"),
    })
    .unwrap();
    tx.insert(&Quad {
        g: Some(public_g.clone()),
        s: iri("urn:wh:east"),
        p: NamedNode::new("urn:p:region"),
        o: lit("east"),
    })
    .unwrap();
    tx.commit().unwrap();

    let filter: Arc<dyn CompiledSnapshotFilter> = Arc::new(TestFilter {
        hidden_graph: "urn:secret:south".into(),
        hidden_pred: "urn:p:floorPrice".into(),
    });
    let filtered_ds = RlsFilteredDataset {
        inner: &ds,
        filter: Arc::clone(&filter),
    };
    let fg: RlsFilteredGraph<_> = filtered_ds.default_graph().unwrap();

    // Hidden named graph and predicate are invisible.
    let graphs: Vec<String> = fg.named_graphs().map(|n| n.0).collect();
    assert_eq!(graphs, vec!["urn:public:east".to_string()]);
    assert_eq!(fg.named_graph_exists(&secret_g), Some(false));
    assert_eq!(fg.graph_nonempty(&secret_g), Some(false));
    assert_eq!(fg.graph_generation(Some(&secret_g)), None);
    assert_eq!(fg.quads_in_graph(&secret_g, None, None, None).count(), 0);
    assert_eq!(fg.count_quads_in_graph(&secret_g, None, None, None), 0);
    assert_eq!(fg.len(), 1);
    assert_eq!(fg.count_quads(None, None, None), 1);
    assert_eq!(
        fg.quads(None, Some(&NamedNode::new("urn:p:floorPrice")), None)
            .count(),
        0
    );
    assert_eq!(fg.quads_in_graph(&public_g, None, None, None).count(), 1);

    // Raw/stats/parallel/cursor/group-count/reifier side channels are strictly disabled.
    assert!(fg.parallel_read_handle().is_none());
    assert!(fg.raw_stats().is_none());
    assert!(fg.count_graph_triples(None).is_none());
    assert!(fg.count_graph_triples(Some(&secret_g)).is_none());
    assert!(fg.count_all_triples().is_none());
    assert_eq!(fg.group_count_by_pred_object(0, 0, 16).unwrap(), None);
    assert_eq!(fg.try_reifiers_of(&iri("urn:wh:east")).unwrap(), None);
    assert!(!fg.supports_native_term_ids());
    assert!(!fg.supports_native_seek_wcoj());
    assert!(filtered_ds.reifiers_of(&iri("urn:wh:east")).is_none());
    assert_eq!(
        filtered_ds.try_reifiers_of(&iri("urn:wh:east")).unwrap(),
        None
    );
    assert!(fg.take_scan_error().is_none());
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-004 (T-05)
#[test]
fn rls_l1_004_unwrapped_disk_dataset_preserves_parallel_handle_and_raw_stats() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open_with_options(dir.path(), 1, DiskOptions::default()).unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        iri("urn:wh:east"),
        NamedNode::new("urn:p:stock"),
        lit("42"),
    ))
    .unwrap();
    tx.commit().unwrap();

    let g = ds.default_graph().unwrap();
    assert!(g.parallel_read_handle().is_some());
    assert!(g.raw_stats().is_some());
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-005 (T-05)
#[test]
fn rls_l1_005_policy_cache_fingerprint_is_deterministic_and_sensitive() {
    let base = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "u1".into(),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::from(["A".into(), "B".into()]),
        deny_markings: BTreeSet::new(),
    };
    let same = base.clone();
    assert_eq!(
        base.policy_cache_fingerprint(),
        same.policy_cache_fingerprint()
    );

    let mut diff_tier = base.clone();
    diff_tier.tier = RlsPrincipalTier::SystemAdmin;
    assert_ne!(
        base.policy_cache_fingerprint(),
        diff_tier.policy_cache_fingerprint()
    );

    let mut diff_tenant = base.clone();
    diff_tenant.tenant = "tenant_b".into();
    assert_ne!(
        base.policy_cache_fingerprint(),
        diff_tenant.policy_cache_fingerprint()
    );

    let mut diff_allow = base.clone();
    diff_allow.allow_markings.insert("C".into());
    assert_ne!(
        base.policy_cache_fingerprint(),
        diff_allow.policy_cache_fingerprint()
    );

    let mut diff_deny = base.clone();
    diff_deny.deny_markings.insert("D".into());
    assert_ne!(
        base.policy_cache_fingerprint(),
        diff_deny.policy_cache_fingerprint()
    );

    // Delimiter collision resistance: ("A,B") != ("A", "B").
    let mut joined = base.clone();
    joined.allow_markings = BTreeSet::from(["A,B".into()]);
    assert_ne!(
        base.policy_cache_fingerprint(),
        joined.policy_cache_fingerprint()
    );
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-L1-006 (T-05)
#[test]
fn rls_l1_006_filtered_dataset_rejects_writes_fail_closed() {
    let ds = MemoryDataset::new(1);
    let filter: Arc<dyn CompiledSnapshotFilter> = Arc::new(TestFilter {
        hidden_graph: "urn:secret:south".into(),
        hidden_pred: "urn:p:floorPrice".into(),
    });
    let filtered = RlsFilteredDataset { inner: &ds, filter };
    assert!(matches!(
        filtered.begin_write(),
        Err(StorageError::Unsupported)
    ));
    assert!(matches!(
        filtered.begin_write_wait(std::time::Duration::from_millis(50)),
        Err(StorageError::Unsupported)
    ));
}
