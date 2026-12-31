//! 统一 `Ref` 解析、TTL GC 清扫与 `:fork` 创建算子。

use crate::branch_store::{
    apply_branch_delta_in_tx, apply_delta_in_memory_vecs, branch_head_string, delete_branch_in_tx,
    format_ref_compact, list_branch_metas, read_branch_delta, read_branch_meta,
    write_branch_meta_in_tx, BranchMeta,
};
use crate::runtime::{
    next_ref_seq, try_make_pin_guard, ActiveOverlayRecord, DatasetLoRuntime, DatasetRefResolver,
};
use rena_lo_engine::SchemaEpochService;
pub use rena_lo_ops::parse_quad_inputs;
use rena_lo_ops::valid_ref_name;
use rena_lo_spi::{
    lo_bad_req, lo_branch_graph_iri, lo_conflict_err, now_epoch_ms, validate_user_delta_quads,
    AuthorityMode, ForkRequest, LoError, LoRef, LoResult, RefKindTag, RefResolverReadPort,
    RefSummaryDto,
};
use rena_storage::{Dataset, WriteTx};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 将 URL 路径或紧凑字符串 `{ref}` 解析为结构化 `LoRef`
pub fn parse_ref_spec<D: Dataset>(
    raw: &str,
    runtime: &DatasetLoRuntime,
    dataset: &D,
) -> LoResult<LoRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "canonical" {
        return Ok(LoRef::Canonical { generations: None });
    }
    if let Some(name) = trimmed.strip_prefix("branch:") {
        if name.trim().is_empty() {
            return Err(lo_bad_req(
                "/ref",
                "invalid_ref",
                "empty branch name",
                "branch:<name>",
            ));
        }
        return Ok(LoRef::Branch {
            name: name.trim().to_string(),
            head: None,
        });
    }
    if let Some(id) = trimmed.strip_prefix("overlay:") {
        if id.trim().is_empty() {
            return Err(lo_bad_req(
                "/ref",
                "invalid_ref",
                "empty overlay id",
                "overlay:<id>",
            ));
        }
        return Ok(LoRef::Overlay {
            id: id.trim().to_string(),
        });
    }
    let has_overlay = runtime
        .overlays
        .read()
        .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?
        .contains_key(trimmed);
    if has_overlay || runtime.is_tombstoned(&format!("overlay:{trimmed}"))? {
        return Ok(LoRef::Overlay {
            id: trimmed.to_string(),
        });
    }
    let snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
    if read_branch_meta(&snap, trimmed)?.is_some()
        || runtime.is_tombstoned(&format!("branch:{trimmed}"))?
    {
        return Ok(LoRef::Branch {
            name: trimmed.to_string(),
            head: None,
        });
    }
    if runtime.is_tombstoned(trimmed)? {
        return Err(lo_conflict_err(
            "ref_expired",
            format!("ref '{trimmed}' has expired and been reclaimed"),
            "/ref",
        ));
    }
    Err(LoError::NotFound(format!("ref '{trimmed}' not found")))
}

/// 确定性 TTL 清扫（锁外释放 PinGuard + 叶优先回收无存活子分支依赖的过期分枝）
pub fn sweep_expired_for_dataset<D: Dataset>(
    dataset: &D,
    runtime: &DatasetLoRuntime,
    now_ms: u64,
) -> LoResult<usize> {
    let mut swept = 0usize;
    let mut tomb_ids = Vec::new();
    let expired_overlays: Vec<ActiveOverlayRecord> = {
        let mut guard = runtime
            .overlays
            .write()
            .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
        let exp_keys: Vec<String> = guard
            .iter()
            .filter(|(_, r)| r.expires_at_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(exp_keys.len());
        for k in exp_keys {
            if let Some(rec) = guard.remove(&k) {
                tomb_ids.push(rec.id.clone());
                tomb_ids.push(format!("overlay:{}", rec.id));
                out.push(rec);
            }
        }
        out
    };
    swept += expired_overlays.len();
    drop(expired_overlays);

    let snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
    let mut metas = list_branch_metas(&snap)?;
    drop(snap);

    let mut expired_branches = Vec::new();
    loop {
        let live_parents: BTreeSet<String> = metas
            .iter()
            .filter(|m| m.expires_at_ms.is_none_or(|e| e > now_ms))
            .filter_map(|m| m.parent_branch.clone())
            .collect();
        let next_leaf = metas.iter().position(|m| {
            m.expires_at_ms.is_some_and(|e| e <= now_ms) && !live_parents.contains(&m.name)
        });
        let Some(pos) = next_leaf else {
            break;
        };
        expired_branches.push(metas.remove(pos).name);
    }

    if !expired_branches.is_empty() {
        let _gate = runtime
            .write_gate
            .acquire_wait(Duration::from_secs(5), None)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::Storage(e.to_string()))?;
        let live_snap = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(e.to_string()))?;
        for bname in &expired_branches {
            if let Some(meta) = read_branch_meta(&live_snap, bname)? {
                if meta.expires_at_ms.is_some_and(|e| e <= now_ms) {
                    delete_branch_in_tx(tx.as_mut(), &live_snap, bname)?;
                    tomb_ids.push(bname.clone());
                    tomb_ids.push(format!("branch:{bname}"));
                    swept += 1;
                }
            }
        }
        drop(live_snap);
        tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
        for bname in &expired_branches {
            runtime.remove_branch_pin(bname);
        }
    }

    let snap_after = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
    let earliest_branch_exp = list_branch_metas(&snap_after)?
        .into_iter()
        .filter_map(|m| m.expires_at_ms)
        .min();
    drop(snap_after);

    runtime.record_tombstones(&tomb_ids)?;
    runtime.recompute_min_expiry(earliest_branch_exp)?;
    Ok(swept)
}

pub fn fork_ref<D: Dataset + Send + Sync + 'static>(
    dataset: &Arc<D>,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    req: ForkRequest,
    cancel: Option<&AtomicBool>,
) -> LoResult<RefSummaryDto> {
    fork_ref_with_isolation(
        dataset,
        incarnation,
        ds_name,
        runtime,
        epoch_svc,
        req,
        false,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn fork_ref_with_isolation<D: Dataset + Send + Sync + 'static>(
    dataset: &Arc<D>,
    incarnation: usize,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    epoch_svc: &SchemaEpochService,
    req: ForkRequest,
    isolate_base: bool,
    cancel: Option<&AtomicBool>,
) -> LoResult<RefSummaryDto> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    let now = now_epoch_ms();
    sweep_expired_for_dataset(dataset.as_ref(), runtime, now)?;

    let quota = runtime.quota_snapshot()?;
    let (authority_mode, _cg, epoch) = epoch_svc.control_metadata(dataset.as_ref())?;
    if req
        .initial_adds
        .len()
        .saturating_add(req.initial_deletes.len())
        > quota.max_delta_quads_per_request
    {
        return Err(LoError::PayloadTooLarge(format!(
            "initial delta exceeds max {} quads",
            quota.max_delta_quads_per_request
        )));
    }
    validate_user_delta_quads(&req.initial_adds, &req.initial_deletes, "/delta")?;

    let resolver = DatasetRefResolver {
        dataset: dataset.as_ref(),
        runtime,
        dataset_incarnation: incarnation,
        default_cursor: 0,
    };
    let base_view = resolver.resolve_read(ds_name, &req.base_ref, None, None, None)?;
    let base_state_gen = base_view.effective_state_generation();
    drop(base_view);

    match req.kind {
        RefKindTag::Canonical => Err(lo_bad_req(
            "/kind",
            "cannot_fork_canonical",
            "cannot fork a canonical ref",
            "overlay or branch",
        )),
        RefKindTag::Overlay => fork_overlay_impl(
            dataset,
            ds_name,
            runtime,
            authority_mode,
            epoch,
            base_state_gen,
            &quota,
            req,
            now,
        ),
        RefKindTag::Branch => {
            // 在创建分支前先在锁外钉扎基态快照，保证分支读取隔离并发正典推进。
            let pin_pair = if !isolate_base {
                try_make_pin_guard(dataset)?
            } else {
                (crate::runtime::PinReleaseGuard::empty(), None)
            };
            let summary = fork_branch_impl(
                dataset.as_ref(),
                ds_name,
                runtime,
                authority_mode,
                epoch,
                base_state_gen,
                &quota,
                req,
                isolate_base,
                now,
                cancel,
            )?;
            if let Some(tid) = pin_pair.1 {
                runtime.register_branch_pin(summary.id.clone(), tid, pin_pair.0);
            }
            Ok(summary)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fork_overlay_impl<D: Dataset + Send + Sync + 'static>(
    dataset: &Arc<D>,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    authority_mode: AuthorityMode,
    epoch: u64,
    base_state_gen: u64,
    quota: &rena_lo_spi::LoQuotaPolicy,
    req: ForkRequest,
    now: u64,
) -> LoResult<RefSummaryDto> {
    if req.persistent {
        return Err(lo_bad_req(
            "/persistent",
            "persistent_overlay_unsupported",
            "overlays are always ephemeral and require TTL",
            "false",
        ));
    }
    let ttl = req.ttl_ms.unwrap_or(quota.default_overlay_ttl_ms);
    if ttl == 0 || ttl > quota.max_overlay_ttl_ms {
        return Err(lo_bad_req(
            "/ttl_ms",
            "ttl_exceeds_max",
            format!(
                "overlay ttl_ms={ttl} out of bounds 1..={}",
                quota.max_overlay_ttl_ms
            ),
            "1..=max_overlay_ttl_ms",
        ));
    }
    let id = match req.name {
        Some(ref raw) if valid_ref_name(raw) => raw.trim().to_string(),
        Some(ref raw) => {
            return Err(lo_bad_req(
                "/name",
                "invalid_ref_name",
                format!("invalid ref name '{raw}'"),
                "[a-zA-Z0-9._-]",
            ));
        }
        None => format!("ov-{}", next_ref_seq()),
    };

    let (mut adds, mut deletes, canonical_base) = match &req.base_ref {
        LoRef::Overlay { id: parent_id } => {
            let g = runtime
                .overlays
                .read()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            g.get(parent_id)
                .map(|r| (r.adds.clone(), r.deletes.clone(), r.base_ref.clone()))
                .unwrap_or_else(|| {
                    (
                        Vec::new(),
                        Vec::new(),
                        LoRef::Canonical { generations: None },
                    )
                })
        }
        other => (Vec::new(), Vec::new(), other.clone()),
    };
    apply_delta_in_memory_vecs(
        &mut adds,
        &mut deletes,
        &req.initial_adds,
        &req.initial_deletes,
    );

    let snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(format!("read default_graph failed: {e}")))?;
    let live_branches = list_branch_metas(&snap)?.len();
    drop(snap);

    let (pin_guard, pinned_ticket_id) = try_make_pin_guard(dataset)?;
    let expires_at_ms = now.saturating_add(ttl);

    let mut ov_map = runtime
        .overlays
        .write()
        .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
    if ov_map.contains_key(&id) {
        drop(ov_map);
        drop(pin_guard);
        return Err(lo_conflict_err(
            "ref_already_exists",
            format!("overlay '{id}' already exists"),
            "/name",
        ));
    }
    if ov_map.len() >= quota.max_active_overlays
        || ov_map.len().saturating_add(live_branches) >= quota.max_total_transient_refs
    {
        drop(ov_map);
        drop(pin_guard);
        return Err(LoError::QuotaExceeded(format!(
            "overlay/transient ref quota exceeded (max_active_overlays={})",
            quota.max_active_overlays
        )));
    }
    ov_map.insert(
        id.clone(),
        ActiveOverlayRecord {
            id: id.clone(),
            base_ref: canonical_base,
            base_state_gen,
            schema_epoch: epoch,
            created_at_ms: now,
            expires_at_ms,
            adds,
            deletes,
            pinned_ticket_id,
            pin_guard,
        },
    );
    drop(ov_map);
    runtime.note_expiry(expires_at_ms);

    Ok(RefSummaryDto {
        id: id.clone(),
        kind: RefKindTag::Overlay,
        reference: LoRef::Overlay { id: id.clone() },
        dataset: ds_name.to_string(),
        authority_mode,
        base_state_generation: base_state_gen,
        schema_epoch: epoch,
        persistent: false,
        created_at_ms: now,
        expires_at_ms: Some(expires_at_ms),
        etag: Some(format!("\"overlay:{id}:{base_state_gen}\"")),
    })
}

#[allow(clippy::too_many_arguments)]
fn fork_branch_impl<D: Dataset>(
    dataset: &D,
    ds_name: &str,
    runtime: &DatasetLoRuntime,
    authority_mode: AuthorityMode,
    epoch: u64,
    base_state_gen: u64,
    quota: &rena_lo_spi::LoQuotaPolicy,
    req: ForkRequest,
    isolate_base: bool,
    now: u64,
    cancel: Option<&AtomicBool>,
) -> LoResult<RefSummaryDto> {
    if req.persistent && authority_mode == AuthorityMode::Upstream {
        return Err(LoError::AuthorityConflict(
            "persistent branches are forbidden under upstream authority mode; specify TTL".into(),
        ));
    }
    let (ttl_opt, expires_opt) = if req.persistent {
        (None, None)
    } else {
        let ttl = req.ttl_ms.unwrap_or(quota.default_branch_ttl_ms);
        if ttl == 0 || ttl > quota.max_branch_ttl_ms {
            return Err(lo_bad_req(
                "/ttl_ms",
                "ttl_exceeds_max",
                format!(
                    "branch ttl_ms={ttl} out of bounds 1..={}",
                    quota.max_branch_ttl_ms
                ),
                "1..=max_branch_ttl_ms",
            ));
        }
        (Some(ttl), Some(now.saturating_add(ttl)))
    };
    let name = match req.name {
        Some(ref raw) if valid_ref_name(raw) => raw.trim().to_string(),
        Some(ref raw) => {
            return Err(lo_bad_req(
                "/name",
                "invalid_ref_name",
                format!("invalid branch name '{raw}'"),
                "[a-zA-Z0-9._-]",
            ));
        }
        None => format!("br-{}", next_ref_seq()),
    };
    let parent_branch = match &req.base_ref {
        LoRef::Branch { name: p, .. } => Some(p.clone()),
        _ => None,
    };

    let _gate = runtime
        .write_gate
        .acquire_wait(Duration::from_secs(5), cancel)?;
    let active_overlays = runtime
        .overlays
        .read()
        .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?
        .len();
    let mut tx = dataset
        .begin_write_wait(Duration::from_secs(5))
        .map_err(|e| LoError::Storage(e.to_string()))?;
    let live_snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(e.to_string()))?;
    if read_branch_meta(&live_snap, &name)?.is_some() {
        return Err(lo_conflict_err(
            "ref_already_exists",
            format!("branch '{name}' already exists"),
            "/name",
        ));
    }
    let live_branches = list_branch_metas(&live_snap)?.len();
    if live_branches >= quota.max_active_branches
        || live_branches.saturating_add(active_overlays) >= quota.max_total_transient_refs
    {
        return Err(LoError::QuotaExceeded(format!(
            "branch/transient ref quota exceeded (max_active_branches={})",
            quota.max_active_branches
        )));
    }

    let mut adds = Vec::new();
    let mut deletes = Vec::new();
    match &req.base_ref {
        LoRef::Branch { name: p, .. } => {
            let (pa, pd) = read_branch_delta(&live_snap, p);
            adds.extend(pa);
            deletes.extend(pd);
        }
        LoRef::Overlay { id: oid } => {
            let g = runtime
                .overlays
                .read()
                .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
            if let Some(ov) = g.get(oid) {
                adds.extend(ov.adds.clone());
                deletes.extend(ov.deletes.clone());
            }
        }
        LoRef::Canonical { .. } => {}
    }
    apply_delta_in_memory_vecs(
        &mut adds,
        &mut deletes,
        &req.initial_adds,
        &req.initial_deletes,
    );
    if let Some(ref p_name) = parent_branch {
        let mut depth = 1usize;
        let mut cur = p_name.clone();
        while let Some(pm) = read_branch_meta(&live_snap, &cur)? {
            depth += 1;
            if depth > 16 {
                return Err(lo_bad_req(
                    "/base_ref",
                    "branch_depth_exceeded",
                    "nested parent_branch chain exceeds max depth 16",
                    "depth <= 16",
                ));
            }
            match pm.parent_branch {
                Some(next) if next != cur => cur = next,
                _ => break,
            }
        }
    }
    let meta = BranchMeta {
        name: name.clone(),
        graph_iri: lo_branch_graph_iri(&name),
        base_ref: format_ref_compact(&req.base_ref),
        created_at_ms: now,
        ttl_ms: ttl_opt,
        expires_at_ms: expires_opt,
        base_state_gen,
        persistent: req.persistent,
        parent_branch,
        isolate_base,
    };
    write_branch_meta_in_tx(tx.as_mut(), &meta)?;
    apply_branch_delta_in_tx(tx.as_mut(), &live_snap, &name, &adds, &deletes)?;
    drop(live_snap);
    tx.commit().map_err(|e| LoError::Storage(e.to_string()))?;
    if let Some(exp) = expires_opt {
        runtime.note_expiry(exp);
    }
    let snap_after = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(e.to_string()))?;
    let head = branch_head_string(&snap_after, &meta);
    drop(snap_after);
    Ok(RefSummaryDto {
        id: name.clone(),
        kind: RefKindTag::Branch,
        reference: LoRef::Branch {
            name,
            head: Some(head.clone()),
        },
        dataset: ds_name.to_string(),
        authority_mode,
        base_state_generation: base_state_gen,
        schema_epoch: epoch,
        persistent: req.persistent,
        created_at_ms: now,
        expires_at_ms: expires_opt,
        etag: Some(format!("\"{head}\"")),
    })
}
