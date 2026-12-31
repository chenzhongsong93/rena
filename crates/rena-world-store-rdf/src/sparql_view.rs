//! Read-only `rena_storage::Dataset` overlay projecting CoW `(Adds, Deletes)` branch graphs for SPARQL.

use crate::branch_cow::effective_state_triples;
use crate::branch_meta::{load_cow_meta, parse_branch_meta_graph_iri, CowBranchMeta};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::dataset::{Dataset, Graph, TenantId, WriteTx};
use rena_storage::error::StorageError;
use rena_world_spi::{state_graph_iri, SpiResult};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub struct CowOverlayDataset<'a, D: Dataset> {
    inner: &'a D,
    overlays: Arc<BTreeMap<NamedNode, Vec<Quad>>>,
    default_override: Option<Arc<Vec<Quad>>>,
}

impl<'a, D: Dataset> CowOverlayDataset<'a, D> {
    pub fn open(inner: &'a D, scoped: Option<(&str, &str)>) -> SpiResult<Self> {
        let g = inner
            .default_graph()
            .map_err(|e| rena_world_spi::SpiError::Storage(e.to_string()))?;
        let mut candidates = BTreeSet::new();
        for ng in g.named_graphs() {
            if let Some((w, b)) = parse_branch_meta_graph_iri(&ng.0) {
                candidates.insert((w, b));
            }
        }
        if let Some((w, b)) = scoped {
            candidates.insert((w.to_string(), b.to_string()));
        }

        let mut overlays = BTreeMap::new();
        let mut default_override = None;
        for (w, b) in candidates {
            let is_target = scoped == Some((w.as_str(), b.as_str()));
            let Ok(meta) = load_cow_meta(&g, &w, &b) else {
                continue;
            };
            if !is_target && !needs_overlay(&g, &meta) {
                continue;
            }
            let triples = effective_state_triples(&g, &meta)?;
            let state_gn = NamedNode::new(state_graph_iri(&w, &b));
            let state_quads: Vec<Quad> = triples
                .iter()
                .map(|(s, p, o)| Quad {
                    g: Some(state_gn.clone()),
                    s: s.clone(),
                    p: p.clone(),
                    o: o.clone(),
                })
                .collect();
            overlays.insert(state_gn, state_quads);
            if is_target {
                let def_quads: Vec<Quad> = triples
                    .into_iter()
                    .map(|(s, p, o)| Quad::triple(s, p, o))
                    .collect();
                default_override = Some(Arc::new(def_quads));
            }
        }

        Ok(Self {
            inner,
            overlays: Arc::new(overlays),
            default_override,
        })
    }
}

fn needs_overlay<G: Graph>(g: &G, meta: &CowBranchMeta) -> bool {
    meta.state_frozen
        || meta.inherits_default_graph
        || meta.base_state_graph != state_graph_iri(&meta.world_id, &meta.branch_id)
        || g.graph_nonempty(&NamedNode::new(rena_world_spi::branch_adds_graph_iri(
            &meta.world_id,
            &meta.branch_id,
        ))) == Some(true)
        || g.graph_nonempty(&NamedNode::new(rena_world_spi::branch_deletes_graph_iri(
            &meta.world_id,
            &meta.branch_id,
        ))) == Some(true)
}

pub struct CowReadOnlyTx;

impl WriteTx for CowReadOnlyTx {
    fn insert(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn remove(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

pub struct CowOverlayGraph<G: Graph> {
    inner: G,
    overlays: Arc<BTreeMap<NamedNode, Vec<Quad>>>,
    default_override: Option<Arc<Vec<Quad>>>,
}

impl<'a, D: Dataset> Dataset for CowOverlayDataset<'a, D> {
    type G = CowOverlayGraph<D::G>;
    type Tx = CowReadOnlyTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        Ok(CowOverlayGraph {
            inner: self.inner.default_graph()?,
            overlays: Arc::clone(&self.overlays),
            default_override: self.default_override.clone(),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }

    fn reifiers_of(&self, tt: &Term) -> Option<Vec<Term>> {
        self.inner.reifiers_of(tt)
    }
}

fn filter_quads<'b>(
    quads: &'b [Quad],
    s: Option<&Term>,
    p: Option<&NamedNode>,
    o: Option<&Term>,
) -> Box<dyn Iterator<Item = Quad> + 'b> {
    let s = s.cloned();
    let p = p.cloned();
    let o = o.cloned();
    Box::new(
        quads
            .iter()
            .filter(move |q| {
                s.as_ref().is_none_or(|x| &q.s == x)
                    && p.as_ref().is_none_or(|x| &q.p == x)
                    && o.as_ref().is_none_or(|x| &q.o == x)
            })
            .cloned(),
    )
}

impl<G: Graph> Graph for CowOverlayGraph<G> {
    fn has_named_graph_registry(&self) -> bool {
        self.inner.has_named_graph_registry()
    }

    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        if self.overlays.contains_key(graph) {
            Some(true)
        } else {
            self.inner.named_graph_exists(graph)
        }
    }

    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        if let Some(def) = &self.default_override {
            filter_quads(def.as_slice(), s, p, o)
        } else {
            self.inner.quads(s, p, o)
        }
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        let mut all: BTreeSet<NamedNode> = self.inner.named_graphs().collect();
        all.extend(self.overlays.keys().cloned());
        Box::new(all.into_iter())
    }

    fn len(&self) -> usize {
        if let Some(def) = &self.default_override {
            def.len()
        } else {
            self.inner.len()
        }
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        if let Some(quads) = self.overlays.get(g) {
            filter_quads(quads, s, p, o)
        } else {
            self.inner.quads_in_graph(g, s, p, o)
        }
    }

    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        if let Some(quads) = self.overlays.get(g) {
            Some(!quads.is_empty())
        } else {
            self.inner.graph_nonempty(g)
        }
    }

    fn count_quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> usize {
        if self.overlays.contains_key(g) {
            self.quads_in_graph(g, s, p, o).count()
        } else {
            self.inner.count_quads_in_graph(g, s, p, o)
        }
    }

    fn snapshot_txid(&self) -> Option<u64> {
        self.inner.snapshot_txid()
    }
}
