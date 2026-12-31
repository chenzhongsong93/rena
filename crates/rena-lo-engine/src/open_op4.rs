//! Living Ontology v2 `OP4` 延迟坍缩读算子、`:open_facts` 自生长与零迁移晋升（Wave 3）。

use crate::schema_epoch::{CompiledEpochEntry, SchemaEpochService};
use crate::schema_epoch_io::non_neg_int_lit;
use crate::{check_cancel, tx_replace_control_prop, CONTROL_SUBJECT};
use rena_lo_ops::{
    is_vocab_or_meta_pred, lo_parse_uint, lo_term_key, parse_open_slot_records,
    serialize_open_slot_record, DefaultConflictEliminator, MetaOntologyIndex, LO_RDF_REIFIES,
    LO_RDF_TYPE,
};
use rena_lo_spi::{
    AblationSpec, EpistemicStageOutput, JsonTerm, LoError, LoFeedEventPayload, LoResult,
    LoSnapshotView, OpenAwakenOutput, OpenCollapseReadOp, OpenLifecycleStatus, OpenQuotaConfig,
    SchemaEpochSnapshot, LO_CONTROL_GRAPH, LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH,
    LO_SYS_ARCHIVED_SLOT_FLOOR, LO_SYS_FACT_CURSOR, LO_SYS_FACT_OBSERVED_COUNT,
    LO_SYS_FACT_PREDICATE, LO_SYS_FACT_PROMOTED_EPOCH, LO_SYS_SLOT_STATUS, RMETA_OPEN,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Graph, WriteTx};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub struct DefaultOpenCollapseOp {
    epoch_service: Option<Arc<SchemaEpochService>>,
}

impl DefaultOpenCollapseOp {
    pub fn new(epoch_service: Arc<SchemaEpochService>) -> Self {
        Self {
            epoch_service: Some(epoch_service),
        }
    }
    pub fn stateless() -> Self {
        Self {
            epoch_service: None,
        }
    }
}

impl OpenCollapseReadOp for DefaultOpenCollapseOp {
    fn inspect_on_awaken(
        &self,
        snap: &dyn LoSnapshotView,
        epoch: &SchemaEpochSnapshot,
        _epistemic: &EpistemicStageOutput,
        _touched: &BTreeSet<String>,
        ablation: &AblationSpec,
        _include_open_facts: bool,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<OpenAwakenOutput> {
        check_cancel(cancel)?;
        if ablation.disable_open_collapse {
            return Ok(OpenAwakenOutput::default());
        }
        // Carbon B3 铁律：OP4 严格只消费正典四元组（绝不读取 :open_facts）
        let mut slot_quads = Vec::new();
        snap.visit_open_slots(&mut |q| {
            slot_quads.push(q.clone());
            true
        });
        if slot_quads.is_empty() {
            let mut has_open = false;
            snap.visit_merged_quads(None, None, None, false, &mut |q| {
                if q.p.0 == LO_SYS_SLOT_STATUS
                    || (q.p.0 == LO_RDF_TYPE
                        && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_OPEN))
                {
                    has_open = true;
                    return false;
                }
                true
            });
            if !has_open {
                return Ok(OpenAwakenOutput::default());
            }
        }
        let mut base_buf = Vec::new();
        let base_quads = crate::borrowed_or_collect(snap, false, None, &mut base_buf);
        let cached = self
            .epoch_service
            .as_ref()
            .and_then(|svc| svc.cached_entry(snap.dataset_incarnation(), snap.dataset_name()));
        let fallback_idx = MetaOntologyIndex {
            functional_properties: epoch.bindings.functional_properties.clone(),
            perspectival_targets: epoch.bindings.perspectival_targets.clone(),
            ..Default::default()
        };
        let index = cached
            .as_ref()
            .map_or(&fallback_idx, |e| e.ontology_index.as_ref());

        // 合并 Mode U/Overlay 正典中的 rmeta:Open 与受管 :open_slots 槽位（受管记录状态优先）
        let mut merged_slots: BTreeMap<String, rena_lo_spi::OpenSlotRecord> =
            parse_open_slot_records(base_quads)
                .into_iter()
                .map(|r| (r.slot_iri.clone(), r))
                .collect();
        for rec in parse_open_slot_records(&slot_quads) {
            merged_slots.insert(rec.slot_iri.clone(), rec);
        }
        let mut collapse_menus = Vec::new();
        for slot in merged_slots.into_values() {
            if slot.status == OpenLifecycleStatus::Archived {
                continue;
            }
            let (menu, _) =
                DefaultConflictEliminator::evaluate_slot(&slot, base_quads, index, ablation);
            collapse_menus
                .push(serde_json::to_value(menu).map_err(|e| LoError::Internal(e.to_string()))?);
        }
        Ok(OpenAwakenOutput { collapse_menus })
    }
}

/// 在 Mode R 提交事务内维护 `:open_facts` 自生长与 `:open_slots` 生命周期（Carbon B3/B4）
#[allow(clippy::too_many_arguments)]
pub fn prepare_open_and_facts_on_commit<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    epoch_entry: Option<&CompiledEpochEntry>,
    adds: &[Quad],
    deletes: &[Quad],
    quota: &OpenQuotaConfig,
    cursor: u64,
) -> LoResult<Vec<LoFeedEventPayload>> {
    let mut events = Vec::new();
    let default_idx = MetaOntologyIndex::default();
    let idx = epoch_entry.map_or(&default_idx, |e| e.ontology_index.as_ref());
    let (facts_g, slots_g) = (
        NamedNode::new(LO_OPEN_FACTS_GRAPH),
        NamedNode::new(LO_OPEN_SLOTS_GRAPH),
    );

    // 1. 野生三元组自生长写入 :open_facts 与阈值候选检测
    let existing_facts: Vec<Quad> = live_snap
        .quads_in_graph(&facts_g, None, None, None)
        .collect();
    let mut pred_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut tracked_subjs: BTreeSet<String> = BTreeSet::new();
    for q in &existing_facts {
        tracked_subjs.insert(lo_term_key(&q.s));
        if q.p.0 == LO_SYS_FACT_PREDICATE {
            if let Term::NamedNode(pn) = &q.o {
                *pred_counts.entry(pn.0.clone()).or_insert(0) += 1;
            }
        }
    }
    let mut wild_adds = Vec::new();
    for q in adds {
        if is_vocab_or_meta_pred(&q.p.0)
            || matches!(&q.s, Term::NamedNode(sn) if sn.0.starts_with("urn:rena:lo:"))
            || idx.declared_predicates.contains(&q.p.0)
        {
            continue;
        }
        let fact_iri = format!("urn:rena:lo:open_fact/{}", short_hash(q));
        let key = format!("iri:{fact_iri}");
        if tracked_subjs.contains(&key) {
            continue;
        }
        if tracked_subjs.len() >= quota.max_open_facts_entries {
            return Err(LoError::QuotaExceeded(format!(
                ":open_facts entries exceed max_open_facts_entries ({})",
                quota.max_open_facts_entries
            )));
        }
        tracked_subjs.insert(key);
        wild_adds.push((fact_iri, q));
    }
    let mut threshold_emitted = BTreeSet::new();
    for (fact_iri, q) in wild_adds {
        let fn_node = Term::NamedNode(NamedNode::new(fact_iri));
        let tt = Term::Triple(Arc::new(TripleTerm::new(
            q.s.clone(),
            q.p.clone(),
            q.o.clone(),
        )));
        let new_cnt = {
            let e = pred_counts.entry(q.p.0.clone()).or_insert(0);
            *e += 1;
            *e
        };
        for row in [
            Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()),
            Quad::triple(fn_node.clone(), NamedNode::new(LO_RDF_REIFIES), tt),
            Quad::triple(
                fn_node.clone(),
                NamedNode::new(LO_SYS_FACT_CURSOR),
                non_neg_int_lit(cursor),
            ),
            Quad::triple(
                fn_node.clone(),
                NamedNode::new(LO_SYS_FACT_PREDICATE),
                Term::NamedNode(q.p.clone()),
            ),
            Quad::triple(
                fn_node,
                NamedNode::new(LO_SYS_FACT_OBSERVED_COUNT),
                non_neg_int_lit(new_cnt),
            ),
        ] {
            tx.insert(&Quad {
                g: Some(facts_g.clone()),
                ..row
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
        }
        if new_cnt >= quota.schema_growth_threshold && threshold_emitted.insert(q.p.0.clone()) {
            events.push(LoFeedEventPayload::SchemaGrowthCandidate {
                predicate_iri: q.p.0.clone(),
                observed_count: new_cnt,
            });
        }
    }

    // 2. 开放槽位创建、正典坍缩与归档配额 (8_192)
    let old_slot_quads: Vec<Quad> = live_snap
        .quads_in_graph(&slots_g, None, None, None)
        .collect();
    let mut slots: BTreeMap<String, rena_lo_spi::OpenSlotRecord> =
        parse_open_slot_records(&old_slot_quads)
            .into_iter()
            .map(|r| (r.slot_iri.clone(), r))
            .collect();
    let incoming_slots = parse_open_slot_records(adds);
    let mut newly_created = BTreeSet::new();
    let mut dirty_slots = BTreeSet::new();
    for mut rec in incoming_slots {
        if !slots.contains_key(&rec.slot_iri) {
            newly_created.insert(rec.slot_iri.clone());
        }
        if rec.created_cursor == 0 {
            rec.created_cursor = cursor;
        }
        dirty_slots.insert(rec.slot_iri.clone());
        slots.insert(rec.slot_iri.clone(), rec);
    }

    let needs_pre_canonical = slots
        .iter()
        .any(|(iri, s)| !newly_created.contains(iri) && s.status == OpenLifecycleStatus::Active);
    let pre_canonical = if needs_pre_canonical {
        collect_post_canonical(live_snap, &[], &[])
    } else {
        Vec::new()
    };
    let post_canonical = collect_post_canonical(live_snap, adds, deletes);
    let active_count = slots
        .values()
        .filter(|s| s.status != OpenLifecycleStatus::Archived)
        .count();
    if active_count > quota.max_active_open_slots {
        return Err(LoError::QuotaExceeded(format!(
            "active open slots {active_count} exceed quota {}",
            quota.max_active_open_slots
        )));
    }

    let add_triples: HashSet<(String, String, String)> = adds
        .iter()
        .map(|q| (lo_term_key(&q.s), q.p.0.clone(), lo_term_key(&q.o)))
        .collect();
    for slot in slots.values_mut() {
        if slot.status == OpenLifecycleStatus::Archived {
            continue;
        }
        if let Some(val) = adds.iter().find_map(|q| {
            (slot.about.to_rdf_term().ok().as_ref() == Some(&q.s)
                && q.p.0 == slot.on_property
                && add_triples.contains(&(lo_term_key(&q.s), q.p.0.clone(), lo_term_key(&q.o))))
            .then(|| JsonTerm::from_rdf_term(&q.o))
        }) {
            slot.status = OpenLifecycleStatus::Collapsed;
            slot.collapsed_value = Some(val);
            slot.collapsed_cursor = Some(cursor);
            dirty_slots.insert(slot.slot_iri.clone());
            continue;
        }
        let prev_status = slot.status;
        let is_new_slot = newly_created.contains(&slot.slot_iri);
        let (menu, next_status) = DefaultConflictEliminator::evaluate_slot(
            slot,
            &post_canonical,
            idx,
            &AblationSpec::default(),
        );
        if next_status != prev_status {
            let mut emit_forced = false;
            if !is_new_slot
                && prev_status == OpenLifecycleStatus::Active
                && matches!(
                    next_status,
                    OpenLifecycleStatus::Forced | OpenLifecycleStatus::Contradicted
                )
                && menu.remaining_candidates.len() < slot.keep_open
            {
                let (pre_menu, _) = DefaultConflictEliminator::evaluate_slot(
                    slot,
                    &pre_canonical,
                    idx,
                    &AblationSpec::default(),
                );
                emit_forced = pre_menu.remaining_candidates.len() >= slot.keep_open;
            }
            slot.status = next_status;
            if matches!(
                next_status,
                OpenLifecycleStatus::Forced | OpenLifecycleStatus::Contradicted
            ) {
                slot.collapsed_cursor = Some(cursor);
            }
            dirty_slots.insert(slot.slot_iri.clone());
            if emit_forced {
                events.push(LoFeedEventPayload::SlotForced {
                    slot_iri: slot.slot_iri.clone(),
                    remaining_candidates: menu.remaining_candidates,
                    keep_open: menu.keep_open,
                    exhausted: menu.exhausted,
                });
            }
        }
    }

    // 归档配额裁剪与 FLOOR 持久化（Carbon B4：默认 8_192）
    let mut archived_list: Vec<(u64, String)> = slots
        .values()
        .filter(|s| s.status == OpenLifecycleStatus::Archived)
        .map(|s| {
            (
                s.archived_cursor.unwrap_or(s.created_cursor),
                s.slot_iri.clone(),
            )
        })
        .collect();
    archived_list.sort();
    let mut removed_slots = BTreeSet::new();
    if archived_list.len() > quota.max_archived_open_slots {
        let evict_n = archived_list.len() - quota.max_archived_open_slots;
        let mut floor = 0u64;
        for (ac, siri) in archived_list.into_iter().take(evict_n) {
            floor = floor.max(ac);
            slots.remove(&siri);
            removed_slots.insert(siri);
        }
        update_archived_floor(tx, live_snap, floor)?;
    }

    for q in old_slot_quads {
        let key = match &q.s {
            Term::NamedNode(n) => n.0.clone(),
            Term::BlankNode(b) => format!("_:{b}"),
            _ => continue,
        };
        if dirty_slots.contains(&key) || removed_slots.contains(&key) {
            tx.remove(&Quad {
                g: Some(slots_g.clone()),
                ..q
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
        }
    }
    for siri in dirty_slots {
        if let Some(rec) = slots.get(&siri) {
            for q in serialize_open_slot_record(rec) {
                tx.insert(&q).map_err(|e| LoError::Storage(e.to_string()))?;
            }
        }
    }

    Ok(events)
}

/// Schema 纪元升级时零迁移晋升匹配的 `:open_facts` 野生三元组
pub fn promote_open_facts_on_epoch_switch<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    new_epoch: u64,
    new_index: &MetaOntologyIndex,
) -> LoResult<u32> {
    let facts_g = NamedNode::new(LO_OPEN_FACTS_GRAPH);
    let mut by_subj: BTreeMap<String, Vec<Quad>> = BTreeMap::new();
    for q in live_snap.quads_in_graph(&facts_g, None, None, None) {
        if q.p.0 == LO_SYS_FACT_PREDICATE || q.p.0 == LO_SYS_FACT_PROMOTED_EPOCH {
            by_subj.entry(lo_term_key(&q.s)).or_default().push(q);
        }
    }
    let mut promoted = 0u32;
    for sq in by_subj.values() {
        if sq.iter().any(|q| q.p.0 == LO_SYS_FACT_PROMOTED_EPOCH) {
            continue;
        }
        let Some(first) = sq.first() else { continue };
        let matches = sq.iter().any(|q| {
            q.p.0 == LO_SYS_FACT_PREDICATE
                && matches!(&q.o, Term::NamedNode(p) if new_index.declared_predicates.contains(&p.0))
        });
        if matches {
            tx.insert(&Quad {
                g: Some(facts_g.clone()),
                s: first.s.clone(),
                p: NamedNode::new(LO_SYS_FACT_PROMOTED_EPOCH),
                o: non_neg_int_lit(new_epoch),
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
            promoted += 1;
        }
    }
    Ok(promoted)
}

fn update_archived_floor<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    new_floor: u64,
) -> LoResult<()> {
    let cur = live_snap
        .quads_in_graph(
            &NamedNode::new(LO_CONTROL_GRAPH),
            Some(&Term::NamedNode(NamedNode::new(CONTROL_SUBJECT))),
            Some(&NamedNode::new(LO_SYS_ARCHIVED_SLOT_FLOOR)),
            None,
        )
        .filter_map(|old| lo_parse_uint(&old.o))
        .max()
        .unwrap_or(0);
    tx_replace_control_prop(
        tx,
        live_snap,
        LO_SYS_ARCHIVED_SLOT_FLOOR,
        non_neg_int_lit(cur.max(new_floor)),
    )
}

fn collect_post_canonical<G: Graph>(snap: &G, adds: &[Quad], deletes: &[Quad]) -> Vec<Quad> {
    let dels: HashSet<(Term, NamedNode, Term)> = deletes
        .iter()
        .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
        .collect();
    let mut out: Vec<Quad> = snap
        .quads(None, None, None)
        .filter(|q| !dels.contains(&(q.s.clone(), q.p.clone(), q.o.clone())))
        .collect();
    for q in adds {
        if q.p.0 != LO_RDF_TYPE || !matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_OPEN) {
            out.push(Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()));
        }
    }
    out
}

use rena_lo_ops::short_quad_hash as short_hash;
