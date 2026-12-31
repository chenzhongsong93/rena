//! 领域中立断言重分类原子提交（`POST /lo/commit` 的 `reclassify_assertions_to_belief`）。

use crate::branch_store::{
    apply_branch_delta_in_tx, apply_delta_in_memory_vecs, apply_delta_to_canonical_in_tx,
    branch_head_string, ensure_branch_live, guard_delta_quads,
};
use crate::refs_commit::check_cas_against_view;
use crate::runtime::{DatasetLoRuntime, DatasetRefResolver};
use rena_lo_engine::{
    append_feed_events_in_tx_with_floor, enforce_mode_r_commit_firewall_on_view,
    prepare_open_and_facts_on_commit, CanonicalSnapshotView, SchemaEpochService,
};
use rena_lo_ops::{
    build_reclassify_to_belief_quads, format_ref_compact, lo_parse_uint, sha256_hex, LO_RDF_TYPE,
};
use rena_lo_spi::{
    lo_conflict_err, now_epoch_ms, AuthorityMode, BeliefReclassifySpec, CasTarget, LoError,
    LoFeedEventPayload, LoRef, LoResult, LoSnapshotView, OpenQuotaConfig, RefResolverReadPort,
    LO_SYS_RECLASSIFY_TX_ID, RMETA_BELIEF, RMETA_CURSOR,
};
use rena_rdf::term::{Quad, Term};
use rena_storage::{Dataset, WriteTx};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
pub fn commit_reclassify_ref<D: Dataset + Send + Sync>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    target: &LoRef,
    base_adds: &[Quad],
    base_deletes: &[Quad],
    specs: &[BeliefReclassifySpec],
    cas: &CasTarget,
    cancel: Option<&AtomicBool>,
) -> LoResult<Value> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    let target_tag = format_ref_compact(target);
    let tx_digest = sha256_hex(
        format!(
            "{ds_name}:{target_tag}:{}",
            serde_json::to_string(specs).unwrap_or_default()
        )
        .as_bytes(),
    );
    let reclassify_tx_id = format!("rc_{}", &tx_digest[..12]);
    let mut adds = base_adds.to_vec();
    let mut fw_adds = base_adds.to_vec();
    let mut deletes = base_deletes.to_vec();
    let mut retracted_count = 0usize;
    let mut belief_records_added = 0usize;
    let mut max_cursor = 0u64;
    for (idx, spec) in specs.iter().enumerate() {
        let item_tx = format!("{reclassify_tx_id}_{idx}");
        let (ra, rd) = build_reclassify_to_belief_quads(spec, None, &item_tx)?;
        retracted_count += rd.len();
        belief_records_added += ra
            .iter()
            .filter(|q| {
                q.p.0 == LO_RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_BELIEF)
            })
            .count();
        max_cursor = max_cursor.max(spec.cursor);
        fw_adds.extend(
            ra.iter()
                .filter(|q| q.p.0 != LO_SYS_RECLASSIFY_TX_ID)
                .cloned(),
        );
        adds.extend(ra);
        deletes.extend(rd);
    }
    guard_delta_quads::<D>(runtime, &adds, &deletes, "/reclassify_assertions_to_belief")?;
    let now = now_epoch_ms();
    match target {
        LoRef::Canonical { .. } => {
            let (mode, canonical_graphs, _) = epoch_svc.control_metadata(dataset)?;
            if mode == AuthorityMode::Upstream {
                return Err(LoError::AuthorityConflict(
                    "canonical assertion reclassification denied under Mode U (upstream authority)"
                        .into(),
                ));
            }
            let ep_entry = epoch_svc.active_epoch(dataset, incarnation, ds_name)?;
            let _gate = runtime
                .write_gate
                .acquire_wait(Duration::from_secs(5), cancel)?;
            let mut tx = dataset
                .begin_write_wait(Duration::from_secs(5))
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let live_view =
                CanonicalSnapshotView::capture(dataset, ds_name, incarnation, 0, None, None)?;
            check_cas_against_view(
                cas,
                live_view.effective_state_generation(),
                live_view.graph_generations(),
                live_view.active_epoch(),
                true,
            )?;
            let commit_cursor = adds
                .iter()
                .filter(|q| q.p.0 == RMETA_CURSOR)
                .filter_map(|q| lo_parse_uint(&q.o))
                .max()
                .unwrap_or(max_cursor);
            enforce_mode_r_commit_firewall_on_view(
                &live_view,
                ep_entry.as_deref(),
                &fw_adds,
                &deletes,
                commit_cursor,
            )?;
            let live_snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let txid = tx
                .pending_txid()
                .unwrap_or(live_view.dataset_generation().saturating_add(1));
            let touched = apply_delta_to_canonical_in_tx(
                tx.as_mut(),
                &live_snap,
                &canonical_graphs,
                &adds,
                &deletes,
                txid,
            )?;
            let mut feed_events = vec![LoFeedEventPayload::AssertionsReclassified {
                reclassify_tx_id: reclassify_tx_id.clone(),
                cursor: max_cursor,
                retracted_count,
                belief_records_added,
            }];
            feed_events.extend(prepare_open_and_facts_on_commit(
                tx.as_mut(),
                &live_snap,
                ep_entry.as_deref(),
                &adds,
                &deletes,
                &OpenQuotaConfig::default(),
                commit_cursor,
            )?);
            let fg = append_feed_events_in_tx_with_floor(
                tx.as_mut(),
                &live_snap,
                txid,
                Some(max_cursor),
                now,
                &feed_events,
                runtime.feed_high_water(),
            )?;
            drop(live_snap);
            tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
            if let Some(&g) = fg.last() {
                runtime.advance_feed_high_water(g);
            }
            Ok(json!({
                "committed": true,
                "ref": { "kind": "canonical" },
                "reclassify_tx_id": reclassify_tx_id,
                "retracted_count": retracted_count,
                "belief_records_added": belief_records_added,
                "state_generation": txid,
                "touched_graphs": touched,
                "feed_generation": fg.first().copied(),
                "etag": format!("\"canonical:{txid}\""),
            }))
        }
        LoRef::Branch { name, head } => {
            let _gate = runtime
                .write_gate
                .acquire_wait(Duration::from_secs(5), cancel)?;
            let mut tx = dataset
                .begin_write_wait(Duration::from_secs(5))
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let live_snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let meta = ensure_branch_live(runtime, &live_snap, name, now)?;
            let cur_head = branch_head_string(&live_snap, &meta);
            if let Some(exp) = cas.head_digest.as_deref().or(head.as_deref()) {
                if exp != cur_head {
                    return Err(lo_conflict_err(
                        "ref_generation_mismatch",
                        format!("branch head mismatch: expected '{exp}', got '{cur_head}'"),
                        "/cas/head_digest",
                    ));
                }
            }
            apply_branch_delta_in_tx(tx.as_mut(), &live_snap, name, &adds, &deletes)?;
            let txid = tx
                .pending_txid()
                .unwrap_or(meta.base_state_gen.saturating_add(1));
            drop(live_snap);
            tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
            let new_head = format!("branch:{name}:{txid}");
            Ok(json!({
                "committed": true,
                "ref": { "kind": "branch", "name": name, "head": new_head },
                "reclassify_tx_id": reclassify_tx_id,
                "retracted_count": retracted_count,
                "belief_records_added": belief_records_added,
                "state_generation": txid,
                "etag": format!("\"{new_head}\""),
            }))
        }
        LoRef::Overlay { id } => {
            let resolver = DatasetRefResolver {
                dataset,
                runtime,
                dataset_incarnation: incarnation,
                default_cursor: 0,
            };
            let _ = resolver.resolve_read(ds_name, target, None, None, None)?;
            let mut ov_map = runtime
                .overlays
                .write()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            let Some(ov) = ov_map.get_mut(id) else {
                return Err(LoError::NotFound(format!("overlay '{id}' not found")));
            };
            apply_delta_in_memory_vecs(&mut ov.adds, &mut ov.deletes, &adds, &deletes);
            let etag = format!("\"overlay:{id}:{}:{}\"", ov.base_state_gen, ov.adds.len());
            Ok(json!({
                "committed": true,
                "ref": { "kind": "overlay", "id": id },
                "reclassify_tx_id": reclassify_tx_id,
                "retracted_count": retracted_count,
                "belief_records_added": belief_records_added,
                "delta_add_count": ov.adds.len(),
                "delta_delete_count": ov.deletes.len(),
                "etag": etag,
            }))
        }
    }
}
