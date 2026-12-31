//! Branch canonization (`FastForward`, `CommutativeFastRebase`, `Resimulated`) (`WP-P2-1` / `DEC-015`).

use crate::canonize_helpers::{
    collect_integrator_resim_diagnostics, diff_views_to_delta, is_commutative_pure_mutate,
};
use crate::patch::{merge_bundle, PatchProbeConfig};
use crate::pipeline::{build_segment_delta, WorldKernel};
use rena_world_spi::{
    BranchId, CanonizeOptions, CanonizeReceipt, CanonizeStrategy, IntegrationBudget, IntentKind,
    IntentRecord, ScratchWorld, SpiError, SpiResult, StepContext, StepReceiptMeta, TurnBarrierHook,
    WorldDelta, WorldId, WorldView, KERNEL_VERSION,
};

impl WorldKernel {
    /// Atomically canonizes `source_branch` into `target_branch` via `FastForward`,
    /// `CommutativeFastRebase`, or full `Resimulated` intent replay on an isolated scratch copy.
    pub fn canonize_branch(
        &self,
        world: &WorldId,
        source_branch: &BranchId,
        target_branch: &BranchId,
        opts: &CanonizeOptions,
        turn_barrier: Option<&dyn TurnBarrierHook>,
    ) -> SpiResult<CanonizeReceipt> {
        if source_branch == target_branch {
            return Err(SpiError::PolicyError(format!(
                "cannot canonize branch '{source_branch}' onto itself"
            )));
        }

        let src_lineage = self.store.branch_lineage(world, source_branch)?;
        let fork_base_head = src_lineage.fork_base_head.clone().ok_or_else(|| {
            SpiError::RebasePreconditionBroken(format!(
                "source branch {world}/{source_branch} lacks fork_base_head lineage"
            ))
        })?;
        let src_snap = self.store.snapshot(world, source_branch)?;
        let tgt_snap = self.store.snapshot(world, target_branch)?;
        let src_intents = self.store.branch_intents(world, source_branch)?;

        let source_head = src_snap.head_digest().clone();
        let target_previous_head = tgt_snap.head_digest().clone();

        let has_integrator_mismatch = opts.target_integrator.is_some_and(|tgt| {
            src_intents.iter().any(|rec| {
                matches!(
                    &rec.kind,
                    IntentKind::ContinuousAdvance { budget, .. } if budget.integrator != tgt
                )
            })
        });

        if target_previous_head == fork_base_head && !has_integrator_mismatch {
            let delta = diff_views_to_delta(
                self,
                world,
                target_branch,
                tgt_snap.as_ref(),
                src_snap.as_ref(),
                &src_intents,
            )?;
            let ctx = StepContext {
                world_id: world.clone(),
                branch_id: target_branch.clone(),
                expected_head: target_previous_head.clone(),
                actor: opts.actor.clone(),
                operation_id: opts.operation_id.clone(),
                caller: crate::hooks::current_active_caller(),
            };
            self.run_before_hooks(&ctx)?;
            self.run_after_hooks(&ctx, &delta)?;

            let meta = StepReceiptMeta {
                operation_id: opts.operation_id.clone(),
                actor: opts.actor.clone(),
                cause: format!("canonize:fast_forward:{source_branch}"),
            };
            let receipt = self.store.commit_canonize(
                &target_previous_head,
                &delta,
                &meta,
                source_branch,
                &source_head,
                src_lineage.head_snapshot_iri.as_deref(),
                CanonizeStrategy::FastForward,
                &src_intents,
                opts.anchored_at.as_deref(),
            )?;
            return Ok(CanonizeReceipt {
                world_id: world.clone(),
                source_branch: source_branch.clone(),
                target_branch: target_branch.clone(),
                source_head,
                target_previous_head,
                new_head: receipt.new_head,
                strategy: CanonizeStrategy::FastForward,
                replayed_intents: src_intents.len(),
                exec_id: receipt.exec_id,
                integrator_resimulated: false,
                diagnostics: Vec::new(),
            });
        }

        if src_intents.is_empty() {
            return Err(SpiError::RebasePreconditionBroken(format!(
                "diverged source branch {world}/{source_branch} has zero recorded intents to replay"
            )));
        }
        for rec in &src_intents {
            if rec.kernel_version != KERNEL_VERSION {
                return Err(SpiError::RebasePreconditionBroken(format!(
                    "intent seq {} kernel_version '{}' != '{}'",
                    rec.seq, rec.kernel_version, KERNEL_VERSION
                )));
            }
        }

        let tgt_intents = self.store.branch_intents(world, target_branch)?;
        let strategy = if !has_integrator_mismatch
            && opts.allow_commutative_fast_rebase
            && is_commutative_pure_mutate(&src_intents, &tgt_intents)
        {
            CanonizeStrategy::CommutativeFastRebase
        } else {
            CanonizeStrategy::Resimulated
        };

        let mut scratch = self.store.fork_scratch(tgt_snap.as_ref())?;
        for rec in &src_intents {
            if let Some(hook) = turn_barrier {
                hook.before_replay_intent(world, target_branch, rec, scratch.view())
                    .map_err(|e| {
                        SpiError::RebasePreconditionBroken(format!(
                            "turn barrier rejected intent seq {} ('{}'): {e}",
                            rec.seq, rec.operation_id
                        ))
                    })?;
            }
            self.replay_single_intent(
                world,
                target_branch,
                rec,
                scratch.as_mut(),
                opts.target_integrator,
            )?;
        }

        let diagnostics =
            if let Some(tgt) = opts.target_integrator.filter(|_| has_integrator_mismatch) {
                collect_integrator_resim_diagnostics(
                    src_snap.as_ref(),
                    scratch.view(),
                    &src_intents,
                    tgt,
                )
            } else {
                Vec::new()
            };

        let final_delta = diff_views_to_delta(
            self,
            world,
            target_branch,
            tgt_snap.as_ref(),
            scratch.view(),
            &src_intents,
        )?;
        let meta = StepReceiptMeta {
            operation_id: opts.operation_id.clone(),
            actor: opts.actor.clone(),
            cause: match strategy {
                CanonizeStrategy::CommutativeFastRebase => {
                    format!("canonize:commutative_fast_rebase:{source_branch}")
                }
                _ => format!("canonize:resimulated:{source_branch}"),
            },
        };
        let final_ctx = StepContext {
            world_id: world.clone(),
            branch_id: target_branch.clone(),
            expected_head: target_previous_head.clone(),
            actor: opts.actor.clone(),
            operation_id: opts.operation_id.clone(),
            caller: crate::hooks::current_active_caller(),
        };
        self.run_before_hooks(&final_ctx)?;
        self.run_after_hooks(&final_ctx, &final_delta)?;
        let receipt = self.store.commit_canonize(
            &target_previous_head,
            &final_delta,
            &meta,
            source_branch,
            &source_head,
            src_lineage.head_snapshot_iri.as_deref(),
            strategy,
            &src_intents,
            opts.anchored_at.as_deref(),
        )?;
        Ok(CanonizeReceipt {
            world_id: world.clone(),
            source_branch: source_branch.clone(),
            target_branch: target_branch.clone(),
            source_head,
            target_previous_head,
            new_head: receipt.new_head,
            strategy,
            replayed_intents: src_intents.len(),
            exec_id: receipt.exec_id,
            integrator_resimulated: has_integrator_mismatch,
            diagnostics,
        })
    }

    fn replay_single_intent(
        &self,
        world: &WorldId,
        target_branch: &BranchId,
        rec: &IntentRecord,
        scratch: &mut dyn ScratchWorld,
        target_integrator: Option<rena_world_spi::IntegratorKind>,
    ) -> SpiResult<()> {
        let ctx = StepContext {
            world_id: world.clone(),
            branch_id: target_branch.clone(),
            expected_head: scratch.view().head_digest().clone(),
            actor: rec.actor.clone(),
            operation_id: format!("replay:{}:{}", rec.seq, rec.operation_id),
            caller: crate::hooks::current_active_caller(),
        };
        self.run_before_hooks(&ctx).map_err(|e| {
            SpiError::RebasePreconditionBroken(format!(
                "before_step denied replay seq {}: {e}",
                rec.seq
            ))
        })?;

        match &rec.kind {
            IntentKind::StepAction { invocation } => {
                let schemas = scratch
                    .view()
                    .mechanisms()
                    .map(|m| m.action_schemas.as_slice())
                    .unwrap_or(&[]);
                let actor_view = self
                    .epistemic
                    .project_view(scratch.view(), &invocation.actor)?;
                let mut delta = self
                    .grounder
                    .apply_action_in_world(scratch.view(), &actor_view, invocation, schemas)
                    .map_err(|e| {
                        SpiError::RebasePreconditionBroken(format!(
                            "action '{}' precondition failed on target branch: {e}",
                            invocation.schema_id
                        ))
                    })?;
                delta.branch_id = target_branch.clone();
                self.run_after_hooks(&ctx, &delta).map_err(|e| {
                    SpiError::RebasePreconditionBroken(format!(
                        "after_step denied action replay seq {}: {e}",
                        rec.seq
                    ))
                })?;
                scratch.apply_delta(&delta)?;
            }
            IntentKind::ContinuousAdvance { duration, budget } => {
                let effective_budget;
                let replay_budget = if let Some(tgt) = target_integrator {
                    if budget.integrator == tgt {
                        budget
                    } else {
                        effective_budget = IntegrationBudget {
                            integrator: tgt,
                            ..budget.clone()
                        };
                        &effective_budget
                    }
                } else {
                    budget
                };
                self.replay_continuous_hops(
                    world,
                    target_branch,
                    *duration,
                    replay_budget,
                    &ctx,
                    scratch,
                )?;
            }
            IntentKind::Mutate {
                deletes,
                inserts,
                cognition_adds,
            } => {
                let mut delta = WorldDelta {
                    world_id: world.clone(),
                    branch_id: target_branch.clone(),
                    quad_deletes: deletes.iter().map(|iq| iq.to_quad()).collect(),
                    quad_inserts: inserts.iter().map(|iq| iq.to_quad()).collect(),
                    cognition_adds: cognition_adds.clone(),
                    ..WorldDelta::default()
                };
                for q in &mut delta.quad_deletes {
                    q.g = None;
                }
                for q in &mut delta.quad_inserts {
                    q.g = None;
                }
                self.run_after_hooks(&ctx, &delta).map_err(|e| {
                    SpiError::RebasePreconditionBroken(format!(
                        "after_step denied mutate replay seq {}: {e}",
                        rec.seq
                    ))
                })?;
                scratch.apply_delta(&delta)?;
            }
            IntentKind::PatchPromote { patch } => {
                let report = self.validate_mechanism_patch_on_view(
                    scratch.view(),
                    None,
                    patch,
                    &PatchProbeConfig::default(),
                )?;
                if !report.accepted {
                    return Err(SpiError::RebasePreconditionBroken(format!(
                        "patch '{}' rejected on target branch during replay: {}",
                        patch.patch_id,
                        report.diagnostics.join("; ")
                    )));
                }
                let base_bundle = scratch.view().mechanisms().cloned().ok_or_else(|| {
                    SpiError::RebasePreconditionBroken(
                        "target branch missing MechanismBundle".into(),
                    )
                })?;
                let mut ignored = Vec::new();
                let merged = merge_bundle(&base_bundle, patch, &mut ignored);
                let inferred = self
                    .dynamics
                    .derive_schema_inferred(&merged, scratch.view().prefixes())?;
                let delta = WorldDelta {
                    world_id: world.clone(),
                    branch_id: target_branch.clone(),
                    updated_mechanisms: Some(merged),
                    schema_inferred_quads: Some(inferred),
                    ..WorldDelta::default()
                };
                self.run_after_hooks(&ctx, &delta).map_err(|e| {
                    SpiError::RebasePreconditionBroken(format!(
                        "after_step denied patch replay seq {}: {e}",
                        rec.seq
                    ))
                })?;
                scratch.apply_delta(&delta)?;
            }
        }
        Ok(())
    }

    fn replay_continuous_hops(
        &self,
        world: &WorldId,
        target_branch: &BranchId,
        duration: f64,
        budget: &IntegrationBudget,
        ctx: &StepContext,
        scratch: &mut dyn ScratchWorld,
    ) -> SpiResult<()> {
        if !duration.is_finite() || duration < 0.0 {
            return Err(SpiError::RebasePreconditionBroken(format!(
                "invalid continuous duration {duration}"
            )));
        }
        let bundle = scratch.view().mechanisms().cloned().ok_or_else(|| {
            SpiError::RebasePreconditionBroken(format!(
                "target branch {world}/{target_branch} missing MechanismBundle for continuous replay"
            ))
        })?;
        let mut remaining = duration;
        for hop in 0..128usize {
            if remaining <= 1e-11 && hop > 0 {
                break;
            }
            let compiled = self.dynamics.compile_from_view(
                scratch.view(),
                &bundle.flow_templates,
                &bundle.threshold_rules,
            )?;
            let snap = scratch.view().continuous_snapshot(&compiled.stock_keys);
            let seg = self
                .dynamics
                .integrate_until(&compiled, &snap, remaining, budget)?;
            let mut delta = build_segment_delta(scratch.view(), &seg, &compiled.stock_keys)?;
            delta.branch_id = target_branch.clone();
            self.run_after_hooks(ctx, &delta).map_err(|e| {
                SpiError::RebasePreconditionBroken(format!(
                    "after_step denied continuous replay hop {hop}: {e}"
                ))
            })?;
            let elapsed = seg.end_time - seg.start_time;
            scratch.apply_delta(&delta)?;
            remaining = (remaining - elapsed).max(0.0);
            if remaining <= 1e-11 {
                break;
            }
        }
        if remaining > 1e-6 {
            return Err(SpiError::BudgetExhausted(
                "continuous replay exceeded 128 hybrid hops".into(),
            ));
        }
        Ok(())
    }

    fn validate_mechanism_patch_on_view(
        &self,
        view: &dyn WorldView,
        pre_delta: Option<&WorldDelta>,
        patch: &rena_world_spi::MechanismPatch,
        config: &PatchProbeConfig,
    ) -> SpiResult<rena_world_spi::PatchValidationReport> {
        let mut temp = self.store.fork_scratch(view)?;
        if let Some(d) = pre_delta {
            temp.apply_delta(d)?;
        }
        let _ = (patch, config);
        self.grounder.validate_patch(temp.view(), patch)
    }
}
