// 覆盖:§causal-execution#RENA-CE-L2-01 #225 RLS policy_cache 热路径回归
use rena_lo_engine::RowSecurityEngine;
use rena_lo_spi::rls::MarkingsPutRequestDto;
use rena_lo_spi::{CasTarget, LO_CONTROL_GRAPH, LO_MARKINGS_GRAPH, LO_SYS_MARKING_POLICY_ENABLED};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::rls::{PrincipalMarkings, RlsPrincipalTier, RlsReadPlan, RowSecurityFilterPort};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::TempDir;

fn bool_true() -> Term {
    Term::Literal(Literal {
        lexical: "true".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    })
}

fn enable_control_quad() -> Quad {
    Quad {
        g: Some(NamedNode::new(LO_CONTROL_GRAPH)),
        s: Term::NamedNode(NamedNode::new("urn:rena:lo:dataset")),
        p: NamedNode::new(LO_SYS_MARKING_POLICY_ENABLED),
        o: bool_true(),
    }
}

#[test]
fn non_lo_memory_and_disk_datasets_hit_policy_cache_at_zero_gen_and_invalidate_on_write() {
    let rls = RowSecurityEngine::new();

    // 1. MemoryDataset: (0, 0) caches and invalidates via put_markings_policy.
    let mem = MemoryDataset::new(1);
    let inc_mem = Arc::as_ptr(&Arc::new(0u8)) as usize;
    let g1 = mem.default_graph().unwrap();
    assert_eq!(
        g1.graph_generation(Some(&NamedNode::new(LO_CONTROL_GRAPH))),
        Some(0)
    );
    assert_eq!(
        g1.graph_generation(Some(&NamedNode::new(LO_MARKINGS_GRAPH))),
        Some(0)
    );
    let p1 = rls
        .compile_policy_for_graph(&g1, inc_mem, "mem-plain")
        .unwrap();
    let p2 = rls
        .compile_policy_for_graph(&g1, inc_mem, "mem-plain")
        .unwrap();
    assert!(!p1.is_active());
    assert!(
        Arc::ptr_eq(&p1, &p2),
        "MemoryDataset (0, 0) must hit policy_cache without recompiling"
    );
    drop(g1);

    rls.put_markings_policy(
        &mem,
        inc_mem,
        "mem-plain",
        &MarkingsPutRequestDto {
            marking_policy_enabled: true,
            default_required_marking: None,
            rules: vec![],
            expected_generation: None,
        },
        &CasTarget::default(),
        None,
    )
    .expect("enable markings");
    let g2 = mem.default_graph().unwrap();
    let p3 = rls
        .compile_policy_for_graph(&g2, inc_mem, "mem-plain")
        .unwrap();
    let p4 = rls
        .compile_policy_for_graph(&g2, inc_mem, "mem-plain")
        .unwrap();
    assert!(p3.is_active());
    assert!(
        !Arc::ptr_eq(&p1, &p3),
        "put_markings_policy must invalidate (0, 0)"
    );
    assert!(Arc::ptr_eq(&p3, &p4), "updated generation must hit cache");

    // 2. MemoryDataset: raw WriteTx into LO_CONTROL_GRAPH invalidates (0, 0) immediately.
    let mem_raw = MemoryDataset::new(1);
    let inc_raw = inc_mem + 1;
    let gr1 = mem_raw.default_graph().unwrap();
    let rp1 = rls
        .compile_policy_for_graph(&gr1, inc_raw, "mem-raw")
        .unwrap();
    let rp2 = rls
        .compile_policy_for_graph(&gr1, inc_raw, "mem-raw")
        .unwrap();
    assert!(!rp1.is_active());
    assert!(Arc::ptr_eq(&rp1, &rp2));
    drop(gr1);

    let mut tx = mem_raw.begin_write().unwrap();
    tx.insert(&enable_control_quad()).unwrap();
    tx.commit().unwrap();

    let gr2 = mem_raw.default_graph().unwrap();
    let rp3 = rls
        .compile_policy_for_graph(&gr2, inc_raw, "mem-raw")
        .unwrap();
    let rp4 = rls
        .compile_policy_for_graph(&gr2, inc_raw, "mem-raw")
        .unwrap();
    assert!(
        rp3.is_active(),
        "raw WriteTx must make policy active immediately"
    );
    assert!(
        !Arc::ptr_eq(&rp1, &rp3),
        "raw WriteTx must invalidate (0, 0)"
    );
    assert!(Arc::ptr_eq(&rp3, &rp4), "new generation must hit cache");

    // 3. DiskDataset: (0, 0) hits cache and raw WriteTx invalidates immediately.
    let dir = TempDir::new().unwrap();
    let disk = DiskDataset::open(dir.path(), 1).unwrap();
    let inc_disk = inc_mem + 2;
    let gd1 = disk.default_graph().unwrap();
    assert_eq!(
        gd1.graph_generation(Some(&NamedNode::new(LO_CONTROL_GRAPH))),
        Some(0)
    );
    assert_eq!(
        gd1.graph_generation(Some(&NamedNode::new(LO_MARKINGS_GRAPH))),
        Some(0)
    );
    let dp1 = rls
        .compile_policy_for_graph(&gd1, inc_disk, "disk-plain")
        .unwrap();
    let dp2 = rls
        .compile_policy_for_graph(&gd1, inc_disk, "disk-plain")
        .unwrap();
    assert!(!dp1.is_active());
    assert!(
        Arc::ptr_eq(&dp1, &dp2),
        "DiskDataset (0, 0) must hit policy_cache without recompiling"
    );
    drop(gd1);

    let mut dtx = disk.begin_write().unwrap();
    dtx.insert(&enable_control_quad()).unwrap();
    dtx.commit().unwrap();

    let gd2 = disk.default_graph().unwrap();
    let dp3 = rls
        .compile_policy_for_graph(&gd2, inc_disk, "disk-plain")
        .unwrap();
    let dp4 = rls
        .compile_policy_for_graph(&gd2, inc_disk, "disk-plain")
        .unwrap();
    assert!(dp3.is_active());
    assert!(
        !Arc::ptr_eq(&dp1, &dp3),
        "DiskDataset WriteTx must invalidate (0, 0)"
    );
    assert!(Arc::ptr_eq(&dp3, &dp4));
}

struct NoGenGraph {
    quads: Vec<Quad>,
}

impl Graph for NoGenGraph {
    fn quads(
        &self,
        _s: Option<&Term>,
        _p: Option<&NamedNode>,
        _o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        Box::new(std::iter::empty())
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        Box::new(std::iter::empty())
    }
    fn len(&self) -> usize {
        self.quads.len()
    }
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        _s: Option<&Term>,
        _p: Option<&NamedNode>,
        _o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let g = g.clone();
        Box::new(
            self.quads
                .iter()
                .filter(move |q| q.g.as_ref() == Some(&g))
                .cloned(),
        )
    }
    fn graph_generation(&self, _graph: Option<&NamedNode>) -> Option<u64> {
        None
    }
}

#[test]
fn graph_without_generation_tracking_never_uses_policy_cache() {
    let rls = RowSecurityEngine::new();
    let g_off = NoGenGraph { quads: vec![] };
    let p1 = rls.compile_policy_for_graph(&g_off, 42, "no-gen").unwrap();
    let p2 = rls.compile_policy_for_graph(&g_off, 42, "no-gen").unwrap();
    assert!(!p1.is_active());
    assert!(
        !Arc::ptr_eq(&p1, &p2),
        "graph_generation() == None must bypass policy_cache read/write"
    );

    let g_on = NoGenGraph {
        quads: vec![enable_control_quad()],
    };
    let p3 = rls.compile_policy_for_graph(&g_on, 42, "no-gen").unwrap();
    assert!(
        p3.is_active(),
        "must immediately reflect mutated NoGenGraph"
    );
}

#[test]
fn plan_read_short_circuits_admin_and_enforces_restricted_caller_with_lo_graph() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        g: Some(NamedNode::new(LO_CONTROL_GRAPH)),
        s: Term::NamedNode(NamedNode::new("urn:rena:lo:dataset")),
        p: NamedNode::new("urn:rena:lo:sys#activeEpoch"),
        o: Term::Literal(Literal {
            lexical: "1".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        }),
    })
    .unwrap();
    tx.commit().unwrap();

    let rls = RowSecurityEngine::new();
    let snap = ds.default_graph().unwrap();
    let admin = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    };
    let reader = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "agent".into(),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    };
    assert!(matches!(
        rls.plan_read_for_graph(&snap, 99, "ds", &admin).unwrap(),
        RlsReadPlan::UnrestrictedPassThrough
    ));
    assert!(matches!(
        rls.plan_read_for_graph(&snap, 99, "ds", &reader).unwrap(),
        RlsReadPlan::Enforced(_)
    ));
}
