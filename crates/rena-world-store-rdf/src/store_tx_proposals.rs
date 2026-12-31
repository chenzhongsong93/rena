//! Atomic `cas_lock`-guarded transactions for persistent `Proposal(Stale)` ledger (`WP-P2-2b`).

use crate::branch_meta::load_cow_meta;
use crate::branch_proposals::{
    read_branch_proposal_by_id, read_branch_proposals, write_proposal_record_raw,
};
use crate::store::RdfWorldStore;
use rena_storage::{Dataset, WriteTx};
use rena_world_spi::{
    format_rfc3339_utc_secs, parse_rfc3339_utc_secs, sha256_hex, validate_proposal_id,
    DiagnosticItem, HeadDigest, ProposalDecideAction, ProposalDecideRequest, ProposalRecord,
    ProposalStatus, ProposalSubmitRequest, ProposalWorkAction, SpiError, SpiResult,
    DEFAULT_PROPOSAL_ANCHORED_AT, DEFAULT_PROPOSAL_TTL_SECONDS, MAX_PROPOSAL_TTL_SECONDS,
};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct ProposalWorkUpdate {
    pub action: ProposalWorkAction,
    pub anchored_at: String,
    pub actor: Option<String>,
    pub observed_base_head: HeadDigest,
    pub verified_ok: bool,
    pub diagnostics: Vec<DiagnosticItem>,
    pub rehearsal_summary: Option<Value>,
}

pub(crate) fn persist_status_and_commit<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    g: D::G,
    world: &str,
    branch: &str,
    rec: &ProposalRecord,
) -> SpiResult<()> {
    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    write_proposal_record_raw(&g, tx.as_mut(), world, branch, rec)?;
    drop(g);
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))
}

pub(crate) fn persist_expired<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    g: D::G,
    world: &str,
    branch: &str,
    mut rec: ProposalRecord,
    anchored_at: &str,
) -> SpiResult<SpiError> {
    let expires_at = rec.expires_at.clone();
    let proposal_id = rec.proposal_id.clone();
    rec.status = ProposalStatus::Expired;
    rec.updated_at = anchored_at.to_string();
    persist_status_and_commit(store, g, world, branch, &rec)?;
    Ok(SpiError::ProposalExpired {
        proposal_id,
        expires_at,
        anchored_at: anchored_at.to_string(),
    })
}

fn reject_already_stale(rec: &ProposalRecord, current_head: &str) -> SpiResult<()> {
    if rec.status == ProposalStatus::Stale {
        return Err(SpiError::ProposalStale {
            proposal_id: rec.proposal_id.clone(),
            base_head: rec.base_head.clone(),
            current_head: current_head.to_string(),
        });
    }
    Ok(())
}

fn ensure_active_proposal<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    g: D::G,
    world: &str,
    branch: &str,
    rec: ProposalRecord,
    anchored_at: &str,
    now_secs: i64,
) -> SpiResult<(D::G, ProposalRecord)> {
    if rec.status == ProposalStatus::Expired {
        return Err(SpiError::ProposalExpired {
            proposal_id: rec.proposal_id,
            expires_at: rec.expires_at,
            anchored_at: anchored_at.to_string(),
        });
    }
    if rec.status.is_terminal() {
        return Err(SpiError::InvalidProposalTransition(format!(
            "proposal '{}' is in terminal status '{}'",
            rec.proposal_id,
            rec.status.as_str()
        )));
    }
    if now_secs >= parse_rfc3339_utc_secs(&rec.expires_at)? {
        return Err(persist_expired(store, g, world, branch, rec, anchored_at)?);
    }
    Ok((g, rec))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn abort_if_stale<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    g: D::G,
    world: &str,
    branch: &str,
    mut rec: ProposalRecord,
    observed_head: Option<&str>,
    check_rec_base: bool,
    current_head: &str,
    anchored_at: &str,
) -> SpiResult<(D::G, ProposalRecord)> {
    let mismatch = if check_rec_base && rec.base_head != current_head {
        Some(rec.base_head.clone())
    } else {
        observed_head
            .filter(|h| *h != current_head)
            .map(str::to_string)
    };
    let Some(base_head) = mismatch else {
        return Ok((g, rec));
    };
    let proposal_id = rec.proposal_id.clone();
    rec.status = ProposalStatus::Stale;
    rec.updated_at = anchored_at.to_string();
    persist_status_and_commit(store, g, world, branch, &rec)?;
    Err(SpiError::ProposalStale {
        proposal_id,
        base_head,
        current_head: current_head.to_string(),
    })
}

pub(crate) fn submit_proposal_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    req: &ProposalSubmitRequest,
) -> SpiResult<ProposalRecord>
where
    D::G: Send + Sync,
{
    let payload_digest = req.payload.payload_digest()?;
    let anchored_at = req
        .anchored_at
        .as_deref()
        .unwrap_or(DEFAULT_PROPOSAL_ANCHORED_AT);
    let now_secs = parse_rfc3339_utc_secs(anchored_at)?;
    let ttl_seconds = req
        .ttl_seconds
        .unwrap_or(DEFAULT_PROPOSAL_TTL_SECONDS)
        .min(MAX_PROPOSAL_TTL_SECONDS);
    let expires_at = format_rfc3339_utc_secs(now_secs.saturating_add(ttl_seconds as i64));

    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let g = store.graph()?;
    let meta = load_cow_meta(&g, world, branch)?;
    let current_head = meta.head_digest;
    let existing = read_branch_proposals(&g, world, branch)?;

    if let Some(ref key) = req.idempotency_key {
        if let Some(found) = existing
            .iter()
            .find(|r| r.idempotency_key.as_deref() == Some(key.as_str()))
        {
            if found.payload_digest == payload_digest {
                return Ok(found.clone());
            }
            return Err(SpiError::ProposalIdempotencyConflict(format!(
                "submit idempotency_key '{key}' already bound to proposal '{}' with different payload",
                found.proposal_id
            )));
        }
    }

    let proposal_id = match &req.proposal_id {
        Some(id) => {
            validate_proposal_id(id)?;
            id.clone()
        }
        None => {
            let seed = format!(
                "{world}\0{branch}\0{current_head}\0{payload_digest}\0{anchored_at}\0{}",
                req.idempotency_key.as_deref().unwrap_or("")
            );
            format!("prop-{}", &sha256_hex(seed.as_bytes())[..16])
        }
    };
    if let Some(found) = existing.iter().find(|r| r.proposal_id == proposal_id) {
        if found.payload_digest == payload_digest
            && req.idempotency_key.is_some()
            && found.idempotency_key == req.idempotency_key
        {
            return Ok(found.clone());
        }
        return Err(SpiError::ProposalIdempotencyConflict(format!(
            "proposal_id '{proposal_id}' already exists on branch '{branch}'"
        )));
    }

    let quota = store.quota_policy()?;
    let payload_bytes = serde_json::to_vec(&req.payload)
        .map_err(|e| SpiError::Storage(format!("serialize proposal payload failed: {e}")))?
        .len();
    if payload_bytes > quota.max_payload_bytes {
        return Err(SpiError::PayloadTooLarge(format!(
            "proposal payload ({payload_bytes} bytes) exceeds limit ({} bytes)",
            quota.max_payload_bytes
        )));
    }
    let active_count = existing
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                ProposalStatus::Draft
                    | ProposalStatus::Verified
                    | ProposalStatus::Rehearsed
                    | ProposalStatus::Approved
            )
        })
        .count();
    if active_count >= quota.max_active_proposals_per_branch {
        return Err(SpiError::QuotaExceeded(format!(
            "branch '{branch}' active proposals ({active_count}) reached max_active_proposals_per_branch ({})",
            quota.max_active_proposals_per_branch
        )));
    }

    let record = ProposalRecord {
        proposal_id,
        world_id: world.to_string(),
        branch_id: branch.to_string(),
        status: ProposalStatus::Draft,
        base_head: current_head,
        payload: req.payload.clone(),
        payload_digest,
        idempotency_key: req.idempotency_key.clone(),
        commit_idempotency_key: None,
        created_at: anchored_at.to_string(),
        updated_at: anchored_at.to_string(),
        expires_at,
        ttl_seconds,
        created_by: req.created_by.clone(),
        decided_by: None,
        decision_reason: None,
        diagnostics: Vec::new(),
        rehearsal_summary: None,
        committed_exec_id: None,
        committed_head: None,
    };
    persist_status_and_commit(store, g, world, branch, &record)?;
    Ok(record)
}

pub(crate) fn apply_proposal_work_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    proposal_id: &str,
    update: &ProposalWorkUpdate,
) -> SpiResult<ProposalRecord>
where
    D::G: Send + Sync,
{
    let now_secs = parse_rfc3339_utc_secs(&update.anchored_at)?;
    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let g = store.graph()?;
    let meta = load_cow_meta(&g, world, branch)?;
    let current_head = meta.head_digest;
    let rec = read_branch_proposal_by_id(&g, world, branch, proposal_id)?;
    let (mut g, mut rec) =
        ensure_active_proposal(store, g, world, branch, rec, &update.anchored_at, now_secs)?;

    match update.action {
        ProposalWorkAction::Verify => {
            reject_already_stale(&rec, &current_head)?;
            if rec.status != ProposalStatus::Draft {
                return Err(SpiError::InvalidProposalTransition(format!(
                    "verify requires 'draft', got '{}'",
                    rec.status.as_str()
                )));
            }
            (g, rec) = abort_if_stale(
                store,
                g,
                world,
                branch,
                rec,
                Some(&update.observed_base_head),
                true,
                &current_head,
                &update.anchored_at,
            )?;
            rec.diagnostics = update.diagnostics.clone();
            if update.verified_ok {
                rec.status = ProposalStatus::Verified;
            }
        }
        ProposalWorkAction::Reverify => {
            if !matches!(
                rec.status,
                ProposalStatus::Stale | ProposalStatus::Draft | ProposalStatus::Verified
            ) {
                return Err(SpiError::InvalidProposalTransition(format!(
                    "reverify not allowed from '{}'",
                    rec.status.as_str()
                )));
            }
            (g, rec) = abort_if_stale(
                store,
                g,
                world,
                branch,
                rec,
                Some(&update.observed_base_head),
                false,
                &current_head,
                &update.anchored_at,
            )?;
            rec.diagnostics = update.diagnostics.clone();
            if update.verified_ok {
                rec.base_head = current_head;
                rec.status = ProposalStatus::Verified;
            }
        }
        ProposalWorkAction::Rehearse => {
            reject_already_stale(&rec, &current_head)?;
            if rec.status != ProposalStatus::Verified {
                return Err(SpiError::InvalidProposalTransition(format!(
                    "rehearse requires 'verified', got '{}'",
                    rec.status.as_str()
                )));
            }
            (g, rec) = abort_if_stale(
                store,
                g,
                world,
                branch,
                rec,
                Some(&update.observed_base_head),
                true,
                &current_head,
                &update.anchored_at,
            )?;
            rec.status = ProposalStatus::Rehearsed;
            rec.rehearsal_summary = update.rehearsal_summary.clone();
            if !update.diagnostics.is_empty() {
                rec.diagnostics = update.diagnostics.clone();
            }
        }
    }
    if rec.created_by.is_none() {
        rec.created_by = update.actor.clone();
    }
    rec.updated_at = update.anchored_at.clone();
    persist_status_and_commit(store, g, world, branch, &rec)?;
    Ok(rec)
}

pub(crate) fn decide_approve_or_reject_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    proposal_id: &str,
    req: &ProposalDecideRequest,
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
    let g = store.graph()?;
    let meta = load_cow_meta(&g, world, branch)?;
    let current_head = meta.head_digest;
    let rec = read_branch_proposal_by_id(&g, world, branch, proposal_id)?;
    let (mut g, mut rec) =
        ensure_active_proposal(store, g, world, branch, rec, anchored_at, now_secs)?;

    match req.action {
        ProposalDecideAction::Approve => {
            reject_already_stale(&rec, &current_head)?;
            if !matches!(
                rec.status,
                ProposalStatus::Verified | ProposalStatus::Rehearsed
            ) {
                return Err(SpiError::InvalidProposalTransition(format!(
                    "approve requires 'verified' or 'rehearsed', got '{}'",
                    rec.status.as_str()
                )));
            }
            (g, rec) = abort_if_stale(
                store,
                g,
                world,
                branch,
                rec,
                None,
                true,
                &current_head,
                anchored_at,
            )?;
            rec.status = ProposalStatus::Approved;
        }
        ProposalDecideAction::Reject => {
            rec.status = ProposalStatus::Rejected;
        }
        ProposalDecideAction::Commit => {
            return Err(SpiError::InvalidProposalTransition(
                "commit must execute via commit_proposal_tx".into(),
            ));
        }
    }
    rec.decided_by = req.decided_by.clone().or(rec.decided_by);
    rec.decision_reason = req.reason.clone().or(rec.decision_reason);
    rec.updated_at = anchored_at.to_string();
    persist_status_and_commit(store, g, world, branch, &rec)?;
    Ok(rec)
}
