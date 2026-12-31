//! Timeline operations (`commit_envelope`, `branch_lineage`, `branch_intents`, `revert_commit`, `canonize_branch`) on `WorldEngine` (`WP-P2-1`).

use crate::facade::WorldEngine;
use rena_world_spi::{
    BranchId, BranchLineageInfo, CanonizeOptions, CanonizeReceipt, CommitReceipt, HeadDigest,
    IntentRecord, RevertReceipt, SpiResult, TurnBarrierHook, WorldCommitEnvelope, WorldId,
};

impl WorldEngine {
    pub fn commit_envelope(
        &self,
        expected_head: &HeadDigest,
        envelope: &WorldCommitEnvelope,
    ) -> SpiResult<CommitReceipt> {
        self.kernel.commit_envelope_guarded(
            expected_head,
            envelope,
            &envelope.receipt_meta.operation_id,
        )
    }

    pub fn branch_lineage(
        &self,
        world: &WorldId,
        branch: &BranchId,
    ) -> SpiResult<BranchLineageInfo> {
        self.backend.as_world_store().branch_lineage(world, branch)
    }

    pub fn branch_intents(
        &self,
        world: &WorldId,
        branch: &BranchId,
    ) -> SpiResult<Vec<IntentRecord>> {
        self.backend.as_world_store().branch_intents(world, branch)
    }

    pub fn revert_commit(
        &self,
        world: &WorldId,
        branch: &BranchId,
        exec_id: &str,
        actor: Option<&str>,
        anchored_at: Option<&str>,
    ) -> SpiResult<RevertReceipt> {
        self.backend
            .as_world_store()
            .revert_commit(world, branch, exec_id, actor, anchored_at)
    }

    pub fn canonize_branch(
        &self,
        world: &WorldId,
        source_branch: &BranchId,
        target_branch: &BranchId,
        opts: &CanonizeOptions,
        turn_barrier: Option<&dyn TurnBarrierHook>,
    ) -> SpiResult<CanonizeReceipt> {
        self.kernel
            .canonize_branch(world, source_branch, target_branch, opts, turn_barrier)
    }
}
