//! Atomic `cas_lock` proposal commit & query transactions (`WP-P2-2b`).

use crate::branch_meta::load_cow_meta;
use crate::branch_proposals::{read_branch_proposals, write_proposal_record_raw};
use crate::branch_schema::collect_branch_schema_quads;
use crate::shacl_gate::validate_state_and_observability_shacl;
use crate::store::RdfWorldStore;
use crate::store_tx::{apply_world_delta_in_locked_tx, CommitProvMode};
use crate::store_tx_proposals::{abort_if_stale, persist_expired};
use rena_storage::{Dataset, WriteTx};
use rena_world_spi::{
    parse_rfc3339_utc_secs, validate_proposal_id, ProposalDecideRequest, ProposalQueryFilter,
    ProposalRecord, ProposalStatus, SpiError, SpiResult, StepReceiptMeta, WorldDelta,
    DEFAULT_PROPOSAL_ANCHORED_AT,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_proposal_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    proposal_id: &str,
    req: &ProposalDecideRequest,
    prepared_base_head: &str,
    delta: &WorldDelta,
    receipt_meta: &StepReceiptMeta,
) -> SpiResult<ProposalRecord>
where
    D::G: Send + Sync,
{
    let anchored_at = req
        .anchored_at
        .as_deref()
        .unwrap_or(DEFAULT_PROPOSAL_ANCHORED_AT);
    let now_secs = parse_rfc3339_utc_secs(anchored_at)?;

    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let mut g = store.graph()?;
    let (meta, mut snap) = store.load_snapshot_with_meta_on_graph(&g, world, branch)?;
    let current_head = snap.head_digest.clone();
    let all = read_branch_proposals(&g, world, branch)?;

    // 1. Check commit idempotency FIRST inside `cas_lock` (never falsely fail Stale on retry).
    if let Some(ref key) = req.idempotency_key {
        if let Some(existing) = all.iter().find(|r| {
            r.status == ProposalStatus::Committed
                && (r.commit_idempotency_key.as_deref() == Some(key.as_str())
                    || r.idempotency_key.as_deref() == Some(key.as_str()))
        }) {
            if existing.proposal_id == proposal_id {
                return Ok(existing.clone());
            }
            return Err(SpiError::ProposalIdempotencyConflict(format!(
                "commit idempotency_key '{key}' already committed proposal '{}'",
                existing.proposal_id
            )));
        }
    }

    let mut rec = all
        .into_iter()
        .find(|r| r.proposal_id == proposal_id)
        .ok_or_else(|| {
            SpiError::NotFound(format!(
                "proposal '{proposal_id}' not found on branch '{branch}'"
            ))
        })?;

    if rec.status == ProposalStatus::Committed {
        return Err(SpiError::InvalidProposalTransition(format!(
            "proposal '{}' already committed with exec_id '{}'",
            rec.proposal_id,
            rec.committed_exec_id.as_deref().unwrap_or("")
        )));
    }
    if rec.status == ProposalStatus::Expired {
        return Err(SpiError::ProposalExpired {
            proposal_id: rec.proposal_id,
            expires_at: rec.expires_at,
            anchored_at: anchored_at.to_string(),
        });
    }
    if rec.status == ProposalStatus::Rejected {
        return Err(SpiError::InvalidProposalTransition(format!(
            "proposal '{}' is rejected",
            rec.proposal_id
        )));
    }

    // 2. Deterministic anchored TTL check BEFORE Stale (`Expired > Stale`).
    let exp_secs = parse_rfc3339_utc_secs(&rec.expires_at)?;
    if now_secs >= exp_secs {
        return Err(persist_expired(store, g, world, branch, rec, anchored_at)?);
    }

    // 3. Lazy Stale check (`base_head != current_head`) BEFORE transition / approval validation on already-stale,
    // and check Approved requirement.
    if rec.status == ProposalStatus::Stale {
        return Err(SpiError::ProposalStale {
            proposal_id: rec.proposal_id,
            base_head: rec.base_head,
            current_head,
        });
    }
    (g, rec) = abort_if_stale(
        store,
        g,
        world,
        branch,
        rec,
        Some(prepared_base_head),
        true,
        &current_head,
        anchored_at,
    )?;
    if rec.status != ProposalStatus::Approved {
        return Err(SpiError::InvalidProposalTransition(format!(
            "commit requires 'approved', got '{}'",
            rec.status.as_str()
        )));
    }

    // 4. Single-tx atomic CommitChassis delta commit + raw :proposals ledger update (bypassing RecordingTx).
    let old_mech_quads = if delta.updated_mechanisms.is_some() {
        collect_branch_schema_quads(&g, world, branch)
    } else {
        Vec::new()
    };
    let before_gates = snap.write_gates.clone();
    let previous_head = snap.head_digest.clone();
    snap.apply_delta(delta)?;
    if let Some(ref mech) = delta.updated_mechanisms {
        crate::shacl_mech::validate_mechanism_bundle_shacl(&g, world, branch, mech)?;
    }
    validate_state_and_observability_shacl(
        &g,
        world,
        &snap.triples,
        snap.mechanisms.as_deref(),
        &snap.prefixes,
    )?;

    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let receipt = apply_world_delta_in_locked_tx(
        &g,
        tx.as_mut(),
        &meta,
        &snap,
        &old_mech_quads,
        &before_gates,
        &previous_head,
        delta,
        receipt_meta,
        CommitProvMode::Normal { intents: &[] },
        Some(anchored_at),
    )?;
    rec.status = ProposalStatus::Committed;
    rec.committed_exec_id = receipt.exec_id.clone();
    rec.committed_head = Some(receipt.new_head.clone());
    rec.commit_idempotency_key = req.idempotency_key.clone();
    rec.decided_by = req.decided_by.clone().or(rec.decided_by);
    rec.decision_reason = req.reason.clone().or(rec.decision_reason);
    rec.updated_at = anchored_at.to_string();
    write_proposal_record_raw(&g, tx.as_mut(), world, branch, &rec)?;
    drop(g);
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    if let (true, Some(arc), Some(d)) = (
        delta.updated_mechanisms.is_some(),
        snap.mechanisms,
        snap.schema_digest,
    ) {
        store.put_schema_cache(d, arc)?;
    }
    Ok(rec)
}

pub(crate) fn query_proposals_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    filter: &ProposalQueryFilter,
) -> SpiResult<Vec<ProposalRecord>> {
    if let Some(ref pid) = filter.proposal_id {
        validate_proposal_id(pid)?;
    }
    let g = store.graph()?;
    let meta = load_cow_meta(&g, world, branch)?;
    let current_head = meta.head_digest;
    let records = read_branch_proposals(&g, world, branch)?;
    let mut out = Vec::new();
    for mut rec in records {
        if let Some(ref pid) = filter.proposal_id {
            if &rec.proposal_id != pid {
                continue;
            }
        }
        if let Some(ref at) = filter.anchored_at {
            rec.status = rec.effective_status(&current_head, at)?;
        }
        if let Some(want_status) = filter.status {
            if rec.status != want_status {
                continue;
            }
        }
        out.push(rec);
    }
    Ok(out)
}
