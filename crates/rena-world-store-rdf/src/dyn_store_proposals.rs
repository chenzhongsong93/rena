//! Object-safe `WP-P2-2b` `:proposals` ledger subtrait and SHACL dry-check for `DynRdfWorldStore`.

use crate::branch_meta::load_cow_meta;
use crate::gc::gc_branch_proposals_tx;
use crate::shacl_gate::validate_state_and_observability_shacl;
use crate::store::RdfWorldStore;
use crate::store_tx_proposals::{
    apply_proposal_work_tx, decide_approve_or_reject_tx, submit_proposal_tx, ProposalWorkUpdate,
};
use crate::store_tx_proposals_commit::{commit_proposal_tx, query_proposals_tx};
use rena_storage::Dataset;
use rena_world_spi::{
    BranchGcReport, BranchGcRequest, ProposalDecideRequest, ProposalQueryFilter, ProposalRecord,
    ProposalSubmitRequest, SpiResult, StepReceiptMeta, WorldDelta,
};

pub trait DynRdfProposalExt: Send + Sync {
    fn submit_proposal(
        &self,
        world: &str,
        branch: &str,
        req: &ProposalSubmitRequest,
    ) -> SpiResult<ProposalRecord>;

    fn apply_proposal_work(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        update: &ProposalWorkUpdate,
    ) -> SpiResult<ProposalRecord>;

    fn decide_approve_or_reject(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalDecideRequest,
    ) -> SpiResult<ProposalRecord>;

    #[allow(clippy::too_many_arguments)]
    fn commit_proposal(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalDecideRequest,
        prepared_base_head: &str,
        delta: &WorldDelta,
        receipt_meta: &StepReceiptMeta,
    ) -> SpiResult<ProposalRecord>;

    fn query_proposals(
        &self,
        world: &str,
        branch: &str,
        filter: &ProposalQueryFilter,
    ) -> SpiResult<Vec<ProposalRecord>>;

    fn dry_check_delta_shacl(
        &self,
        world: &str,
        branch: &str,
        delta: &WorldDelta,
    ) -> SpiResult<String>;

    fn gc_branch_proposals(
        &self,
        world: &str,
        branch: &str,
        req: &BranchGcRequest,
    ) -> SpiResult<BranchGcReport>;
}

impl<D: Dataset + Send + Sync + 'static> DynRdfProposalExt for RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    fn submit_proposal(
        &self,
        world: &str,
        branch: &str,
        req: &ProposalSubmitRequest,
    ) -> SpiResult<ProposalRecord> {
        submit_proposal_tx(self, world, branch, req)
    }

    fn apply_proposal_work(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        update: &ProposalWorkUpdate,
    ) -> SpiResult<ProposalRecord> {
        apply_proposal_work_tx(self, world, branch, proposal_id, update)
    }

    fn decide_approve_or_reject(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalDecideRequest,
    ) -> SpiResult<ProposalRecord> {
        decide_approve_or_reject_tx(self, world, branch, proposal_id, req)
    }

    fn commit_proposal(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalDecideRequest,
        prepared_base_head: &str,
        delta: &WorldDelta,
        receipt_meta: &StepReceiptMeta,
    ) -> SpiResult<ProposalRecord> {
        commit_proposal_tx(
            self,
            world,
            branch,
            proposal_id,
            req,
            prepared_base_head,
            delta,
            receipt_meta,
        )
    }

    fn query_proposals(
        &self,
        world: &str,
        branch: &str,
        filter: &ProposalQueryFilter,
    ) -> SpiResult<Vec<ProposalRecord>> {
        query_proposals_tx(self, world, branch, filter)
    }

    fn dry_check_delta_shacl(
        &self,
        world: &str,
        branch: &str,
        delta: &WorldDelta,
    ) -> SpiResult<String> {
        let g = self.graph()?;
        let (meta, mut snap) = self.load_snapshot_with_meta_on_graph(&g, world, branch)?;
        let _ = load_cow_meta(&g, world, branch)?;
        snap.apply_delta(delta)?;
        validate_state_and_observability_shacl(
            &g,
            world,
            &snap.triples,
            snap.mechanisms.as_deref(),
            &snap.prefixes,
        )?;
        Ok(meta.head_digest)
    }

    fn gc_branch_proposals(
        &self,
        world: &str,
        branch: &str,
        req: &BranchGcRequest,
    ) -> SpiResult<BranchGcReport> {
        gc_branch_proposals_tx(self, world, branch, req)
    }
}
