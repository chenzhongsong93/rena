use crate::pipeline::WorldKernel;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    BranchId, CognitionAssertion, CommittedEvent, GateUpdate, IntegratorKind, IntentKind,
    IntentRecord, SpiResult, WorldDelta, WorldId, WorldView, WriteGate, WriteGateKey,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type TripleKey = (Term, NamedNode, Term);
pub(crate) type SubjectPredKey = (Term, NamedNode);

pub(crate) fn diff_views_to_delta(
    kernel: &WorldKernel,
    world: &WorldId,
    target_branch: &BranchId,
    from: &dyn WorldView,
    to: &dyn WorldView,
    intents: &[IntentRecord],
) -> SpiResult<WorldDelta> {
    let from_set: BTreeSet<TripleKey> = from
        .state_quads()
        .into_iter()
        .map(|q| (q.s, q.p, q.o))
        .collect();
    let to_set: BTreeSet<TripleKey> = to
        .state_quads()
        .into_iter()
        .map(|q| (q.s, q.p, q.o))
        .collect();

    let quad_deletes: Vec<Quad> = from_set
        .difference(&to_set)
        .map(|(s, p, o)| Quad::triple(s.clone(), p.clone(), o.clone()))
        .collect();
    let quad_inserts: Vec<Quad> = to_set
        .difference(&from_set)
        .map(|(s, p, o)| Quad::triple(s.clone(), p.clone(), o.clone()))
        .collect();

    let new_time = if to.current_time() > from.current_time() {
        Some(to.current_time())
    } else {
        None
    };

    let mut actor_candidates: BTreeSet<String> = BTreeSet::new();
    for q in to.state_quads() {
        if let Term::NamedNode(n) = &q.s {
            actor_candidates.insert(n.0.clone());
        }
        if let Term::NamedNode(n) = &q.o {
            actor_candidates.insert(n.0.clone());
        }
    }
    for rec in intents {
        if let Some(a) = &rec.actor {
            actor_candidates.insert(a.clone());
        }
        match &rec.kind {
            IntentKind::StepAction { invocation } => {
                actor_candidates.insert(invocation.actor.clone());
            }
            IntentKind::Mutate { cognition_adds, .. } => {
                for c in cognition_adds {
                    actor_candidates.insert(c.holder.clone());
                }
            }
            _ => {}
        }
    }
    let mut cognition_adds: Vec<CognitionAssertion> = Vec::new();
    for actor in actor_candidates {
        let from_c = from.cognition_for(&actor);
        let to_c = to.cognition_for(&actor);
        for a in to_c {
            if !from_c.contains(&a) {
                cognition_adds.push(a);
            }
        }
    }

    let from_th = from.threshold_states();
    let mut threshold_updates = BTreeMap::new();
    for (tid, st) in to.threshold_states() {
        if from_th.get(&tid) != Some(&st) {
            threshold_updates.insert(tid, st);
        }
    }

    let from_ev_ids: BTreeSet<String> = from.events().into_iter().map(|e| e.event_id).collect();
    let events: Vec<CommittedEvent> = to
        .events()
        .into_iter()
        .filter(|e| !from_ev_ids.contains(&e.event_id))
        .collect();

    let (updated_mechanisms, schema_inferred_quads) = if to.schema_digest() != from.schema_digest()
    {
        let bundle = to.mechanisms().cloned();
        let inf = match bundle.as_ref() {
            Some(b) => Some(kernel.dynamics.derive_schema_inferred(b, to.prefixes())?),
            None => None,
        };
        (bundle, inf)
    } else {
        (None, None)
    };

    let from_gates: BTreeMap<WriteGateKey, WriteGate> = from
        .write_gates()
        .into_iter()
        .map(|g| {
            (
                (g.subject.clone(), g.predicate.clone(), g.object.clone()),
                g,
            )
        })
        .collect();
    let to_gates: BTreeMap<WriteGateKey, WriteGate> = to
        .write_gates()
        .into_iter()
        .map(|g| {
            (
                (g.subject.clone(), g.predicate.clone(), g.object.clone()),
                g,
            )
        })
        .collect();
    let mut gate_updates = Vec::new();
    for key in from_gates.keys() {
        if !to_gates.contains_key(key) {
            gate_updates.push(GateUpdate::Clear(key.clone()));
        }
    }
    for (key, gate) in &to_gates {
        if from_gates.get(key) != Some(gate) {
            gate_updates.push(GateUpdate::Set(gate.clone()));
        }
    }

    Ok(WorldDelta {
        world_id: world.clone(),
        branch_id: target_branch.clone(),
        new_time,
        quad_deletes,
        quad_inserts,
        cognition_adds,
        threshold_updates,
        events,
        updated_mechanisms,
        schema_inferred_quads,
        gate_updates,
        reveal_cursor: None,
    })
}

pub(crate) fn is_commutative_pure_mutate(
    src_intents: &[IntentRecord],
    tgt_intents: &[IntentRecord],
) -> bool {
    if tgt_intents.is_empty() {
        return false;
    }
    let Some(src_sp) = collect_mutate_sp(src_intents) else {
        return false;
    };
    let Some(tgt_sp) = collect_mutate_sp(tgt_intents) else {
        return false;
    };
    src_sp.is_disjoint(&tgt_sp)
}

fn collect_mutate_sp(intents: &[IntentRecord]) -> Option<BTreeSet<SubjectPredKey>> {
    let mut keys = BTreeSet::new();
    for rec in intents {
        let IntentKind::Mutate {
            deletes, inserts, ..
        } = &rec.kind
        else {
            return None;
        };
        for iq in deletes.iter().chain(inserts.iter()) {
            let q = iq.to_quad();
            keys.insert((q.s, q.p));
        }
    }
    Some(keys)
}

fn collect_numeric_scalars(view: &dyn WorldView) -> BTreeMap<(String, String), f64> {
    let mut map = BTreeMap::new();
    for q in view.state_quads() {
        if let (Term::NamedNode(s), Term::Literal(lit)) = (&q.s, &q.o) {
            if let Ok(v) = lit.lexical.parse::<f64>() {
                if v.is_finite() {
                    map.insert((s.0.clone(), q.p.0.clone()), v);
                }
            }
        }
    }
    map
}

pub(crate) fn collect_integrator_resim_diagnostics(
    src_view: &dyn WorldView,
    replayed_view: &dyn WorldView,
    src_intents: &[IntentRecord],
    target: IntegratorKind,
) -> Vec<String> {
    let mut out = Vec::new();
    for rec in src_intents {
        if let IntentKind::ContinuousAdvance { budget, .. } = &rec.kind {
            if budget.integrator != target {
                out.push(format!(
                    "integrator_resimulated: seq={} recorded={:?} replayed={target:?}",
                    rec.seq, budget.integrator
                ));
            }
        }
    }
    let recorded_nums = collect_numeric_scalars(src_view);
    let replayed_nums = collect_numeric_scalars(replayed_view);
    let mut diff_count = 0usize;
    let mut max_diff = 0.0_f64;
    for (k, &rec_v) in &recorded_nums {
        if let Some(&rep_v) = replayed_nums.get(k) {
            let d = (rep_v - rec_v).abs();
            if d > 0.0 {
                diff_count += 1;
                if d > max_diff {
                    max_diff = d;
                }
                if diff_count <= 64 {
                    out.push(format!(
                        "integrator_stock_diff: subject={} predicate={} recorded={rec_v:.12} resimulated={rep_v:.12} abs_diff={d:.3e}",
                        k.0, k.1
                    ));
                }
            }
        }
    }
    out.push(format!(
        "integrator_resimulated_summary: target={target:?} diff_fields={diff_count} max_abs_diff={max_diff:.3e}"
    ));
    out
}
