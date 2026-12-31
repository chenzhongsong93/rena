use crate::loader::term_identity;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    apply_gate_updates, feed_canonical_head_bytes, ActorId, BranchId, CognitionAssertion,
    CommittedEvent, ContinuousSnapshot, HeadDigest, MechanismBundle, PrefixMap, ScratchWorld,
    SpiError, SpiResult, StockKey, ThresholdState, WorldDelta, WorldId, WorldView, WriteGate,
    WriteGateKey, HEAD_DIGEST_V2_PREFIX, RDF_TYPE, XSD_DOUBLE,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn schema_digest_bytes(bundle: Option<&MechanismBundle>) -> Option<[u8; 32]> {
    let bytes = bundle?.canonical_anchor_json_bytes().ok()?;
    let digest = Sha256::digest(&bytes);
    Some(digest.into())
}

/// Persistent O(1)-forkable structural branch state backed by `im` collections.
#[derive(Debug, Clone)]
pub struct MemBranchData {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub parent_branch: Option<BranchId>,
    pub fork_base_head: Option<HeadDigest>,
    pub current_time: f64,
    pub prefixes: PrefixMap,
    pub mechanisms: Option<Arc<MechanismBundle>>,
    pub schema_digest: Option<[u8; 32]>,
    pub triples: im::OrdSet<(Term, NamedNode, Term)>,
    pub by_sp: im::OrdMap<(Term, NamedNode), im::OrdSet<Term>>,
    pub cognition: im::OrdMap<String, im::Vector<CognitionAssertion>>,
    pub events: im::Vector<CommittedEvent>,
    pub thresholds: im::OrdMap<String, ThresholdState>,
    pub schema_quads: Vec<Quad>,
    pub write_gates: im::OrdMap<WriteGateKey, WriteGate>,
    pub head_digest: HeadDigest,
}

impl MemBranchData {
    pub fn empty(
        world_id: impl Into<String>,
        branch_id: impl Into<String>,
        prefixes: PrefixMap,
        mechanisms: Option<MechanismBundle>,
    ) -> Self {
        let schema_digest = schema_digest_bytes(mechanisms.as_ref());
        let mut s = Self {
            world_id: world_id.into(),
            branch_id: branch_id.into(),
            parent_branch: None,
            fork_base_head: None,
            current_time: 0.0,
            prefixes,
            mechanisms: mechanisms.map(Arc::new),
            schema_digest,
            triples: im::OrdSet::new(),
            by_sp: im::OrdMap::new(),
            cognition: im::OrdMap::new(),
            events: im::Vector::new(),
            thresholds: im::OrdMap::new(),
            schema_quads: Vec::new(),
            write_gates: im::OrdMap::new(),
            head_digest: String::new(),
        };
        s.recompute_head();
        s
    }

    pub fn insert_triple(&mut self, s: Term, p: NamedNode, o: Term) {
        self.triples.insert((s.clone(), p.clone(), o.clone()));
        let mut set = self
            .by_sp
            .get(&(s.clone(), p.clone()))
            .cloned()
            .unwrap_or_default();
        set.insert(o);
        self.by_sp.insert((s, p), set);
    }

    pub fn remove_triple(&mut self, s: &Term, p: &NamedNode, o: &Term) {
        self.triples.remove(&(s.clone(), p.clone(), o.clone()));
        if let Some(mut set) = self.by_sp.get(&(s.clone(), p.clone())).cloned() {
            set.remove(o);
            if set.is_empty() {
                self.by_sp.remove(&(s.clone(), p.clone()));
            } else {
                self.by_sp.insert((s.clone(), p.clone()), set);
            }
        }
    }

    pub fn apply_delta(&mut self, delta: &WorldDelta) -> SpiResult<()> {
        rena_world_spi::validate_delta_event_ids(
            self.events.iter(),
            &delta.events,
            &self.branch_id,
        )?;
        let pre_triples: BTreeSet<WriteGateKey> = self.triples.iter().cloned().collect();
        if let Some(new_time) = delta.new_time {
            if !new_time.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "branch time must be finite, got {new_time}"
                )));
            }
            if new_time < self.current_time {
                return Err(SpiError::PolicyError(format!(
                    "branch time must be monotonic: cannot regress from {} to {new_time}",
                    self.current_time
                )));
            }
            self.current_time = new_time;
        }
        for q in &delta.quad_deletes {
            self.remove_triple(&q.s, &q.p, &q.o);
        }
        for q in &delta.quad_inserts {
            self.insert_triple(q.s.clone(), q.p.clone(), q.o.clone());
        }
        for assertion in &delta.cognition_adds {
            let mut vec = self
                .cognition
                .get(&assertion.holder)
                .cloned()
                .unwrap_or_default();
            if !vec.iter().any(|existing| existing == assertion) {
                vec.push_back(assertion.clone());
            }
            self.cognition.insert(assertion.holder.clone(), vec);
        }
        for (tid, st) in &delta.threshold_updates {
            if !st.last_value.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "threshold {tid} last_value must be finite"
                )));
            }
            self.thresholds.insert(tid.clone(), st.clone());
        }
        for ev in &delta.events {
            self.events.push_back(ev.clone());
        }
        if let Some(bundle) = &delta.updated_mechanisms {
            let bytes = bundle.canonical_anchor_json_bytes()?;
            self.schema_digest = Some(Sha256::digest(&bytes).into());
            self.mechanisms = Some(Arc::new(bundle.clone()));
        }
        let post_triples: BTreeSet<WriteGateKey> = self.triples.iter().cloned().collect();
        let mut gates: BTreeMap<WriteGateKey, WriteGate> = self
            .write_gates
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        apply_gate_updates(&mut gates, &pre_triples, &post_triples, &delta.gate_updates)?;
        self.write_gates = gates.into();
        self.recompute_head();
        Ok(())
    }

    pub fn set_mechanisms_bundle(&mut self, bundle: Option<Arc<MechanismBundle>>) {
        self.schema_digest = schema_digest_bytes(bundle.as_deref());
        self.mechanisms = bundle;
        self.recompute_head();
    }

    pub fn recompute_head(&mut self) {
        if self.schema_digest.is_none() && self.mechanisms.is_some() {
            self.schema_digest = schema_digest_bytes(self.mechanisms.as_deref());
        }
        let triples: BTreeSet<_> = self.triples.iter().cloned().collect();
        let cognition: BTreeMap<String, Vec<CognitionAssertion>> = self
            .cognition
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
            .collect();
        let events: Vec<_> = self.events.iter().cloned().collect();
        let thresholds: BTreeMap<_, _> = self
            .thresholds
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let gates: Vec<WriteGate> = self.write_gates.values().cloned().collect();
        let mut h = Sha256::new();
        feed_canonical_head_bytes(
            &self.world_id,
            &self.branch_id,
            self.current_time,
            &triples,
            &cognition,
            &events,
            &thresholds,
            self.schema_digest,
            &gates,
            |b| h.update(b),
        );
        self.head_digest = format!("{HEAD_DIGEST_V2_PREFIX}{:x}", h.finalize());
    }
}

/// Immutable read snapshot implementing SPI `WorldView`.
#[derive(Debug, Clone)]
pub struct MemWorldView {
    pub data: MemBranchData,
}

impl WorldView for MemWorldView {
    fn world_id(&self) -> &WorldId {
        &self.data.world_id
    }

    fn branch_id(&self) -> &BranchId {
        &self.data.branch_id
    }

    fn head_digest(&self) -> &HeadDigest {
        &self.data.head_digest
    }

    fn current_time(&self) -> f64 {
        self.data.current_time
    }

    fn prefixes(&self) -> &PrefixMap {
        &self.data.prefixes
    }

    fn mechanisms(&self) -> Option<&MechanismBundle> {
        self.data.mechanisms.as_deref()
    }

    fn mechanisms_arc(&self) -> Option<Arc<MechanismBundle>> {
        self.data.mechanisms.clone()
    }

    fn schema_digest(&self) -> Option<[u8; 32]> {
        self.data.schema_digest
    }

    fn state_quads(&self) -> Vec<Quad> {
        self.data
            .triples
            .iter()
            .map(|(s, p, o)| Quad::triple(s.clone(), p.clone(), o.clone()))
            .collect()
    }

    fn schema_quads(&self) -> Vec<Quad> {
        self.data.schema_quads.clone()
    }

    fn write_gates(&self) -> Vec<WriteGate> {
        self.data.write_gates.values().cloned().collect()
    }

    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let target = self.data.prefixes.expand(rdf_type_iri);
        let rdf_type = NamedNode::new(RDF_TYPE);
        let mut out = Vec::new();
        for (s, p, o) in &self.data.triples {
            if p == &rdf_type && term_identity(o) == target {
                out.push(term_identity(s));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        let s = Term::NamedNode(NamedNode::new(self.data.prefixes.expand(subject_iri)));
        let p = NamedNode::new(self.data.prefixes.expand(predicate_iri));
        self.data
            .by_sp
            .get(&(s, p))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        let expanded = self.data.prefixes.expand(actor);
        let mut out: Vec<CognitionAssertion> = self
            .data
            .cognition
            .get(&expanded)
            .or_else(|| self.data.cognition.get(actor))
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default();
        out.sort();
        out
    }

    fn events(&self) -> Vec<CommittedEvent> {
        self.data.events.iter().cloned().collect()
    }

    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        self.data
            .thresholds
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let mut stocks = BTreeMap::new();
        for key in tracked {
            let vals = self.object_values(&key.entity, &key.property);
            for term in vals {
                if let Term::Literal(lit) = term {
                    if let Ok(num) = lit.lexical.parse::<f64>() {
                        stocks.insert(key.clone(), num);
                        break;
                    }
                }
            }
        }
        ContinuousSnapshot {
            time: self.data.current_time,
            stocks,
            threshold_states: self.threshold_states(),
        }
    }
}

/// O(1) structural-sharing speculative workspace implementing SPI `ScratchWorld`.
#[derive(Debug, Clone)]
pub struct MemScratchWorld {
    view: MemWorldView,
    staged: WorldDelta,
}

impl MemScratchWorld {
    pub fn from_branch_data(data: MemBranchData) -> Self {
        let staged = WorldDelta {
            world_id: data.world_id.clone(),
            branch_id: data.branch_id.clone(),
            ..WorldDelta::default()
        };
        Self {
            view: MemWorldView { data },
            staged,
        }
    }
}

impl ScratchWorld for MemScratchWorld {
    fn view(&self) -> &dyn WorldView {
        &self.view
    }

    fn apply_delta(&mut self, delta: &WorldDelta) -> SpiResult<()> {
        self.view.data.apply_delta(delta)?;
        if let Some(t) = delta.new_time {
            self.staged.new_time = Some(t);
        }
        self.staged
            .quad_deletes
            .extend(delta.quad_deletes.iter().cloned());
        self.staged
            .quad_inserts
            .extend(delta.quad_inserts.iter().cloned());
        self.staged
            .cognition_adds
            .extend(delta.cognition_adds.iter().cloned());
        self.staged.threshold_updates.extend(
            delta
                .threshold_updates
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        self.staged.events.extend(delta.events.iter().cloned());
        if let Some(bundle) = &delta.updated_mechanisms {
            self.staged.updated_mechanisms = Some(bundle.clone());
        }
        self.staged
            .gate_updates
            .extend(delta.gate_updates.iter().cloned());
        Ok(())
    }

    fn staged_delta(&self) -> &WorldDelta {
        &self.staged
    }

    fn clone_box(&self) -> Box<dyn ScratchWorld> {
        Box::new(self.clone())
    }
}

/// Helper to build a typed `xsd:double` RDF literal cleanly.
pub fn double_literal(value: f64) -> Literal {
    let text = if value == 0.0 {
        "0.0".to_string()
    } else if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    };
    Literal {
        lexical: text,
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    }
}
