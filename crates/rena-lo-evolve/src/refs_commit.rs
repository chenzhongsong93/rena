//! 统一 `Ref` 查询、删除、CAS 提交、合入（`:merge`/`:promote`）、回退（`:revert`）与 `/sparql` 算子。

use crate::branch_store::{
    apply_branch_delta_in_tx, apply_delta_in_memory_vecs, apply_delta_to_canonical_in_tx,
    branch_head_string, branch_to_summary, delete_branch_in_tx, ensure_branch_live,
    guard_delta_quads, list_branch_metas, read_branch_delta,
};
use crate::refs_ops::sweep_expired_for_dataset;
use crate::runtime::{DatasetLoRuntime, DatasetRefResolver};
use rena_lo_engine::{
    append_feed_events_in_tx_with_floor, diff_sparql_update_on_view,
    enforce_mode_r_commit_firewall_on_view, prepare_open_and_facts_on_commit,
    CanonicalSnapshotView, SchemaEpochService,
};
use rena_lo_ops::lo_parse_uint;
use rena_lo_spi::{
    lo_bad_req, lo_branch_graph_iri, lo_conflict_err, now_epoch_ms, AuthorityMode, CasTarget,
    LoError, LoFeedEventPayload, LoRef, LoResult, LoSnapshotView, OpenQuotaConfig, RefKindTag,
    RefResolverReadPort, RefSummaryDto, RMETA_CURSOR,
};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, WriteTx};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn canonical_summary(
    ds_name: &str,
    authority_mode: AuthorityMode,
    schema_epoch: u64,
    can_view: &CanonicalSnapshotView,
) -> RefSummaryDto {
    let base_gen = can_view.effective_state_generation();
    RefSummaryDto {
        id: "canonical".into(),
        kind: RefKindTag::Canonical,
        reference: can_view.resolved_ref().clone(),
        dataset: ds_name.to_string(),
        authority_mode,
        base_state_generation: base_gen,
        schema_epoch,
        persistent: true,
        created_at_ms: 0,
        expires_at_ms: None,
        etag: Some(format!("\"canonical:{base_gen}\"")),
    }
}

pub fn list_refs<D: Dataset>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
) -> LoResult<Vec<RefSummaryDto>> {
    let now = now_epoch_ms();
    let _ = sweep_expired_for_dataset(dataset, runtime, now);
    let (authority_mode, _, epoch) = epoch_svc.control_metadata(dataset)?;
    let can_view = CanonicalSnapshotView::capture(dataset, ds_name, incarnation, 0, None, None)?;
    let snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;

    let mut out = vec![canonical_summary(ds_name, authority_mode, epoch, &can_view)];
    for meta in list_branch_metas(&snap)? {
        if meta.expires_at_ms.is_none_or(|e| e > now) {
            out.push(branch_to_summary(
                &snap,
                ds_name,
                authority_mode,
                epoch,
                &meta,
            ));
        }
    }
    let ov_guard = runtime
        .overlays
        .read()
        .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
    for ov in ov_guard.values() {
        if ov.expires_at_ms > now {
            out.push(RefSummaryDto {
                id: ov.id.clone(),
                kind: RefKindTag::Overlay,
                reference: LoRef::Overlay { id: ov.id.clone() },
                dataset: ds_name.to_string(),
                authority_mode,
                base_state_generation: ov.base_state_gen,
                schema_epoch: ov.schema_epoch,
                persistent: false,
                created_at_ms: ov.created_at_ms,
                expires_at_ms: Some(ov.expires_at_ms),
                etag: Some(format!("\"overlay:{}:{}\"", ov.id, ov.base_state_gen)),
            });
        }
    }
    Ok(out)
}

pub fn get_ref<D: Dataset + Send + Sync>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    target: &LoRef,
) -> LoResult<RefSummaryDto> {
    let now = now_epoch_ms();
    let (authority_mode, _, epoch) = epoch_svc.control_metadata(dataset)?;
    match target {
        LoRef::Canonical { generations } => {
            let can_view = CanonicalSnapshotView::capture_with_options(
                dataset,
                ds_name,
                incarnation,
                0,
                generations.as_ref(),
                None,
                None,
                None,
                None,
            )?;
            Ok(canonical_summary(ds_name, authority_mode, epoch, &can_view))
        }
        LoRef::Branch { name, .. } => {
            let snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
            let meta = ensure_branch_live(runtime, &snap, name, now)?;
            Ok(branch_to_summary(
                &snap,
                ds_name,
                authority_mode,
                epoch,
                &meta,
            ))
        }
        LoRef::Overlay { id } => {
            let resolver = DatasetRefResolver {
                dataset,
                runtime,
                dataset_incarnation: incarnation,
                default_cursor: 0,
            };
            let _ = resolver.resolve_read(ds_name, target, None, None, None)?;
            let guard = runtime
                .overlays
                .read()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            let Some(ov) = guard.get(id) else {
                return Err(LoError::NotFound(format!("overlay '{id}' not found")));
            };
            Ok(RefSummaryDto {
                id: ov.id.clone(),
                kind: RefKindTag::Overlay,
                reference: LoRef::Overlay { id: ov.id.clone() },
                dataset: ds_name.to_string(),
                authority_mode,
                base_state_generation: ov.base_state_gen,
                schema_epoch: ov.schema_epoch,
                persistent: false,
                created_at_ms: ov.created_at_ms,
                expires_at_ms: Some(ov.expires_at_ms),
                etag: Some(format!("\"overlay:{}:{}\"", ov.id, ov.base_state_gen)),
            })
        }
    }
}

pub fn delete_ref<D: Dataset>(
    dataset: &D,
    runtime: &DatasetLoRuntime,
    target: &LoRef,
) -> LoResult<Value> {
    let now = now_epoch_ms();
    match target {
        LoRef::Canonical { .. } => Err(lo_bad_req(
            "/ref",
            "cannot_delete_canonical",
            "cannot delete canonical ref",
            "overlay or branch id",
        )),
        LoRef::Overlay { id } => {
            let removed = {
                let mut guard = runtime
                    .overlays
                    .write()
                    .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
                guard.remove(id)
            };
            let Some(rec) = removed else {
                if runtime.is_tombstoned(id)? || runtime.is_tombstoned(&format!("overlay:{id}"))? {
                    return Err(lo_conflict_err(
                        "ref_expired",
                        format!("overlay '{id}' has already expired"),
                        "/ref",
                    ));
                }
                return Err(LoError::NotFound(format!("overlay '{id}' not found")));
            };
            let expired = rec.expires_at_ms <= now;
            drop(rec);
            if expired {
                runtime.record_tombstones(&[id.clone(), format!("overlay:{id}")])?;
            }
            Ok(json!({ "deleted": true, "kind": "overlay", "id": id }))
        }
        LoRef::Branch { name, .. } => {
            let _gate = runtime
                .write_gate
                .acquire_wait(Duration::from_secs(5), None)?;
            let mut tx = dataset
                .begin_write_wait(Duration::from_secs(5))
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let live_snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let meta = ensure_branch_live(runtime, &live_snap, name, now)?;
            delete_branch_in_tx(tx.as_mut(), &live_snap, &meta.name)?;
            drop(live_snap);
            tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
            runtime.remove_branch_pin(&meta.name);
            Ok(json!({ "deleted": true, "kind": "branch", "id": name }))
        }
    }
}

pub fn check_cas_against_view(
    cas: &CasTarget,
    effective_gen: u64,
    graph_gens: &BTreeMap<String, u64>,
    schema_epoch: u64,
    required_for_canonical: bool,
) -> LoResult<()> {
    let has_any = cas.generation.is_some()
        || !cas.graph_generations.is_empty()
        || cas.head_digest.is_some()
        || cas.schema_epoch.is_some();
    if required_for_canonical && !has_any {
        return Err(LoError::PreconditionRequired(
            "canonical commit/promote under Mode R requires If-Match or cas generation".into(),
        ));
    }
    if let Some(exp_gen) = cas.generation {
        if exp_gen != effective_gen {
            return Err(lo_conflict_err(
                "ref_generation_mismatch",
                format!("expected canonical generation {exp_gen}, got {effective_gen}"),
                "/cas/generation",
            ));
        }
    }
    for (g, &exp) in &cas.graph_generations {
        if graph_gens.get(g).copied() != Some(exp) {
            return Err(lo_conflict_err(
                "ref_generation_mismatch",
                format!(
                    "expected graph '{g}' generation {exp}, got {:?}",
                    graph_gens.get(g)
                ),
                "/cas/graph_generations",
            ));
        }
    }
    if let Some(exp_ep) = cas.schema_epoch {
        if exp_ep != schema_epoch {
            return Err(LoError::EpochConflict {
                expected: exp_ep,
                actual: schema_epoch,
            });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn commit_ref<D: Dataset + Send + Sync>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    target: &LoRef,
    adds: &[Quad],
    deletes: &[Quad],
    cas: &CasTarget,
    cancel: Option<&AtomicBool>,
) -> LoResult<Value> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    guard_delta_quads::<D>(runtime, adds, deletes, "/delta")?;
    let now = now_epoch_ms();
    match target {
        LoRef::Canonical { .. } => {
            let (mode, canonical_graphs, _) = epoch_svc.control_metadata(dataset)?;
            if mode == AuthorityMode::Upstream {
                return Err(LoError::AuthorityConflict(
                    "canonical graph mutation denied under Mode U (upstream authority)".into(),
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
                .unwrap_or(0);
            enforce_mode_r_commit_firewall_on_view(
                &live_view,
                ep_entry.as_deref(),
                adds,
                deletes,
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
                adds,
                deletes,
                txid,
            )?;
            let mut feed_events = vec![LoFeedEventPayload::CanonicalUpdated {
                touched_graphs: touched.clone(),
            }];
            feed_events.extend(prepare_open_and_facts_on_commit(
                tx.as_mut(),
                &live_snap,
                ep_entry.as_deref(),
                adds,
                deletes,
                &OpenQuotaConfig::default(),
                commit_cursor,
            )?);
            let fg = append_feed_events_in_tx_with_floor(
                tx.as_mut(),
                &live_snap,
                txid,
                None,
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
                "state_generation": txid,
                "touched_graphs": touched,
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
            let exp_head = cas.head_digest.as_deref().or(head.as_deref());
            if let Some(exp) = exp_head {
                if exp != cur_head {
                    return Err(lo_conflict_err(
                        "ref_generation_mismatch",
                        format!("branch head mismatch: expected '{exp}', got '{cur_head}'"),
                        "/cas/head_digest",
                    ));
                }
            }
            apply_branch_delta_in_tx(tx.as_mut(), &live_snap, name, adds, deletes)?;
            let txid = tx
                .pending_txid()
                .unwrap_or(meta.base_state_gen.saturating_add(1));
            drop(live_snap);
            tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
            let new_head = format!("branch:{name}:{txid}");
            Ok(json!({
                "committed": true,
                "ref": { "kind": "branch", "name": name, "head": new_head },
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
            apply_delta_in_memory_vecs(&mut ov.adds, &mut ov.deletes, adds, deletes);
            let etag = format!("\"overlay:{id}:{}:{}\"", ov.base_state_gen, ov.adds.len());
            Ok(json!({
                "committed": true,
                "ref": { "kind": "overlay", "id": id },
                "delta_add_count": ov.adds.len(),
                "delta_delete_count": ov.deletes.len(),
                "etag": etag,
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn merge_or_promote_ref<D: Dataset + Send + Sync>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    source: &LoRef,
    target: &LoRef,
    cas: &CasTarget,
    delete_source: bool,
    cancel: Option<&AtomicBool>,
) -> LoResult<Value> {
    let resolver = DatasetRefResolver {
        dataset,
        runtime,
        dataset_incarnation: incarnation,
        default_cursor: 0,
    };
    let _ = resolver.resolve_read(ds_name, source, None, None, None)?;
    let (adds, deletes) = match source {
        LoRef::Branch { name, .. } => {
            let snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
            read_branch_delta(&snap, name)
        }
        LoRef::Overlay { id } => {
            let g = runtime
                .overlays
                .read()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            g.get(id)
                .map(|r| (r.adds.clone(), r.deletes.clone()))
                .unwrap_or_default()
        }
        LoRef::Canonical { .. } => {
            return Err(lo_bad_req(
                "/source",
                "invalid_merge_source",
                "cannot merge canonical into itself",
                "branch or overlay",
            ));
        }
    };
    let res = commit_ref(
        dataset,
        incarnation,
        ds_name,
        runtime,
        epoch_svc,
        target,
        &adds,
        &deletes,
        cas,
        cancel,
    )?;
    if delete_source {
        let _ = delete_ref(dataset, runtime, source);
    }
    Ok(res)
}

pub fn revert_ref<D: Dataset>(
    dataset: &D,
    runtime: &DatasetLoRuntime,
    target: &LoRef,
    cancel: Option<&AtomicBool>,
) -> LoResult<Value> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    let now = now_epoch_ms();
    match target {
        LoRef::Canonical { .. } => Err(lo_bad_req(
            "/ref",
            "cannot_revert_canonical",
            "use POST /refs/canonical:reconcile under Mode U",
            "branch or overlay",
        )),
        LoRef::Overlay { id } => {
            let mut g = runtime
                .overlays
                .write()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            let Some(ov) = g.get_mut(id) else {
                return Err(LoError::NotFound(format!("overlay '{id}' not found")));
            };
            if ov.expires_at_ms <= now {
                return Err(lo_conflict_err(
                    "ref_expired",
                    format!("overlay '{id}' has expired"),
                    "/ref",
                ));
            }
            ov.adds.clear();
            ov.deletes.clear();
            Ok(json!({ "reverted": true, "kind": "overlay", "id": id }))
        }
        LoRef::Branch { name, .. } => {
            let _gate = runtime
                .write_gate
                .acquire_wait(Duration::from_secs(5), cancel)?;
            let mut tx = dataset
                .begin_write_wait(Duration::from_secs(5))
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let live_snap = dataset
                .default_graph()
                .map_err(|e| LoError::Storage(e.to_string()))?;
            let _meta = ensure_branch_live(runtime, &live_snap, name, now)?;
            let _ = tx.drop_graph(&NamedNode::new(lo_branch_graph_iri(name)));
            drop(live_snap);
            tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
            Ok(json!({ "reverted": true, "kind": "branch", "id": name }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sparql_update_on_ref<D: Dataset + Send + Sync>(
    dataset: &D,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    target: &LoRef,
    sparql: &str,
    cas: &CasTarget,
    cancel: Option<&AtomicBool>,
) -> LoResult<Value> {
    let resolver = DatasetRefResolver {
        dataset,
        runtime,
        dataset_incarnation: incarnation,
        default_cursor: 0,
    };
    let view = resolver.resolve_read(ds_name, target, None, None, None)?;
    let (adds, deletes) = diff_sparql_update_on_view(&*view, sparql)?;
    commit_ref(
        dataset,
        incarnation,
        ds_name,
        runtime,
        epoch_svc,
        target,
        &adds,
        &deletes,
        cas,
        cancel,
    )
}
