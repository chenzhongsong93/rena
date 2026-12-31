//! Issue `#200`（`RENA-STORE-I200-01` / `T-07`）Phase 1 TDD 测试：
//! 验证 `Graph::count_all_triples()` 以 O(1) 返回默认图 + 全部命名图净活跃三元组总数，
//! 严守 `Graph::len()` 默认图语义不破坏，且默认实现与非原生封装返回 `None`。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

struct DefaultTraitStubGraph {
    default_only: usize,
}

impl Graph for DefaultTraitStubGraph {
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
        self.default_only
    }

    fn quads_in_graph(
        &self,
        _g: &NamedNode,
        _s: Option<&Term>,
        _p: Option<&NamedNode>,
        _o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        Box::new(std::iter::empty())
    }
}

fn verify_backend_counts<D: Dataset>(ds: &D, label: &str, do_checkpoint: impl Fn(&D)) {
    // 1) 空库：默认图 len == 0，全图 count_all_triples == Some(0)
    let g0 = ds.default_graph().unwrap();
    assert_eq!(g0.len(), 0, "{label}: empty len");
    assert_eq!(g0.count_all_triples(), Some(0), "{label}: empty all");
    drop(g0);

    // 2) 仅写入命名图与空命名图（典型命名图数据布局）：len 必须维持 0，count_all_triples 返回全部命名图净数
    let g1_iri = nn("urn:example:proj10:data");
    let g2_iri = nn("urn:example:proj10:ledger");
    let empty_g = nn("urn:example:proj10:empty");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.create_graph(&empty_g).unwrap();
        for i in 0..40 {
            tx.insert(&Quad {
                g: Some(g1_iri.clone()),
                s: iri(&format!("urn:s:{i}")),
                p: nn("urn:p:data"),
                o: lit(&format!("v-{i}")),
            })
            .unwrap();
        }
        for i in 0..12 {
            tx.insert(&Quad {
                g: Some(g2_iri.clone()),
                s: iri(&format!("urn:evt:{i}")),
                p: nn("urn:p:ledger"),
                o: iri(&format!("urn:obj:{i}")),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let g_named_only = ds.default_graph().unwrap();
    assert_eq!(
        g_named_only.len(),
        0,
        "{label}: named-only default len must stay 0"
    );
    assert_eq!(
        g_named_only.count_all_triples(),
        Some(52),
        "{label}: named-only count_all_triples must equal 52"
    );
    drop(g_named_only);

    // 3) 默认图混入 + 冻结 checkpoint + 墓碑删除 + 重插
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..15 {
            tx.insert(&Quad::triple(
                iri(&format!("urn:def:{i}")),
                nn("urn:p:def"),
                lit(&format!("d-{i}")),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    do_checkpoint(ds);

    {
        let mut tx = ds.begin_write().unwrap();
        // 删 5 条命名图（触发冷墓碑/hot_del）+ 删 3 条默认图 + 重插 1 条旧删除边
        for i in 0..5 {
            tx.remove(&Quad {
                g: Some(g1_iri.clone()),
                s: iri(&format!("urn:s:{i}")),
                p: nn("urn:p:data"),
                o: lit(&format!("v-{i}")),
            })
            .unwrap();
        }
        for i in 0..3 {
            tx.remove(&Quad::triple(
                iri(&format!("urn:def:{i}")),
                nn("urn:p:def"),
                lit(&format!("d-{i}")),
            ))
            .unwrap();
        }
        tx.insert(&Quad {
            g: Some(g1_iri),
            s: iri("urn:s:0"),
            p: nn("urn:p:data"),
            o: lit("v-0"),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    // 净活跃计数：default = 15 - 3 = 12；named = (40 - 5 + 1) + 12 = 48；合计 = 60
    let g_mixed = ds.default_graph().unwrap();
    assert_eq!(g_mixed.len(), 12, "{label}: mixed default len must stay 12");
    assert_eq!(
        g_mixed.count_all_triples(),
        Some(60),
        "{label}: mixed cold+hot+tombstone+reinsert total must equal 60"
    );
}

#[test]
fn t01_count_all_triples_disk_memory_and_default_trait_stub() {
    let stub = DefaultTraitStubGraph { default_only: 7 };
    assert_eq!(stub.len(), 7);
    assert_eq!(
        stub.count_all_triples(),
        None,
        "default Graph::count_all_triples must return None"
    );

    let mem = MemoryDataset::new(200);
    verify_backend_counts(&mem, "memory", |_| {});

    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let disk = DiskDataset::open_with_options(dir.path(), 200, opts).unwrap();
    verify_backend_counts(&disk, "disk", |d| d.checkpoint().unwrap());
}
