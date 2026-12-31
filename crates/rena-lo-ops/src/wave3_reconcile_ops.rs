//! Living Ontology v2 Wave 3 纯生命期重算与 Reifier 归因辅助（从 `rena-lo-engine` 下沉至 SPI）。

use crate::open_eliminator::{
    lo_parse_uint, lo_term_key, DefaultConflictEliminator, MetaOntologyIndex, RDF_REIFIES, RDF_TYPE,
};
use crate::wave3_rdf_helpers::{parse_open_slot_records, serialize_open_slot_record};
use rena_lo_spi::error::{LoError, LoResult};
use rena_lo_spi::lo_contract::{
    AblationSpec, JsonTerm, JsonTripleTerm, LoFeedEventPayload, LoSnapshotView,
    OpenLifecycleReconciler, OpenReconcileDelta, PerspectivalReclassifyHintDto,
    SchemaEpochSnapshot, Truth4,
};
use rena_lo_spi::rmeta_vocab::{
    LO_SYS_FACT_CURSOR, LO_SYS_SLOT_CURSOR, RMETA_BELIEF, RMETA_CURSOR, RMETA_HOLDER, RMETA_NS,
};
use rena_lo_spi::wave3_contract::{OpenLifecycleStatus, OpenSlotRecord};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS_NS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL_NS: &str = "http://www.w3.org/2002/07/owl#";
const SH_NS: &str = "http://www.w3.org/ns/shacl#";
const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";

/// 无 `SchemaEpochService` 缓存状态的纯内置生命期重算器（保留单元结构体向后兼容）
#[derive(Debug, Default)]
pub struct BuiltInOpenLifecycleReconciler;

impl OpenLifecycleReconciler for BuiltInOpenLifecycleReconciler {
    fn prepare_reconcile_delta(
        &self,
        post_rollback_snap: &dyn LoSnapshotView,
        epoch: &SchemaEpochSnapshot,
        cursor_watermark: u64,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<OpenReconcileDelta> {
        prepare_open_reconcile_delta(post_rollback_snap, epoch, None, cursor_watermark, cancel)
    }
}

/// Carbon B4：同时覆含 `Active`/`Collapsed`/`Contradicted`/`Forced` 四态的开放生命期原子对账增量计算
pub fn prepare_open_reconcile_delta(
    post_rollback_snap: &dyn LoSnapshotView,
    epoch: &SchemaEpochSnapshot,
    index_override: Option<&MetaOntologyIndex>,
    cursor_watermark: u64,
    cancel: Option<&AtomicBool>,
) -> LoResult<OpenReconcileDelta> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    let mut slot_quads = Vec::new();
    let mut slot_groups: BTreeMap<String, Vec<Quad>> = BTreeMap::new();
    post_rollback_snap.visit_open_slots(&mut |q| {
        slot_groups
            .entry(slot_id_key(&q.s))
            .or_default()
            .push(q.clone());
        slot_quads.push(q.clone());
        true
    });
    let mut base_quads = Vec::new();
    post_rollback_snap.visit_merged_quads(None, None, None, false, &mut |q| {
        base_quads.push(q.clone());
        true
    });
    let fallback_idx = MetaOntologyIndex {
        functional_properties: epoch.bindings.functional_properties.clone(),
        perspectival_targets: epoch.bindings.perspectival_targets.clone(),
        ..Default::default()
    };
    let idx = index_override.unwrap_or(&fallback_idx);

    let (mut remove_open_quads, mut add_open_quads) = (Vec::new(), Vec::new());
    let (mut truncated_open_slots, mut post_reconcile_forced_events) = (0u32, Vec::new());
    let mut parsed_slots: BTreeMap<String, OpenSlotRecord> = BTreeMap::new();
    for mut slot in parse_open_slot_records(&slot_quads) {
        if !slot.status.is_reconcilable() {
            continue;
        }
        if slot.created_cursor > cursor_watermark {
            if let Some(old_qs) = slot_groups.remove(&slot.slot_iri) {
                remove_open_quads.extend(old_qs);
            }
            truncated_open_slots += 1;
            continue;
        }
        let prev_status = slot.status;
        let collapsed_after = slot.collapsed_cursor.is_some_and(|c| c > cursor_watermark);
        let value_missing = slot.status == OpenLifecycleStatus::Collapsed
            && slot
                .collapsed_value
                .as_ref()
                .and_then(|v| v.to_rdf_term().ok())
                .zip(slot.about.to_rdf_term().ok())
                .is_some_and(|(vt, at)| {
                    !post_rollback_snap.contains_triple(
                        &at,
                        &NamedNode::new(slot.on_property.clone()),
                        &vt,
                        false,
                    )
                });
        if collapsed_after || value_missing {
            slot.collapsed_value = None;
            slot.collapsed_cursor = None;
            slot.archived_cursor = None;
            slot.status = OpenLifecycleStatus::Active;
        }
        if slot.status != OpenLifecycleStatus::Collapsed {
            let (menu, next_status) = DefaultConflictEliminator::evaluate_slot(
                &slot,
                &base_quads,
                idx,
                &AblationSpec::default(),
            );
            slot.status = next_status;
            let reopened =
                prev_status == OpenLifecycleStatus::Active || collapsed_after || value_missing;
            if reopened
                && slot.candidates.len() >= slot.keep_open
                && menu.remaining_candidates.len() < slot.keep_open
                && matches!(
                    next_status,
                    OpenLifecycleStatus::Forced | OpenLifecycleStatus::Contradicted
                )
            {
                post_reconcile_forced_events.push(LoFeedEventPayload::SlotForced {
                    slot_iri: slot.slot_iri.clone(),
                    remaining_candidates: menu.remaining_candidates,
                    keep_open: menu.keep_open,
                    exhausted: menu.exhausted,
                });
            }
        }
        if collapsed_after || value_missing || slot.status != prev_status {
            if let Some(old_qs) = slot_groups.get(&slot.slot_iri) {
                remove_open_quads.extend(old_qs.clone());
            }
            add_open_quads.extend(serialize_open_slot_record(&slot));
        }
        parsed_slots.insert(slot.slot_iri.clone(), slot);
    }
    for (key, sq) in slot_groups {
        if parsed_slots.contains_key(&key) {
            continue;
        }
        let prune = sq.iter().any(|q| {
            matches!(q.p.0.as_str(), LO_SYS_SLOT_CURSOR | RMETA_CURSOR)
                && lo_parse_uint(&q.o).is_some_and(|c| c > cursor_watermark)
        });
        if prune {
            remove_open_quads.extend(sq);
            truncated_open_slots += 1;
        }
    }

    let mut fact_groups: BTreeMap<Term, Vec<Quad>> = BTreeMap::new();
    let mut fact_prune = BTreeSet::new();
    post_rollback_snap.visit_open_facts(&mut |q| {
        fact_groups.entry(q.s.clone()).or_default().push(q.clone());
        if matches!(q.p.0.as_str(), LO_SYS_FACT_CURSOR | RMETA_CURSOR)
            && lo_parse_uint(&q.o).is_some_and(|c| c > cursor_watermark)
        {
            fact_prune.insert(q.s.clone());
        }
        true
    });

    let mut remove_open_fact_quads = Vec::new();
    let truncated_open_facts = fact_prune.len() as u32;
    for s in &fact_prune {
        if let Some(qs) = fact_groups.remove(s) {
            remove_open_fact_quads.extend(qs);
        }
    }
    let reset_tension_entries_count = 0u32;

    Ok(OpenReconcileDelta {
        remove_open_quads,
        add_open_quads,
        remove_open_fact_quads,
        truncated_open_slots,
        truncated_open_facts,
        reset_tension_entries_count,
        post_reconcile_forced_events,
    })
}

pub fn is_vocab_or_meta_pred(p: &str) -> bool {
    p.starts_with(RDF_NS)
        || p.starts_with(RDFS_NS)
        || p.starts_with(OWL_NS)
        || p.starts_with(SH_NS)
        || p.starts_with(RMETA_NS)
        || p.starts_with(XSD_NS)
        || p.starts_with("urn:rena:lo:")
}

#[allow(clippy::type_complexity)]
pub fn collect_reifier_index(
    quads: &[Quad],
) -> (
    BTreeMap<(String, String, String), u64>,
    BTreeMap<(String, String, String), BTreeSet<String>>,
) {
    let mut by_subj: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
    for q in quads {
        by_subj.entry(lo_term_key(&q.s)).or_default().push(q);
    }
    let (mut cursors, mut holders) = (BTreeMap::new(), BTreeMap::new());
    for sq in by_subj.values() {
        let max_c = sq
            .iter()
            .filter(|q| q.p.0 == RMETA_CURSOR)
            .filter_map(|q| lo_parse_uint(&q.o))
            .max();
        let is_belief = sq.iter().any(|q| {
            q.p.0 == RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_BELIEF)
        });
        let holder = is_belief
            .then(|| {
                sq.iter().find_map(|q| match (&q.p.0, &q.o) {
                    (p, Term::NamedNode(n)) if p == RMETA_HOLDER => Some(n.0.clone()),
                    _ => None,
                })
            })
            .flatten();
        for q in sq.iter().filter(|q| q.p.0 == RDF_REIFIES) {
            if let Term::Triple(tt) = &q.o {
                let key = (lo_term_key(tt.s()), tt.p.0.clone(), lo_term_key(tt.o()));
                if let Some(c) = max_c {
                    let e = cursors.entry(key.clone()).or_insert(0);
                    *e = (*e).max(c);
                }
                if let Some(ref h) = holder {
                    holders
                        .entry(key)
                        .or_insert_with(BTreeSet::new)
                        .insert(h.clone());
                }
            }
        }
    }
    (cursors, holders)
}

#[allow(clippy::too_many_arguments)]
pub fn build_perspectival_reclassify_hint(
    shape_iri: &str,
    focus: &Term,
    path_iri: Option<&str>,
    base_quads: &[Quad],
    triple_cursors: &BTreeMap<(String, String, String), u64>,
    belief_holders: &BTreeMap<(String, String, String), BTreeSet<String>>,
    cursor: u64,
) -> Option<PerspectivalReclassifyHintDto> {
    let fkey = lo_term_key(focus);
    let mut asserted: Vec<(u64, &Quad)> = base_quads
        .iter()
        .filter(|q| &q.s == focus && path_iri.is_none_or(|p| q.p.0 == p) && q.p.0 != RDF_TYPE)
        .filter(|q| !is_vocab_or_meta_pred(&q.p.0))
        .map(|q| {
            let c = triple_cursors
                .get(&(fkey.clone(), q.p.0.clone(), lo_term_key(&q.o)))
                .copied()
                .unwrap_or(0);
            (c, q)
        })
        .collect();
    asserted.sort_by_key(|(c, _)| *c);
    let (old_cursor, old_q) = asserted.first().copied()?;
    let old_key = (fkey, old_q.p.0.clone(), lo_term_key(&old_q.o));
    let holders: Vec<String> = belief_holders
        .get(&old_key)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let proposed_new = asserted.last().and_then(|(_, nq)| {
        (nq.o != old_q.o).then(|| JsonTripleTerm {
            s: JsonTerm::from_rdf_term(&nq.s),
            p: nq.p.0.clone(),
            o: JsonTerm::from_rdf_term(&nq.o),
        })
    });
    Some(PerspectivalReclassifyHintDto {
        shape_or_property_iri: path_iri.unwrap_or(shape_iri).to_string(),
        conflicting_old_triple: JsonTripleTerm {
            s: JsonTerm::from_rdf_term(&old_q.s),
            p: old_q.p.0.clone(),
            o: JsonTerm::from_rdf_term(&old_q.o),
        },
        proposed_new_triple: proposed_new,
        old_asserted_cursor: (old_cursor > 0).then_some(old_cursor),
        current_cursor: cursor,
        affected_perspectives: holders.clone(),
        remote_belief_holders: holders,
        target_world_truth: Truth4::False,
        target_holder_belief: Truth4::True,
    })
}

fn slot_id_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        other => lo_term_key(other),
    }
}
