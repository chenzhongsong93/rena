//! Transactional `commit_canonize` and `revert_commit` handlers for `RdfWorldStore<D>` (`WP-P2-1`).

use crate::branch_meta::load_cow_meta;
use crate::chassis_bridge::revert_branch_commit_tx;
use crate::store::RdfWorldStore;
use crate::store_tx::{commit_delta_with_chassis_tx, CommitProvMode};
use rena_storage::{Dataset, WriteTx};
use rena_world_spi::{
    BranchId, CanonizeStrategy, CommitReceipt, HeadDigest, IntentRecord, RevertReceipt, SpiError,
    SpiResult, StepReceiptMeta, WorldDelta, WorldId,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_canonize_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    expected_target_head: &HeadDigest,
    target_delta: &WorldDelta,
    meta: &StepReceiptMeta,
    source_branch: &BranchId,
    source_head: &HeadDigest,
    source_snapshot_iri: Option<&str>,
    strategy: CanonizeStrategy,
    appended_intents: &[IntentRecord],
    anchored_at: Option<&str>,
) -> SpiResult<CommitReceipt>
where
    D::G: Send + Sync,
{
    commit_delta_with_chassis_tx(
        store,
        expected_target_head,
        target_delta,
        meta,
        CommitProvMode::Canonize {
            source_branch,
            source_head,
            source_snapshot_iri,
            strategy,
            appended_intents,
        },
        anchored_at,
    )
}

pub(crate) fn revert_commit_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &WorldId,
    branch: &BranchId,
    exec_id: &str,
    actor: Option<&str>,
    anchored_at: Option<&str>,
) -> SpiResult<RevertReceipt>
where
    D::G: Send + Sync,
{
    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let g = store.graph()?;
    let pre_meta = load_cow_meta(&g, world, branch)?;
    let previous_head = pre_meta.head_digest.clone();
    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let revert_exec_id =
        revert_branch_commit_tx(&g, tx.as_mut(), world, branch, exec_id, actor, anchored_at)?;
    drop(g);
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;

    let g_after = store.graph()?;
    let restored_meta = load_cow_meta(&g_after, world, branch)?;
    Ok(RevertReceipt {
        world_id: world.clone(),
        branch_id: branch.clone(),
        reverted_exec_id: exec_id.to_string(),
        revert_exec_id,
        previous_head,
        restored_head: restored_meta.head_digest,
        restored_time: restored_meta.current_time,
    })
}
