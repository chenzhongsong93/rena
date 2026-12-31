//! Mode U 章节回滚幂等重算状态机 `canonical:reconcile`（`T-21`，Wave 2/Wave 3）。

use crate::canonical_snapshot::CanonicalSnapshotView;
use crate::feed::append_feed_events_in_tx_with_floor;
use crate::schema_epoch::SchemaEpochService;
use crate::schema_epoch_io::{non_neg_int_lit, read_authority_mode_explicit, str_lit_plain};
use crate::{check_cancel, is_reserved_system_graph, tx_replace_control_prop, CONTROL_SUBJECT};
pub use rena_lo_ops::BuiltInOpenLifecycleReconciler;
use rena_lo_ops::{lo_parse_uint, prepare_open_reconcile_delta};
use rena_lo_spi::{
    now_epoch_ms, AuthorityMode, LoError, LoFeedEventPayload, LoResult, LoSnapshotView,
    LoWriteGate, MetaBindings, OpenLifecycleReconciler, OpenReconcileDelta, ReconcileRequestDto,
    ReconcileResponseDto, SchemaEpochSnapshot, LO_CONTROL_GRAPH, LO_OPEN_FACTS_GRAPH,
    LO_OPEN_SLOTS_GRAPH, LO_SYS_ARCHIVED_SLOT_FLOOR, LO_SYS_CURSOR_WATERMARK,
    LO_SYS_LAST_RECONCILE_KEY, LO_SYS_LAST_RECONCILE_RESULT, RMETA_CURSOR,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const MAX_RECONCILE_RETRIES: usize = 16;

pub struct EpochOpenLifecycleReconciler {
    pub epoch_service: Arc<SchemaEpochService>,
}

impl std::fmt::Debug for EpochOpenLifecycleReconciler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochOpenLifecycleReconciler").finish()
    }
}

impl OpenLifecycleReconciler for EpochOpenLifecycleReconciler {
    fn prepare_reconcile_delta(
        &self,
        post_rollback_snap: &dyn LoSnapshotView,
        epoch: &SchemaEpochSnapshot,
        cursor_watermark: u64,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<OpenReconcileDelta> {
        let cached = self.epoch_service.cached_entry(
            post_rollback_snap.dataset_incarnation(),
            post_rollback_snap.dataset_name(),
        );
        prepare_open_reconcile_delta(
            post_rollback_snap,
            epoch,
            cached.as_deref().map(|e| e.ontology_index.as_ref()),
            cursor_watermark,
            cancel,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn execute_reconcile<D: Dataset>(
    dataset: &D,
    write_gate: &LoWriteGate,
    epoch_service: &SchemaEpochService,
    reconciler: &dyn OpenLifecycleReconciler,
    dataset_incarnation: usize,
    dataset_name: &str,
    req: &ReconcileRequestDto,
    cancel: Option<&AtomicBool>,
) -> LoResult<ReconcileResponseDto> {
    execute_reconcile_with_floor(
        dataset,
        write_gate,
        epoch_service,
        reconciler,
        dataset_incarnation,
        dataset_name,
        req,
        cancel,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_reconcile_with_floor<D: Dataset>(
    dataset: &D,
    write_gate: &LoWriteGate,
    epoch_service: &SchemaEpochService,
    reconciler: &dyn OpenLifecycleReconciler,
    dataset_incarnation: usize,
    dataset_name: &str,
    req: &ReconcileRequestDto,
    cancel: Option<&AtomicBool>,
    min_feed_gen_floor: u64,
) -> LoResult<ReconcileResponseDto> {
    check_cancel(cancel)?;
    {
        let pre = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(e.to_string()))?;
        if let Some(replay) =
            check_idempotent_replay(&pre, req.idempotency_key.as_deref(), dataset_name)?
        {
            return Ok(replay);
        }
        check_not_compacted_below_floor(&pre, req.cursor_watermark)?;
        check_canonical_not_ahead(&pre, req.cursor_watermark)?;
    }

    let _gate = write_gate.acquire_wait(Duration::from_secs(10), cancel)?;
    let active_ep = epoch_service.active_epoch(dataset, dataset_incarnation, dataset_name)?;
    let fallback_ep = SchemaEpochSnapshot {
        epoch: active_ep.as_ref().map_or(0, |e| e.snapshot.epoch),
        activated_at_state_gen: active_ep
            .as_ref()
            .map_or(0, |e| e.snapshot.activated_at_state_gen),
        schema_digest: active_ep
            .as_ref()
            .map(|e| e.snapshot.schema_digest.clone())
            .unwrap_or_default(),
        bindings: active_ep.as_ref().map_or_else(
            || Arc::new(MetaBindings::default()),
            |e| Arc::clone(&e.snapshot.bindings),
        ),
        warnings: Vec::new(),
    };
    let ep_ref = active_ep.as_ref().map_or(&fallback_ep, |e| &e.snapshot);

    for _attempt in 0..MAX_RECONCILE_RETRIES {
        check_cancel(cancel)?;
        let v_before = dataset.committed_version();
        let snap_view = CanonicalSnapshotView::capture(
            dataset,
            dataset_name,
            dataset_incarnation,
            req.cursor_watermark,
            None,
            None,
        )?;
        let delta =
            reconciler.prepare_reconcile_delta(&snap_view, ep_ref, req.cursor_watermark, cancel)?;

        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::Storage(e.to_string()))?;
        let live_snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(e.to_string()))?;
        if let Some(replay) =
            check_idempotent_replay(&live_snap, req.idempotency_key.as_deref(), dataset_name)?
        {
            return Ok(replay);
        }
        let v_now = dataset.committed_version();
        if v_now != v_before {
            drop(live_snap);
            drop(tx);
            continue;
        }
        check_not_compacted_below_floor(&live_snap, req.cursor_watermark)?;
        check_canonical_not_ahead(&live_snap, req.cursor_watermark)?;

        let (slots_nn, facts_nn) = (
            NamedNode::new(LO_OPEN_SLOTS_GRAPH),
            NamedNode::new(LO_OPEN_FACTS_GRAPH),
        );
        for q in &delta.remove_open_quads {
            tx.remove(&Quad {
                g: Some(slots_nn.clone()),
                ..q.clone()
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
        }
        for q in &delta.add_open_quads {
            tx.insert(&Quad {
                g: Some(slots_nn.clone()),
                ..q.clone()
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
        }
        for q in &delta.remove_open_fact_quads {
            tx.remove(&Quad {
                g: Some(facts_nn.clone()),
                ..q.clone()
            })
            .map_err(|e| LoError::Storage(e.to_string()))?;
        }

        let txid = tx.pending_txid().unwrap_or(v_now.unwrap_or(0) + 1);
        let mode = read_authority_mode_explicit(&live_snap)?.unwrap_or(AuthorityMode::Upstream);
        let mut events = vec![LoFeedEventPayload::CursorReconciled {
            cursor_watermark: req.cursor_watermark,
            truncated_open_slots: delta.truncated_open_slots,
            truncated_open_facts: delta.truncated_open_facts,
            reset_tension_entries: delta.reset_tension_entries_count,
        }];
        events.extend(delta.post_reconcile_forced_events);
        let gens = append_feed_events_in_tx_with_floor(
            tx.as_mut(),
            &live_snap,
            txid,
            Some(req.cursor_watermark),
            now_epoch_ms(),
            &events,
            min_feed_gen_floor,
        )?;
        let resp = ReconcileResponseDto {
            dataset: dataset_name.to_string(),
            authority_mode: mode,
            mode: req.mode,
            cursor_watermark: req.cursor_watermark,
            reconciled_generation: *gens.last().unwrap_or(&0),
            state_generation: txid,
            idempotent_replay: false,
            truncated_open_slots: delta.truncated_open_slots,
            truncated_open_facts: delta.truncated_open_facts,
            reset_tension_entries: delta.reset_tension_entries_count,
        };
        persist_reconcile_control_state(
            tx.as_mut(),
            &live_snap,
            req.cursor_watermark,
            req.idempotency_key.as_deref(),
            &resp,
        )?;
        drop(live_snap);
        tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
        return Ok(resp);
    }
    Err(LoError::WriteConflict("reconcile retries exhausted".into()))
}

fn check_idempotent_replay<G: Graph>(
    snap: &G,
    key_opt: Option<&str>,
    dataset_name: &str,
) -> LoResult<Option<ReconcileResponseDto>> {
    let Some(req_key) = key_opt.filter(|k| !k.is_empty()) else {
        return Ok(None);
    };
    let (ctrl_g, subj) = (
        NamedNode::new(LO_CONTROL_GRAPH),
        Term::NamedNode(NamedNode::new(CONTROL_SUBJECT)),
    );
    let read_lit = |p: &str| {
        snap.quads_in_graph(&ctrl_g, Some(&subj), Some(&NamedNode::new(p)), None)
            .find_map(|q| {
                if let Term::Literal(l) = q.o {
                    Some(l.lexical)
                } else {
                    None
                }
            })
    };
    if read_lit(LO_SYS_LAST_RECONCILE_KEY).as_deref() != Some(req_key) {
        return Ok(None);
    }
    if let Some(mut dto) = read_lit(LO_SYS_LAST_RECONCILE_RESULT)
        .and_then(|s| serde_json::from_str::<ReconcileResponseDto>(&s).ok())
    {
        if dto.dataset == dataset_name {
            dto.idempotent_replay = true;
            return Ok(Some(dto));
        }
    }
    Ok(None)
}

fn check_not_compacted_below_floor<G: Graph>(snap: &G, watermark: u64) -> LoResult<()> {
    let (ctrl_g, subj, pred) = (
        NamedNode::new(LO_CONTROL_GRAPH),
        Term::NamedNode(NamedNode::new(CONTROL_SUBJECT)),
        NamedNode::new(LO_SYS_ARCHIVED_SLOT_FLOOR),
    );
    if let Some(floor) = snap
        .quads_in_graph(&ctrl_g, Some(&subj), Some(&pred), None)
        .filter_map(|q| lo_parse_uint(&q.o))
        .max()
    {
        if watermark < floor {
            return Err(LoError::Structured {
                status: 409,
                code: "RECONCILE_HISTORY_COMPACTED".into(),
                message: format!(
                    "cursor_watermark {watermark} is below compacted archived slot floor {floor}"
                ),
                details: serde_json::json!({ "pointer": "/cursor_watermark", "cursor_watermark": watermark, "archived_slot_floor": floor }),
            });
        }
    }
    Ok(())
}

fn check_canonical_not_ahead<G: Graph>(snap: &G, watermark: u64) -> LoResult<()> {
    let cp = NamedNode::new(RMETA_CURSOR);
    let mut max_c = snap
        .quads(None, Some(&cp), None)
        .filter_map(|q| lo_parse_uint(&q.o))
        .max()
        .unwrap_or(0);
    for gn in snap
        .named_graphs()
        .filter(|g| !is_reserved_system_graph(&g.0))
    {
        max_c = max_c.max(
            snap.quads_in_graph(&gn, None, Some(&cp), None)
                .filter_map(|q| lo_parse_uint(&q.o))
                .max()
                .unwrap_or(0),
        );
    }
    if max_c > watermark {
        return Err(LoError::Structured {
            status: 409,
            code: "canonical_cursor_ahead_of_watermark".into(),
            message: format!(
                "canonical rmeta:cursor ({max_c}) is ahead of cursor_watermark ({watermark})"
            ),
            details: serde_json::json!({ "pointer": "/cursor_watermark", "cursor_watermark": watermark, "canonical_cursor": max_c }),
        });
    }
    Ok(())
}

fn persist_reconcile_control_state<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    watermark: u64,
    idem_key: Option<&str>,
    resp: &ReconcileResponseDto,
) -> LoResult<()> {
    let mut replace = vec![(LO_SYS_CURSOR_WATERMARK, non_neg_int_lit(watermark))];
    let res_json = serde_json::to_string(resp).map_err(|e| LoError::Internal(e.to_string()))?;
    if let Some(k) = idem_key.filter(|k| !k.is_empty()) {
        replace.push((LO_SYS_LAST_RECONCILE_KEY, str_lit_plain(k)));
        replace.push((LO_SYS_LAST_RECONCILE_RESULT, str_lit_plain(&res_json)));
    }
    for (p_iri, obj) in replace {
        tx_replace_control_prop(tx, live_snap, p_iri, obj)?;
    }
    Ok(())
}
