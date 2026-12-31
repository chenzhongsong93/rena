//! Lightweight read-only `WorldView` & schema loader for `world_context` (`WP-P2-3b` / `#130`).

use crate::branch_cow::effective_state_quads;
use crate::branch_gates::read_branch_gates;
use crate::branch_meta::load_cow_meta;
use crate::branch_schema::resolve_branch_schema_on_graph;
use crate::codec::term_identity;
use crate::graph_io::{decode_cognition, decode_events, decode_prefixes};
use crate::shacl_gate::{compute_schema_subclass_closure, is_prefix_decl_quad};
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};
use rena_world_spi::{
    events_graph_iri, schema_graph_iri, ActorId, BranchId, CognitionAssertion, CommittedEvent,
    ContinuousSnapshot, HeadDigest, MechanismBundle, PrefixMap, SpiError, SpiResult, StockKey,
    ThresholdState, WorldId, WorldView, WriteGate, WriteGateKey, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) struct BranchAuxiliary {
    pub(crate) prefixes: PrefixMap,
    pub(crate) mechanisms: Option<Arc<MechanismBundle>>,
    pub(crate) schema_digest: Option<[u8; 32]>,
    pub(crate) cognition: BTreeMap<String, Vec<CognitionAssertion>>,
    pub(crate) events: Vec<CommittedEvent>,
    pub(crate) subclass_map: BTreeMap<String, BTreeSet<String>>,
    pub(crate) schema_quads: Vec<Quad>,
    pub(crate) write_gates: BTreeMap<WriteGateKey, WriteGate>,
}

/// Read-only `WorldView` backed directly by `Arc<Vec<Quad>>` without `by_sp` or `BTreeSet` rehash.
pub(crate) struct ReadonlyContextView {
    world_id: WorldId,
    branch_id: BranchId,
    current_time: f64,
    state_quads: Arc<Vec<Quad>>,
    thresholds: BTreeMap<String, ThresholdState>,
    head_digest: HeadDigest,
    aux: BranchAuxiliary,
}

impl WorldView for ReadonlyContextView {
    fn world_id(&self) -> &WorldId {
        &self.world_id
    }
    fn branch_id(&self) -> &BranchId {
        &self.branch_id
    }
    fn head_digest(&self) -> &HeadDigest {
        &self.head_digest
    }
    fn current_time(&self) -> f64 {
        self.current_time
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.aux.prefixes
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        self.aux.mechanisms.as_deref()
    }
    fn mechanisms_arc(&self) -> Option<Arc<MechanismBundle>> {
        self.aux.mechanisms.clone()
    }
    fn schema_digest(&self) -> Option<[u8; 32]> {
        self.aux.schema_digest
    }
    fn state_quads(&self) -> Vec<Quad> {
        (*self.state_quads).clone()
    }
    fn visit_state_quads(&self, f: &mut dyn FnMut(&Quad)) {
        for q in self.state_quads.iter() {
            f(q);
        }
    }
    fn schema_quads(&self) -> Vec<Quad> {
        self.aux.schema_quads.clone()
    }
    fn write_gates(&self) -> Vec<WriteGate> {
        self.aux.write_gates.values().cloned().collect()
    }

    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let target = self.aux.prefixes.expand(rdf_type_iri);
        let mut accepted = self
            .aux
            .subclass_map
            .get(&target)
            .cloned()
            .unwrap_or_default();
        accepted.insert(target);
        let mut out: Vec<String> = self
            .state_quads
            .iter()
            .filter(|q| q.p.0 == RDF_TYPE && accepted.contains(&term_identity(&q.o)))
            .map(|q| term_identity(&q.s))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        let s = Term::NamedNode(NamedNode::new(self.aux.prefixes.expand(subject_iri)));
        let p = NamedNode::new(self.aux.prefixes.expand(predicate_iri));
        self.state_quads
            .iter()
            .filter(|q| q.s == s && q.p == p)
            .map(|q| q.o.clone())
            .collect()
    }

    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        let expanded = self.aux.prefixes.expand(actor);
        let mut out = self
            .aux
            .cognition
            .get(&expanded)
            .or_else(|| self.aux.cognition.get(actor))
            .cloned()
            .unwrap_or_default();
        out.sort();
        out
    }

    fn events(&self) -> Vec<CommittedEvent> {
        self.aux.events.clone()
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        self.thresholds.clone()
    }

    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let stocks = tracked
            .iter()
            .filter_map(|key| {
                self.object_values(&key.entity, &key.property)
                    .into_iter()
                    .find_map(|term| match term {
                        Term::Literal(lit) => {
                            lit.lexical.parse::<f64>().ok().map(|v| (key.clone(), v))
                        }
                        _ => None,
                    })
            })
            .collect();
        ContinuousSnapshot {
            time: self.current_time,
            stocks,
            threshold_states: self.thresholds.clone(),
        }
    }
}

impl<D: Dataset> RdfWorldStore<D> {
    pub(crate) fn load_branch_auxiliary(
        &self,
        g: &D::G,
        meta: &crate::branch_meta::CowBranchMeta,
        world: &str,
        branch: &str,
    ) -> SpiResult<BranchAuxiliary> {
        let schema_gn = NamedNode::new(schema_graph_iri(world));
        let prefixes = decode_prefixes(g, &schema_gn);
        let schema_quads: Vec<Quad> = g
            .quads_in_graph(&schema_gn, None, None, None)
            .filter(|q| !is_prefix_decl_quad(q))
            .collect();
        let write_gates = read_branch_gates(g, world, branch)?;
        let cognition = decode_cognition(g, world, branch)?;
        let events = decode_events(g, &NamedNode::new(events_graph_iri(world, branch)));
        let (mechanisms, schema_digest) = resolve_branch_schema_on_graph(
            g,
            meta.schema_digest,
            &self.schema_cache,
            &self.world_defaults,
            world,
            branch,
        )?;
        let (subclass_map, _) = compute_schema_subclass_closure(g, world);
        Ok(BranchAuxiliary {
            prefixes,
            mechanisms,
            schema_digest,
            cognition,
            events,
            subclass_map,
            schema_quads,
            write_gates,
        })
    }

    fn load_cached_state_quads(
        &self,
        g: &D::G,
        meta: &crate::branch_meta::CowBranchMeta,
    ) -> SpiResult<Arc<Vec<Quad>>> {
        if meta.inherits_default_graph || meta.head_digest.is_empty() {
            return Ok(Arc::new(effective_state_quads(g, meta)?));
        }
        let key = (meta.world_id.clone(), meta.branch_id.clone());
        let hit = self
            .state_cache
            .read()
            .map_err(|_| SpiError::Storage("state cache lock poisoned".into()))?
            .get(&key)
            .filter(|(head, _)| *head == meta.head_digest)
            .map(|(_, quads)| Arc::clone(quads));
        if let Some(quads) = hit {
            return Ok(quads);
        }
        let quads = Arc::new(effective_state_quads(g, meta)?);
        let mut cache = self
            .state_cache
            .write()
            .map_err(|_| SpiError::Storage("state cache lock poisoned".into()))?;
        while cache.len() >= 8 && !cache.contains_key(&key) {
            let _ = cache.pop_first();
        }
        cache.insert(key, (meta.head_digest.clone(), Arc::clone(&quads)));
        Ok(quads)
    }

    pub(crate) fn load_readonly_context_view_on_graph(
        &self,
        g: &D::G,
        world: &str,
        branch: &str,
    ) -> SpiResult<Box<dyn WorldView>> {
        let meta = load_cow_meta(g, world, branch)?;
        if meta.head_digest.is_empty() {
            return Ok(Box::new(self.load_snapshot_on_graph(g, world, branch)?));
        }
        let state_quads = self.load_cached_state_quads(g, &meta)?;
        let aux = self.load_branch_auxiliary(g, &meta, world, branch)?;
        Ok(Box::new(ReadonlyContextView {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            current_time: meta.current_time,
            state_quads,
            thresholds: meta.thresholds,
            head_digest: meta.head_digest,
            aux,
        }))
    }

    pub fn load_schema_and_prefixes(
        &self,
        world: &str,
        branch: &str,
    ) -> SpiResult<(PrefixMap, Option<Arc<MechanismBundle>>)> {
        let g = self.graph()?;
        let meta = load_cow_meta(&g, world, branch)?;
        let schema_gn = NamedNode::new(schema_graph_iri(world));
        let prefixes = decode_prefixes(&g, &schema_gn);
        let (mechanisms, _) = resolve_branch_schema_on_graph(
            &g,
            meta.schema_digest,
            &self.schema_cache,
            &self.world_defaults,
            world,
            branch,
        )?;
        Ok((prefixes, mechanisms))
    }
}
