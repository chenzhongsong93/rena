use crate::branch_schema::compute_schema_digest;
use crate::codec::{compute_canonical_head, term_identity};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    apply_gate_updates, ActorId, BranchId, CognitionAssertion, CommittedEvent, ContinuousSnapshot,
    HeadDigest, MechanismBundle, PrefixMap, ScratchWorld, SpiError, SpiResult, StockKey,
    ThresholdState, WorldDelta, WorldId, WorldView, WriteGate, WriteGateKey, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Self-contained RDF snapshot implementing SPI `WorldView`.
#[derive(Debug, Clone)]
pub struct RdfWorldSnapshot {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub current_time: f64,
    pub prefixes: PrefixMap,
    pub mechanisms: Option<Arc<MechanismBundle>>,
    pub schema_digest: Option<[u8; 32]>,
    pub triples: BTreeSet<(Term, NamedNode, Term)>,
    pub by_sp: BTreeMap<(Term, NamedNode), BTreeSet<Term>>,
    pub cognition: BTreeMap<String, Vec<CognitionAssertion>>,
    pub events: Vec<CommittedEvent>,
    pub thresholds: BTreeMap<String, ThresholdState>,
    pub subclass_map: BTreeMap<String, BTreeSet<String>>,
    pub schema_quads: Vec<Quad>,
    pub write_gates: BTreeMap<WriteGateKey, WriteGate>,
    pub head_digest: HeadDigest,
}

impl RdfWorldSnapshot {
    pub fn rebuild_indexes(&mut self) {
        self.by_sp.clear();
        for (s, p, o) in &self.triples {
            self.by_sp
                .entry((s.clone(), p.clone()))
                .or_default()
                .insert(o.clone());
        }
        for list in self.cognition.values_mut() {
            list.sort();
            list.dedup();
        }
        self.events.sort_by(|a, b| {
            a.time
                .total_cmp(&b.time)
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        if self.schema_digest.is_none() {
            if let Some(m) = self.mechanisms.as_ref() {
                self.schema_digest = compute_schema_digest(m).ok().map(|(d, _)| d);
            }
        }
        let gates_vec: Vec<WriteGate> = self.write_gates.values().cloned().collect();
        self.head_digest = compute_canonical_head(
            &self.world_id,
            &self.branch_id,
            self.current_time,
            &self.triples,
            &self.cognition,
            &self.events,
            &self.thresholds,
            self.schema_digest,
            &gates_vec,
        );
    }

    pub fn apply_delta(&mut self, delta: &WorldDelta) -> SpiResult<()> {
        rena_world_spi::validate_delta_event_ids(
            self.events.iter(),
            &delta.events,
            &self.branch_id,
        )?;
        let pre_triples = self.triples.clone();
        if let Some(t) = delta.new_time {
            if !t.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "branch time must be finite, got {t}"
                )));
            }
            if t < self.current_time {
                return Err(SpiError::PolicyError(format!(
                    "branch time must be monotonic: cannot regress from {} to {t}",
                    self.current_time
                )));
            }
            self.current_time = t;
        }
        for q in &delta.quad_deletes {
            self.triples
                .remove(&(q.s.clone(), q.p.clone(), q.o.clone()));
            if let Some(set) = self.by_sp.get_mut(&(q.s.clone(), q.p.clone())) {
                set.remove(&q.o);
                if set.is_empty() {
                    self.by_sp.remove(&(q.s.clone(), q.p.clone()));
                }
            }
        }
        for q in &delta.quad_inserts {
            self.triples.insert((q.s.clone(), q.p.clone(), q.o.clone()));
            self.by_sp
                .entry((q.s.clone(), q.p.clone()))
                .or_default()
                .insert(q.o.clone());
        }
        for a in &delta.cognition_adds {
            let list = self.cognition.entry(a.holder.clone()).or_default();
            if !list.contains(a) {
                list.push(a.clone());
            }
        }
        for (tid, st) in &delta.threshold_updates {
            self.thresholds.insert(tid.clone(), st.clone());
        }
        for ev in &delta.events {
            self.events.push(ev.clone());
        }
        if let Some(bundle) = &delta.updated_mechanisms {
            let (digest, _) = compute_schema_digest(bundle)?;
            self.schema_digest = Some(digest);
            self.mechanisms = Some(Arc::new(bundle.clone()));
        }
        apply_gate_updates(
            &mut self.write_gates,
            &pre_triples,
            &self.triples,
            &delta.gate_updates,
        )?;
        self.rebuild_indexes();
        Ok(())
    }
}

impl WorldView for RdfWorldSnapshot {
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
        &self.prefixes
    }

    fn mechanisms(&self) -> Option<&MechanismBundle> {
        self.mechanisms.as_deref()
    }

    fn mechanisms_arc(&self) -> Option<Arc<MechanismBundle>> {
        self.mechanisms.clone()
    }

    fn schema_digest(&self) -> Option<[u8; 32]> {
        self.schema_digest
    }

    fn state_quads(&self) -> Vec<Quad> {
        self.triples
            .iter()
            .map(|(s, p, o)| Quad::triple(s.clone(), p.clone(), o.clone()))
            .collect()
    }

    fn visit_state_quads(&self, f: &mut dyn FnMut(&Quad)) {
        for (s, p, o) in &self.triples {
            let q = Quad::triple(s.clone(), p.clone(), o.clone());
            f(&q);
        }
    }

    fn schema_quads(&self) -> Vec<Quad> {
        self.schema_quads.clone()
    }

    fn write_gates(&self) -> Vec<WriteGate> {
        self.write_gates.values().cloned().collect()
    }

    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let target = self.prefixes.expand(rdf_type_iri);
        let rdf_type = NamedNode::new(RDF_TYPE);
        let mut accepted = BTreeSet::new();
        accepted.insert(target.clone());
        if let Some(subs) = self.subclass_map.get(&target) {
            accepted.extend(subs.iter().cloned());
        }
        let mut out = Vec::new();
        for (s, p, o) in &self.triples {
            if p == &rdf_type && accepted.contains(&term_identity(o)) {
                out.push(term_identity(s));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        let s = Term::NamedNode(NamedNode::new(self.prefixes.expand(subject_iri)));
        let p = NamedNode::new(self.prefixes.expand(predicate_iri));
        self.by_sp
            .get(&(s, p))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn cognition_for(&self, actor: &ActorId) -> Vec<CognitionAssertion> {
        let expanded = self.prefixes.expand(actor);
        let mut out = self
            .cognition
            .get(&expanded)
            .or_else(|| self.cognition.get(actor))
            .cloned()
            .unwrap_or_default();
        out.sort();
        out
    }

    fn events(&self) -> Vec<CommittedEvent> {
        self.events.clone()
    }

    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        self.thresholds.clone()
    }

    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let mut stocks = BTreeMap::new();
        for key in tracked {
            for term in self.object_values(&key.entity, &key.property) {
                if let Term::Literal(lit) = term {
                    if let Ok(val) = lit.lexical.parse::<f64>() {
                        stocks.insert(key.clone(), val);
                        break;
                    }
                }
            }
        }
        ContinuousSnapshot {
            time: self.current_time,
            stocks,
            threshold_states: self.thresholds.clone(),
        }
    }
}

/// Self-contained speculative `ScratchWorld` for `RdfWorldStore` (zero cross-plugin deps).
#[derive(Debug, Clone)]
pub struct RdfScratchWorld {
    view: RdfWorldSnapshot,
    staged: WorldDelta,
}

impl RdfScratchWorld {
    pub fn from_snapshot(view: RdfWorldSnapshot) -> Self {
        let staged = WorldDelta {
            world_id: view.world_id.clone(),
            branch_id: view.branch_id.clone(),
            ..WorldDelta::default()
        };
        Self { view, staged }
    }
}

impl ScratchWorld for RdfScratchWorld {
    fn view(&self) -> &dyn WorldView {
        &self.view
    }

    fn apply_delta(&mut self, delta: &WorldDelta) -> SpiResult<()> {
        self.view.apply_delta(delta)?;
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
