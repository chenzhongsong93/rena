//! Unified Living Ontology `Proposal(Stale)` airlock orchestration across narrative Tier-1 and
//! business-ops Tier-2 (`WP-P2-2b` / `#125`).

use crate::facade::{StoreBackend, WorldEngine};
use crate::proposals_dry::StageDryOutcome;
use rena_world_kernel::PatchProbeConfig;
use rena_world_spi::{
    parse_rfc3339_utc_secs, BranchGcReport, BranchGcRequest, BranchQuotaPolicy, PerspectiveSpec,
    ProposalDecideAction, ProposalDecideRequest, ProposalPayload, ProposalQueryFilter,
    ProposalRecord, ProposalStatus, ProposalSubmitRequest, ProposalWorkAction, ProposalWorkRequest,
    SpiError, SpiResult, StepReceiptMeta, WorldDelta, DEFAULT_PROPOSAL_ANCHORED_AT,
};
use rena_world_store_rdf::ProposalWorkUpdate;

impl WorldEngine {
    /// Submit a persistent `Proposal` into `:proposals` (`Draft`, zero mutation to `:state` or `head_digest`).
    pub fn submit_proposal(
        &self,
        world: &str,
        branch: &str,
        req: &ProposalSubmitRequest,
    ) -> SpiResult<ProposalRecord> {
        self.rdf_backend()?.submit_proposal(world, branch, req)
    }

    /// Execute non-approval proposal transitions: `Verify`, `Rehearse` (0 Webhook in `ScratchWorld`), or `Reverify`.
    pub fn work_proposal(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalWorkRequest,
    ) -> SpiResult<ProposalRecord> {
        let anchored_at = req
            .anchored_at
            .as_deref()
            .unwrap_or(DEFAULT_PROPOSAL_ANCHORED_AT);
        let now_secs = parse_rfc3339_utc_secs(anchored_at)?;

        let rdf = self.rdf_backend()?;
        let found = rdf.query_proposals(
            world,
            branch,
            &ProposalQueryFilter {
                proposal_id: Some(proposal_id.to_string()),
                ..Default::default()
            },
        )?;
        let Some(rec) = found.into_iter().next() else {
            return Err(SpiError::NotFound(format!(
                "proposal '{proposal_id}' not found on branch '{branch}'"
            )));
        };
        let view = rdf.snapshot(&world.to_string(), &branch.to_string())?;
        let observed_head = view.head_digest().clone();

        // Fast-path terminal/TTL/stale checks into `cas_lock` so expired/stale transitions persist cleanly.
        let exp_secs = parse_rfc3339_utc_secs(&rec.expires_at)?;
        let plausible = !rec.status.is_terminal()
            && now_secs < exp_secs
            && match req.action {
                ProposalWorkAction::Verify => {
                    rec.status == ProposalStatus::Draft && rec.base_head == observed_head
                }
                ProposalWorkAction::Reverify => matches!(
                    rec.status,
                    ProposalStatus::Stale | ProposalStatus::Draft | ProposalStatus::Verified
                ),
                ProposalWorkAction::Rehearse => {
                    rec.status == ProposalStatus::Verified && rec.base_head == observed_head
                }
            };
        if !plausible {
            return rdf.apply_proposal_work(
                world,
                branch,
                proposal_id,
                &ProposalWorkUpdate {
                    action: req.action,
                    anchored_at: anchored_at.to_string(),
                    actor: req.actor.clone(),
                    observed_base_head: observed_head,
                    verified_ok: false,
                    diagnostics: Vec::new(),
                    rehearsal_summary: None,
                },
            );
        }

        let update = match req.action {
            ProposalWorkAction::Verify | ProposalWorkAction::Reverify => self.build_verify_update(
                world,
                branch,
                view.as_ref(),
                &rec.payload,
                req,
                anchored_at,
            )?,
            ProposalWorkAction::Rehearse => self.build_rehearse_update(
                world,
                branch,
                view.as_ref(),
                &rec.payload,
                req,
                anchored_at,
            )?,
        };

        rdf.apply_proposal_work(world, branch, proposal_id, &update)
    }

    /// Execute privileged proposal decision: `Approve`, `Reject`, or `Commit` (single `cas_lock` authority).
    pub fn decide_proposal(
        &self,
        world: &str,
        branch: &str,
        proposal_id: &str,
        req: &ProposalDecideRequest,
    ) -> SpiResult<ProposalRecord> {
        let rdf = self.rdf_backend()?;
        match req.action {
            ProposalDecideAction::Approve | ProposalDecideAction::Reject => {
                rdf.decide_approve_or_reject(world, branch, proposal_id, req)
            }
            ProposalDecideAction::Commit => {
                let anchored_at = req
                    .anchored_at
                    .as_deref()
                    .unwrap_or(DEFAULT_PROPOSAL_ANCHORED_AT);
                let now_secs = parse_rfc3339_utc_secs(anchored_at)?;
                let existing = rdf
                    .query_proposals(
                        world,
                        branch,
                        &ProposalQueryFilter {
                            proposal_id: Some(proposal_id.to_string()),
                            ..Default::default()
                        },
                    )?
                    .into_iter()
                    .next();
                let view = rdf.snapshot(&world.to_string(), &branch.to_string())?;
                let observed_head = view.head_digest().clone();

                let ready_to_build = existing.as_ref().is_some_and(|rec| {
                    let exp_ok = parse_rfc3339_utc_secs(&rec.expires_at)
                        .map(|exp| now_secs < exp)
                        .unwrap_or(false);
                    rec.status == ProposalStatus::Approved
                        && rec.base_head == observed_head
                        && exp_ok
                });

                if !ready_to_build {
                    let base = existing
                        .as_ref()
                        .map(|r| r.base_head.clone())
                        .unwrap_or_else(|| observed_head.clone());
                    let dummy_delta = WorldDelta {
                        world_id: world.to_string(),
                        branch_id: branch.to_string(),
                        ..Default::default()
                    };
                    let dummy_meta = StepReceiptMeta {
                        operation_id: format!("proposal:{proposal_id}"),
                        actor: req.decided_by.clone(),
                        cause: format!("proposal_commit:{proposal_id}"),
                    };
                    return rdf.commit_proposal(
                        world,
                        branch,
                        proposal_id,
                        req,
                        &base,
                        &dummy_delta,
                        &dummy_meta,
                    );
                }

                let rec = existing.expect("checked is_some above");
                let op_id = req
                    .idempotency_key
                    .clone()
                    .unwrap_or_else(|| format!("proposal:{proposal_id}"));
                let (delta, receipt_meta, alias_pairs) = match &rec.payload {
                    ProposalPayload::StageTurtle {
                        perspective,
                        turtle,
                        revealed_claims,
                        aliases,
                        partial_admit,
                        extra_roots,
                    } => {
                        match self.prepare_stage_turtle_dry(
                            world,
                            branch,
                            view.as_ref(),
                            perspective,
                            turtle.as_deref(),
                            revealed_claims,
                            aliases,
                            *partial_admit,
                            extra_roots,
                        )? {
                            StageDryOutcome::Ready {
                                delta, alias_pairs, ..
                            } => {
                                let actor = match perspective {
                                    PerspectiveSpec::Actor { actor } => Some(actor.clone()),
                                    _ => req.decided_by.clone(),
                                };
                                let meta = StepReceiptMeta {
                                    operation_id: op_id,
                                    actor,
                                    cause: format!("proposal_stage:{proposal_id}"),
                                };
                                (*delta, meta, alias_pairs)
                            }
                            StageDryOutcome::Rejected { diagnostics } => {
                                let msg = diagnostics
                                    .first()
                                    .map(|d| d.human_message.clone())
                                    .unwrap_or_else(|| "stage proposal rejected".into());
                                return Err(SpiError::AdmissionDenied(msg));
                            }
                        }
                    }
                    ProposalPayload::MechanismPatch {
                        patch,
                        probe_horizon,
                    } => {
                        let mut cfg = PatchProbeConfig::default();
                        if let Some(h) = probe_horizon {
                            cfg.probe_horizon = *h;
                        }
                        let base_delta = WorldDelta {
                            world_id: world.to_string(),
                            branch_id: branch.to_string(),
                            ..Default::default()
                        };
                        let (_, prepared_delta, receipt_meta, _) =
                            self.kernel.prepare_evolution_step_delta(
                                &world.to_string(),
                                &branch.to_string(),
                                &observed_head,
                                base_delta,
                                Some(patch),
                                &cfg,
                                op_id,
                                req.decided_by.clone(),
                            )?;
                        (prepared_delta, receipt_meta, Vec::new())
                    }
                };

                if matches!(&rec.payload, ProposalPayload::StageTurtle { .. }) {
                    self.run_stage_admission_hooks(
                        world,
                        branch,
                        &observed_head,
                        &receipt_meta.operation_id,
                        receipt_meta.actor.as_deref(),
                        &delta,
                    )?;
                }

                let committed = rdf.commit_proposal(
                    world,
                    branch,
                    proposal_id,
                    req,
                    &observed_head,
                    &delta,
                    &receipt_meta,
                )?;
                if !alias_pairs.is_empty() {
                    let _ = rdf.register_entity_aliases(world, branch, &alias_pairs);
                }
                Ok(committed)
            }
        }
    }

    /// Query branch `:proposals` ledger with optional lazy projection under caller `anchored_at`.
    pub fn query_proposals(
        &self,
        world: &str,
        branch: &str,
        filter: &ProposalQueryFilter,
    ) -> SpiResult<Vec<ProposalRecord>> {
        self.rdf_backend()?.query_proposals(world, branch, filter)
    }

    pub fn quota_policy(&self) -> SpiResult<BranchQuotaPolicy> {
        match &self.backend {
            StoreBackend::Mem(_) => Ok(BranchQuotaPolicy::default()),
            StoreBackend::Rdf(s) => s.quota_policy(),
        }
    }

    pub fn set_quota_policy(&self, policy: BranchQuotaPolicy) -> SpiResult<()> {
        match &self.backend {
            StoreBackend::Mem(_) => Err(SpiError::PolicyError(
                "MemoryWorldStore does not support runtime quota mutation".into(),
            )),
            StoreBackend::Rdf(s) => s.set_quota_policy(policy),
        }
    }

    pub fn gc_branch_proposals(
        &self,
        world: &str,
        branch: &str,
        req: &BranchGcRequest,
    ) -> SpiResult<BranchGcReport> {
        self.rdf_backend()?.gc_branch_proposals(world, branch, req)
    }
}
