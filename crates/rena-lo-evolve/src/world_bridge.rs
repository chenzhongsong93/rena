//! 零拷贝 `LoSnapshotWorldView` 桥接器：将 `LoSnapshotView` 直接暴露给 `rena-dynamics-ode`（`0 HashMap`）。

use crate::clock::parse_f64_term;
use rena_lo_spi::{LoSnapshotView, LO_SYS_NS};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    ActorId, BranchId, CognitionAssertion, CommittedEvent, ContinuousSnapshot, HeadDigest,
    MechanismBundle, PrefixMap, StockKey, ThresholdState, WorldId, WorldView,
};
use std::collections::BTreeMap;
use std::sync::Arc;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// 只读零拷贝视图（过滤 `urn:rena:lo:*` 内部控制三元组，支持在途叠加内存标量）。
pub struct LoSnapshotWorldView<'a> {
    world_id: WorldId,
    branch_id: BranchId,
    head: HeadDigest,
    sim_time: f64,
    prefixes: PrefixMap,
    mechanisms: Option<Arc<MechanismBundle>>,
    quads: Vec<Quad>,
    scalar_overrides: &'a BTreeMap<(String, String), f64>,
    threshold_states: &'a BTreeMap<String, ThresholdState>,
}

impl<'a> LoSnapshotWorldView<'a> {
    pub fn from_snapshot(
        dataset_name: &str,
        branch_name: &str,
        sim_time: f64,
        mechanisms: Option<Arc<MechanismBundle>>,
        view: &dyn LoSnapshotView,
        scalar_overrides: &'a BTreeMap<(String, String), f64>,
        threshold_states: &'a BTreeMap<String, ThresholdState>,
    ) -> Self {
        let mut quads = Vec::new();
        view.visit_merged_quads(None, None, None, false, &mut |q| {
            let is_lo_sys = match &q.s {
                Term::NamedNode(n) => n.0.starts_with("urn:rena:lo:"),
                _ => false,
            } || q.p.0.starts_with(LO_SYS_NS);
            if !is_lo_sys {
                quads.push(q.clone());
            }
            true
        });
        Self {
            world_id: dataset_name.to_string(),
            branch_id: branch_name.to_string(),
            head: format!("lo:{branch_name}:{}", view.effective_state_generation()),
            sim_time,
            prefixes: PrefixMap::default(),
            mechanisms,
            quads,
            scalar_overrides,
            threshold_states,
        }
    }

    pub fn lookup_scalar(&self, entity: &str, property: &str) -> Option<f64> {
        if let Some(&v) = self
            .scalar_overrides
            .get(&(entity.to_string(), property.to_string()))
        {
            return Some(v);
        }
        let s_nn = NamedNode::new(entity);
        let p_nn = NamedNode::new(property);
        self.quads.iter().rev().find_map(|q| {
            if matches!(&q.s, Term::NamedNode(sn) if sn == &s_nn) && q.p == p_nn {
                parse_f64_term(&q.o)
            } else {
                None
            }
        })
    }
}

impl WorldView for LoSnapshotWorldView<'_> {
    fn world_id(&self) -> &WorldId {
        &self.world_id
    }
    fn branch_id(&self) -> &BranchId {
        &self.branch_id
    }
    fn head_digest(&self) -> &HeadDigest {
        &self.head
    }
    fn current_time(&self) -> f64 {
        self.sim_time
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
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn visit_state_quads(&self, f: &mut dyn FnMut(&Quad)) {
        for q in &self.quads {
            f(q);
        }
    }
    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let mut out = Vec::new();
        for q in &self.quads {
            if q.p.0 == RDF_TYPE {
                if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                    if on.0 == rdf_type_iri {
                        out.push(sn.0.clone());
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        if let Some(&v) = self
            .scalar_overrides
            .get(&(subject_iri.to_string(), predicate_iri.to_string()))
        {
            return vec![crate::clock::double_lit(v)];
        }
        self.quads
            .iter()
            .filter_map(|q| {
                if matches!(&q.s, Term::NamedNode(sn) if sn.0 == subject_iri)
                    && q.p.0 == predicate_iri
                {
                    Some(q.o.clone())
                } else {
                    None
                }
            })
            .collect()
    }
    fn cognition_for(&self, _actor: &ActorId) -> Vec<CognitionAssertion> {
        Vec::new()
    }
    fn events(&self) -> Vec<CommittedEvent> {
        Vec::new()
    }
    fn threshold_states(&self) -> BTreeMap<String, ThresholdState> {
        self.threshold_states.clone()
    }
    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let mut stocks = BTreeMap::new();
        for key in tracked {
            if let Some(v) = self.lookup_scalar(&key.entity, &key.property) {
                stocks.insert(key.clone(), v);
            }
        }
        ContinuousSnapshot {
            time: self.sim_time,
            stocks,
            threshold_states: self.threshold_states.clone(),
        }
    }
}
