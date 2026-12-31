use crate::branch_meta::load_cow_meta;
use crate::branch_proposals::{
    delete_proposal_record_raw, read_branch_proposals, write_proposal_record_raw,
};
use crate::store::RdfWorldStore;
use rena_storage::{Dataset, WriteTx};
use rena_world_spi::{
    parse_rfc3339_utc_secs, BranchGcReport, BranchGcRequest, ProposalRecord, ProposalStatus,
    SpiError, SpiResult, DEFAULT_PROPOSAL_ANCHORED_AT,
};

/// Runs deterministic `anchored_at` TTL expiry & optional pruning exclusively inside `:proposals`.
///
/// Never mutates `Committed` proposals, `:state`, `:events`, `:meta`, `head_digest`, or sibling CoW bases.
pub(crate) fn gc_branch_proposals_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &str,
    branch: &str,
    req: &BranchGcRequest,
) -> SpiResult<BranchGcReport>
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
    let _ = load_cow_meta(&g, world, branch)?;
    let all = read_branch_proposals(&g, world, branch)?;
    let total_before = all.len();

    let mut transitioned_expired = 0usize;
    let mut purged_expired = 0usize;
    let mut purged_rejected = 0usize;
    let mut preserved_committed = 0usize;
    let mut remaining_active = 0usize;
    let mut to_update: Vec<ProposalRecord> = Vec::new();
    let mut to_delete: Vec<String> = Vec::new();

    for mut rec in all {
        match rec.status {
            ProposalStatus::Committed => {
                preserved_committed += 1;
            }
            ProposalStatus::Draft
            | ProposalStatus::Verified
            | ProposalStatus::Rehearsed
            | ProposalStatus::Approved => {
                let exp_secs = parse_rfc3339_utc_secs(&rec.expires_at)?;
                if now_secs >= exp_secs {
                    transitioned_expired += 1;
                    if req.purge_expired {
                        purged_expired += 1;
                        to_delete.push(rec.proposal_id);
                    } else {
                        rec.status = ProposalStatus::Expired;
                        rec.updated_at = anchored_at.to_string();
                        to_update.push(rec);
                    }
                } else {
                    remaining_active += 1;
                }
            }
            ProposalStatus::Expired => {
                if req.purge_expired {
                    purged_expired += 1;
                    to_delete.push(rec.proposal_id);
                }
            }
            ProposalStatus::Rejected => {
                if req.purge_rejected {
                    purged_rejected += 1;
                    to_delete.push(rec.proposal_id);
                }
            }
            ProposalStatus::Stale => {
                let exp_secs = parse_rfc3339_utc_secs(&rec.expires_at)?;
                if now_secs >= exp_secs {
                    transitioned_expired += 1;
                    if req.purge_expired {
                        purged_expired += 1;
                        to_delete.push(rec.proposal_id);
                    } else {
                        rec.status = ProposalStatus::Expired;
                        rec.updated_at = anchored_at.to_string();
                        to_update.push(rec);
                    }
                }
            }
        }
    }

    let total_after = total_before.saturating_sub(purged_expired + purged_rejected);
    if !req.dry_run && (!to_update.is_empty() || !to_delete.is_empty()) {
        let mut tx = store
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        for rec in &to_update {
            write_proposal_record_raw(&g, tx.as_mut(), world, branch, rec)?;
        }
        for pid in &to_delete {
            delete_proposal_record_raw(&g, tx.as_mut(), world, branch, pid)?;
        }
        drop(g);
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    }

    Ok(BranchGcReport {
        dataset: world.to_string(),
        branch: branch.to_string(),
        anchored_at: anchored_at.to_string(),
        dry_run: req.dry_run,
        transitioned_expired,
        purged_expired,
        purged_rejected,
        preserved_committed,
        remaining_active,
        total_before,
        total_after,
    })
}
