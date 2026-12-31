//! `EpochChangeProposal` 单事务 CAS 原子升格（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、写门内重读实时提案与水位并复验防火墙、
//! 严禁把已激活终态并发覆写为 `Superseded`。

use crate::epoch_proposal_ops::{
    check_verb_auth, parse_trig_patch, resolve_principal_caps, to_kernel_delta_reqs,
    EpochProposalService,
};
use crate::ledger_firewall::enforce_schema_proposal_firewall_with_ast;
use crate::ledger_rdf_codec::{
    ledger_header_iri, ledger_header_quads, proposal_quads, validate_ledger_slug,
};
use crate::ledger_rdf_decode::decode_proposals_from_quads;
use crate::ledger_reconcile_ops::validate_and_merge_proposal_patch;
use crate::ledger_tx_helpers::{
    check_cancelled, map_tx_err, read_live_cursor_watermark, read_live_ledger_gen,
    replace_subject_quads_in_tx, require_cas_ledger_gen,
};
use rena_lo_engine::{
    read_control_state_from_graph, read_epoch_quads_from_graph, SchemaEpochService,
    SchemaLoadOptions,
};
use rena_lo_spi::{
    lo_conflict_err, ApproveEpochProposalRequestDto, ApproveEpochProposalResponseDto,
    AuthorityMode, EpochProposalStatus, LoError, LoResult, LoWriteGate, LO_LEDGER_GRAPH,
    LO_PROPOSALS_GRAPH, LO_PROPOSALS_ITEM_PREFIX,
};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, PrincipalMarkings, WriteTx};
use rena_world_kernel::auth_lattice::AuthLatticeVerb;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

impl EpochProposalService {
    #[allow(clippy::too_many_arguments)]
    pub fn approve_proposal<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        min_feed_gen_floor: u64,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        is_human_exempt: bool,
        proposal_id: &str,
        req: &ApproveEpochProposalRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<(ApproveEpochProposalResponseDto, Option<u64>)> {
        check_cancelled(cancel)?;
        let pid = validate_ledger_slug(proposal_id, "/proposal_id")?;
        let exp_base = req.expected_base_epoch.ok_or_else(|| {
            LoError::PreconditionRequired("expected_base_epoch is required for :approve".into())
        })?;
        let exp_sha = req.expected_patch_sha256.as_deref().ok_or_else(|| {
            LoError::PreconditionRequired("expected_patch_sha256 is required for :approve".into())
        })?;
        let _ = req.cas_ledger_generation.ok_or_else(|| {
            LoError::PreconditionRequired("cas_ledger_generation is required for :approve".into())
        })?;

        let (mode, _, _) = self.epoch_service.control_metadata(dataset)?;
        let prop = self.get_proposal(dataset, inc, ds_name, caller, &pid)?;
        let caps = resolve_principal_caps(&self.principal_caps, ds_name, caller, is_human_exempt)?;
        check_verb_auth(
            AuthLatticeVerb::Commit,
            &caps,
            &to_kernel_delta_reqs(&prop.capability_reqs, mode),
            "/approver",
        )?;
        if prop.status != EpochProposalStatus::HoldoutVerified {
            return Err(lo_conflict_err(
                "invalid_proposal_state",
                format!(
                    "proposal '{pid}' must be holdout_verified, got '{}'",
                    prop.status.as_str()
                ),
                "/proposal_id",
            ));
        }
        if prop.patch_sha256 != exp_sha {
            return Err(lo_conflict_err(
                "ledger_cas_conflict",
                "expected_patch_sha256 mismatch",
                "/expected_patch_sha256",
            ));
        }
        let pre_snap = dataset.default_graph().map_err(map_tx_err)?;
        let base_quads = if exp_base > 0 {
            read_epoch_quads_from_graph(&pre_snap, exp_base)?
        } else {
            Vec::new()
        };
        let pre_wm = read_live_cursor_watermark(&pre_snap);
        drop(pre_snap);
        if prop.valid_from_cursor < pre_wm {
            return Err(lo_conflict_err(
                "stale_valid_from_cursor",
                format!(
                    "valid_from_cursor ({}) < live_cursor_watermark ({pre_wm})",
                    prop.valid_from_cursor
                ),
                "/valid_from_cursor",
            ));
        }
        let patch_quads = parse_trig_patch(&prop.schema_delta_trig)?;
        let (merged, _, _) = validate_and_merge_proposal_patch(
            &base_quads,
            &patch_quads,
            prop.valid_from_cursor,
            0,
            &prop.schema_delta_trig,
        )?;
        let base_entry = if exp_base > 0 {
            Some(
                self.epoch_service
                    .prepare_compiled_entry_checked(exp_base, base_quads.clone())?,
            )
        } else {
            None
        };
        let mut prepared = self
            .epoch_service
            .prepare_compiled_entry_checked(exp_base + 1, merged)?;

        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let v_before = dataset.committed_version();
        let mut live_business_quads = self.capture_business_quads(dataset, inc, ds_name, false)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let lg = NamedNode::new(LO_LEDGER_GRAPH);
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        if dataset.committed_version() != v_before {
            live_business_quads = self.capture_business_quads(dataset, inc, ds_name, false)?;
        }
        let fallback_txid = dataset.committed_version().unwrap_or(0) + 1;
        let (activated_gen, last_fg, next_gen, new_epoch) = {
            let live_snap = dataset.default_graph().map_err(map_tx_err)?;
            let pquads: Vec<Quad> = live_snap.quads_in_graph(&pg, None, None, None).collect();
            let mut live_prop = decode_proposals_from_quads(&pquads)?
                .remove(&pid)
                .ok_or_else(|| LoError::NotFound(format!("epoch proposal '{pid}' not found")))?;
            // 严禁在并发重试下将已激活/已驳回/已取代的终态覆写为 Superseded。
            if matches!(
                live_prop.status,
                EpochProposalStatus::ApprovedAndActivated
                    | EpochProposalStatus::Rejected
                    | EpochProposalStatus::Superseded
            ) {
                return Err(lo_conflict_err(
                    "invalid_proposal_state",
                    format!(
                        "proposal '{pid}' is already finalized ('{}')",
                        live_prop.status.as_str()
                    ),
                    "/proposal_id",
                ));
            }
            let live_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
            let live_gen = read_live_ledger_gen(&live_snap, "canonical");
            let live_wm = read_live_cursor_watermark(&live_snap);
            if live_epoch != exp_base {
                if live_epoch > live_prop.base_epoch {
                    live_prop.status = EpochProposalStatus::Superseded;
                    replace_subject_quads_in_tx(
                        tx.as_mut(),
                        &live_snap,
                        &pg,
                        &format!("{LO_PROPOSALS_ITEM_PREFIX}{pid}"),
                        proposal_quads(&pg, &live_prop)?,
                    )?;
                    replace_subject_quads_in_tx(
                        tx.as_mut(),
                        &live_snap,
                        &lg,
                        &ledger_header_iri("canonical"),
                        ledger_header_quads(&lg, "canonical", live_gen + 1, live_epoch, live_wm),
                    )?;
                    drop(live_snap);
                    tx.commit().map_err(map_tx_err)?;
                    self.ledger_store.invalidate_ref(inc, ds_name, "canonical");
                }
                return Err(LoError::EpochConflict {
                    expected: exp_base,
                    actual: live_epoch,
                });
            }
            if live_prop.status != EpochProposalStatus::HoldoutVerified
                || live_prop.patch_sha256 != exp_sha
                || live_prop.base_epoch != exp_base
            {
                return Err(lo_conflict_err(
                    "ledger_cas_conflict",
                    "proposal state drifted before atomic commit",
                    "/proposal_id",
                ));
            }
            require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
            if live_prop.valid_from_cursor < live_wm {
                return Err(lo_conflict_err(
                    "stale_valid_from_cursor",
                    format!(
                        "valid_from_cursor ({}) < live_cursor_watermark ({live_wm})",
                        live_prop.valid_from_cursor
                    ),
                    "/valid_from_cursor",
                ));
            }
            // 写门内重验抗自证防火墙，封死提交至审批间的跨事务间接依赖桥接 TOCTOU。
            enforce_schema_proposal_firewall_with_ast(
                &patch_quads,
                &base_quads,
                &live_business_quads,
                base_entry.as_ref().and_then(|e| e.ruleset.as_deref()),
                prepared.ruleset.as_deref(),
                live_prop.valid_from_cursor,
                live_wm,
            )?;
            let new_ep = exp_base + 1;
            let opts = SchemaLoadOptions {
                authority_mode: (mode == AuthorityMode::Rena).then_some(AuthorityMode::Rena),
                ..Default::default()
            };
            let (act_gen, fgens) = SchemaEpochService::commit_prepared_epoch_in_tx(
                tx.as_mut(),
                &live_snap,
                exp_base,
                &prepared,
                &opts,
                min_feed_gen_floor,
                fallback_txid,
            )?;
            live_prop.status = EpochProposalStatus::ApprovedAndActivated;
            live_prop.approved_by = Some(caller.principal_id.clone());
            live_prop.activated_epoch = Some(new_ep);
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &pg,
                &format!("{LO_PROPOSALS_ITEM_PREFIX}{pid}"),
                proposal_quads(&pg, &live_prop)?,
            )?;
            let ng = live_gen + 1;
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &lg,
                &ledger_header_iri("canonical"),
                ledger_header_quads(&lg, "canonical", ng, new_ep, live_wm),
            )?;
            drop(live_snap);
            tx.commit().map_err(map_tx_err)?;
            (act_gen, fgens.last().copied(), ng, new_ep)
        };
        prepared.snapshot.activated_at_state_gen = activated_gen;
        self.epoch_service
            .record_committed_epoch_monotonic(inc, ds_name, &Arc::new(prepared));
        self.ledger_store.invalidate_ref(inc, ds_name, "canonical");
        Ok((
            ApproveEpochProposalResponseDto {
                proposal_id: pid,
                status: EpochProposalStatus::ApprovedAndActivated,
                previous_epoch: exp_base,
                new_epoch,
                activated_at_state_gen: activated_gen,
                ledger_generation: next_gen,
                historical_epochs_mutated: false,
            },
            last_fg,
        ))
    }
}
