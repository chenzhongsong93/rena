//! `EpochChangeProposal` 反事实双纪元留出验证（零人工喂数、禁多值喷洒与覆盖丢失掩盖）（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、零外部预测覆写、零 `i128::MIN.abs()` 溢出。

use crate::epoch_proposal_holdout_helpers::{
    collect_distinct_derived_objects, parse_single_derived_micros, run_real_fiber_check,
    sat_u128_to_i128, PrefixSnapshotView,
};
use crate::epoch_proposal_ops::{
    check_verb_auth, collect_train_receipt_ids, parse_trig_patch, resolve_principal_caps,
    to_kernel_delta_reqs, EpochProposalService,
};
use crate::ledger_patch_helpers::{build_counterfactual_holdout_quads, filter_quads_prefix_cursor};
use crate::ledger_rdf_codec::{
    json_term_to_rdf_simple, ledger_header_iri, ledger_header_quads, proposal_quads,
    validate_ledger_slug,
};
use crate::ledger_rdf_decode::{decode_ledger_state_from_quads, decode_proposals_from_quads};
use crate::ledger_reconcile_ops::{
    validate_and_merge_proposal_patch, validate_train_holdout_disjoint,
};
use crate::ledger_rls::is_receipt_visible;
use crate::ledger_tx_helpers::{
    check_cancelled, map_tx_err, read_live_cursor_watermark, read_live_ledger_gen,
    replace_subject_quads_in_tx, require_cas_ledger_gen,
};
use rena_lo_engine::{
    eval_lo_rules, read_control_state_from_graph, read_epoch_quads_from_graph,
    run_scoped_op3_validation_with_derived, CompiledEpochEntry, LoSparqlBridge, Op2EvalInput,
};
use rena_lo_ops::sha256_hex;
use rena_lo_spi::{
    lo_conflict_err, AblationSpec, AuthorityMode, EpochChangeProposalDto, EpochProposalStatus,
    HoldoutSampleErrorDto, HoldoutValidationReportDto, JsonTerm, LoError, LoRef, LoResult,
    LoWriteGate, ObservationExpectation, ValidateHoldoutRequestDto, LO_LEDGER_GRAPH,
    LO_PROPOSALS_GRAPH, LO_PROPOSALS_ITEM_PREFIX,
};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, PrincipalMarkings, WriteTx};
use rena_world_kernel::auth_lattice::AuthLatticeVerb;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
fn run_epoch_op2_op3(
    bridge: &Arc<LoSparqlBridge>,
    ds_name: &str,
    inc: usize,
    dataset_gen: u64,
    mode: AuthorityMode,
    entry: &CompiledEpochEntry,
    prefix_quads: &[Quad],
    cursors: &[u64],
    eval_cursor: u64,
    cancel: Option<&AtomicBool>,
) -> LoResult<(Vec<Quad>, usize)> {
    let empty = BTreeSet::new();
    let ablation = AblationSpec::default();
    let mut eval_derived = Vec::new();
    let mut violations = 0usize;
    for &c in cursors {
        check_cancelled(cancel)?;
        let op2 = eval_lo_rules(
            bridge,
            &Op2EvalInput {
                base_quads: prefix_quads,
                epoch_entry: entry,
                cursor: c,
                ablation: &ablation,
                facets_include: &empty,
                facets_exclude: &empty,
                rank_by: None,
                max_signals: 1024,
                fanout_capped: &[],
                cancel,
            },
        )?;
        let prefix_view = PrefixSnapshotView {
            dataset_name: ds_name,
            resolved_ref: LoRef::Canonical { generations: None },
            incarnation: inc,
            dataset_gen,
            authority_mode: mode,
            epoch: entry.snapshot.epoch,
            cursor: c,
            graph_gens: BTreeMap::new(),
            quads: prefix_quads,
            open_facts: &[],
        };
        let op3 = run_scoped_op3_validation_with_derived(
            Arc::clone(bridge),
            Some(entry),
            prefix_quads,
            &op2.derived_quads,
            &prefix_view,
            &ablation,
            false,
        )?;
        violations += op3.violations.len();
        if c == eval_cursor {
            eval_derived = op2.derived_quads;
        }
    }
    Ok((eval_derived, violations))
}

fn holdout_fail(code: &str, msg: String, receipt_id: &str) -> LoError {
    LoError::Structured {
        status: 422,
        code: code.into(),
        message: msg,
        details: serde_json::json!({
            "pointer": "/holdout_receipt_ids",
            "receipt_id": receipt_id
        }),
    }
}

impl EpochProposalService {
    #[allow(clippy::too_many_arguments)]
    pub fn validate_holdout<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        is_human_exempt: bool,
        proposal_id: &str,
        req: &ValidateHoldoutRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<(EpochChangeProposalDto, u64)> {
        check_cancelled(cancel)?;
        let pid = validate_ledger_slug(proposal_id, "/proposal_id")?;
        let prop = self.get_proposal(dataset, inc, ds_name, caller, &pid)?;
        if prop.status != EpochProposalStatus::Proposed {
            return Err(lo_conflict_err(
                "invalid_proposal_state",
                format!(
                    "proposal '{pid}' must be 'proposed', got '{}'",
                    prop.status.as_str()
                ),
                "/proposal_id",
            ));
        }
        let (mode, _, _) = self.epoch_service.control_metadata(dataset)?;
        let caps = resolve_principal_caps(&self.principal_caps, ds_name, caller, is_human_exempt)?;
        check_verb_auth(
            AuthLatticeVerb::Simulate,
            &caps,
            &to_kernel_delta_reqs(&prop.capability_reqs, mode),
            "/caller",
        )?;
        let filter = self
            .rls_engine
            .build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        let dataset_gen = dataset.committed_version().unwrap_or(0);
        let snap = dataset.default_graph().map_err(map_tx_err)?;
        let live_gen = read_live_ledger_gen(&snap, "canonical");
        require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
        let lg = NamedNode::new(LO_LEDGER_GRAPH);
        let lquads: Vec<Quad> = snap.quads_in_graph(&lg, None, None, None).collect();
        let base_quads = if prop.base_epoch > 0 {
            read_epoch_quads_from_graph(&snap, prop.base_epoch)?
        } else {
            Vec::new()
        };
        drop(snap);

        let decoded = decode_ledger_state_from_quads(&lquads, "canonical")?;
        let train_receipts = collect_train_receipt_ids(&decoded, &prop.train_residual_ids, false)?;
        validate_train_holdout_disjoint(
            &prop.train_residual_ids,
            &train_receipts,
            &prop.holdout_receipt_ids,
            2,
        )?;
        let patch_quads = parse_trig_patch(&prop.schema_delta_trig)?;
        let (merged, _, superseded_old) = validate_and_merge_proposal_patch(
            &base_quads,
            &patch_quads,
            prop.valid_from_cursor,
            0,
            &prop.schema_delta_trig,
        )?;
        let base_entry = self
            .epoch_service
            .prepare_compiled_entry_checked(prop.base_epoch.max(1), base_quads.clone())?;
        // 先核验真实合并纪元合法性，再以反事实 [0, ∞) 内存态窗口在历史留出游标上重放候选新规则。
        let _real_cand_entry = self
            .epoch_service
            .prepare_compiled_entry_checked(prop.base_epoch + 1, merged)?;
        let cf_quads =
            build_counterfactual_holdout_quads(&base_quads, &patch_quads, &superseded_old);
        let cf_cand_entry = self
            .epoch_service
            .prepare_compiled_entry_checked(prop.base_epoch + 1, cf_quads)?;

        let mut world_quads = self.capture_business_quads(dataset, inc, ds_name, true)?;
        if let Some(flt) = filter.as_deref() {
            world_quads.retain(|q| flt.is_merged_quad_visible(q));
        }

        let bridge = Arc::new(LoSparqlBridge::new());
        let (mut base_total, mut cand_total, mut total_violations) = (0u128, 0u128, 0usize);
        let mut samples = Vec::new();
        let mut holdout_rcpt_refs = Vec::new();
        for hid in &prop.holdout_receipt_ids {
            check_cancelled(cancel)?;
            let rcpt = decoded
                .receipts
                .get(hid)
                .ok_or_else(|| LoError::NotFound(format!("holdout receipt '{hid}' not found")))?;
            if let Some(flt) = filter.as_deref() {
                if !is_receipt_visible(flt, rcpt) {
                    return Err(LoError::NotFound(format!(
                        "holdout receipt '{hid}' not found"
                    )));
                }
            }
            if rcpt.status != "matched" && rcpt.status != "deviated" {
                return Err(holdout_fail(
                    "holdout_receipt_unobserved",
                    format!(
                        "holdout receipt '{hid}' is '{}' (must be observed)",
                        rcpt.status
                    ),
                    hid,
                ));
            }
            holdout_rcpt_refs.push(rcpt);
            let prefix = filter_quads_prefix_cursor(&world_quads, rcpt.recorded_at_cursor);
            let eval_cursor = rcpt.due_at_cursor.max(rcpt.recorded_at_cursor);
            let cursors = if rcpt.due_at_cursor == rcpt.recorded_at_cursor {
                vec![rcpt.recorded_at_cursor]
            } else {
                vec![rcpt.recorded_at_cursor, rcpt.due_at_cursor]
            };
            let (base_derived, _) = run_epoch_op2_op3(
                &bridge,
                ds_name,
                inc,
                dataset_gen,
                mode,
                &base_entry,
                &prefix,
                &cursors,
                eval_cursor,
                cancel,
            )?;
            let (cand_derived, viols) = run_epoch_op2_op3(
                &bridge,
                ds_name,
                inc,
                dataset_gen,
                mode,
                &cf_cand_entry,
                &prefix,
                &cursors,
                eval_cursor,
                cancel,
            )?;
            total_violations += viols;
            let pred_iri = rcpt.expectation.predicate_iri();
            let base_objs =
                collect_distinct_derived_objects(&base_derived, &rcpt.target_subject_iri, pred_iri);
            let cand_objs =
                collect_distinct_derived_objects(&cand_derived, &rcpt.target_subject_iri, pred_iri);
            let (base_err, cand_err, tol_u) = match &rcpt.expectation {
                ObservationExpectation::NumericBandMicros {
                    target_micros,
                    tolerance_micros,
                    ..
                } => {
                    if cand_objs.len() > 1 {
                        return Err(holdout_fail(
                            "holdout_validation_failed",
                            format!("ambiguous_candidate_prediction: multiple values derived for '{hid}'"),
                            hid,
                        ));
                    }
                    let obs = rcpt.observed_value_micros.unwrap_or(*target_micros);
                    let base_pred = base_objs
                        .iter()
                        .next()
                        .and_then(parse_single_derived_micros);
                    let cand_pred = cand_objs
                        .iter()
                        .next()
                        .and_then(parse_single_derived_micros);
                    // 严禁在取代旧规则后候选丢失推导覆盖时借用旧 base_pred 充数。
                    let cand_val = match (cand_pred, base_pred) {
                        (Some(cv), _) => cv,
                        (None, Some(_)) => {
                            return Err(holdout_fail(
                                "holdout_validation_failed",
                                format!(
                                    "candidate_coverage_loss: candidate lost derivation coverage on '{hid}'"
                                ),
                                hid,
                            ));
                        }
                        (None, None) => *target_micros,
                    };
                    let base_val = base_pred.unwrap_or(*target_micros);
                    (
                        obs.abs_diff(base_val),
                        obs.abs_diff(cand_val),
                        *tolerance_micros as u128,
                    )
                }
                ObservationExpectation::ExactTerm { expected, .. } => {
                    if cand_objs.len() > 1 {
                        return Err(holdout_fail(
                            "holdout_validation_failed",
                            format!("ambiguous_candidate_prediction: spray rule derived {} values for '{hid}'", cand_objs.len()),
                            hid,
                        ));
                    }
                    let obs_term = rcpt
                        .observed_payload_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<JsonTerm>(raw).ok())
                        .map(|jt| json_term_to_rdf_simple(&jt))
                        .unwrap_or_else(|| json_term_to_rdf_simple(expected));
                    let b_hit = base_objs.len() == 1 && base_objs.contains(&obs_term);
                    let c_hit = cand_objs.len() == 1 && cand_objs.contains(&obs_term);
                    (
                        if b_hit { 0 } else { 1_000_000 },
                        if c_hit { 0 } else { 1_000_000 },
                        0,
                    )
                }
            };
            if cand_err > tol_u.max(base_err) {
                return Err(holdout_fail(
                    "holdout_validation_failed",
                    format!("candidate error ({cand_err}) degraded on '{hid}'"),
                    hid,
                ));
            }
            base_total = base_total.saturating_add(base_err);
            cand_total = cand_total.saturating_add(cand_err);
            samples.push(HoldoutSampleErrorDto {
                receipt_id: hid.clone(),
                recorded_at_cursor: rcpt.recorded_at_cursor,
                base_abs_error_micros: sat_u128_to_i128(base_err),
                candidate_abs_error_micros: sat_u128_to_i128(cand_err),
                tolerance_micros: sat_u128_to_i128(tol_u),
            });
        }
        if total_violations > 0 {
            return Err(LoError::Structured {
                status: 422,
                code: "holdout_shacl_violation".into(),
                message: format!(
                    "candidate epoch produced {total_violations} OP3 SHACL violations"
                ),
                details: serde_json::json!({ "pointer": "/schema_delta_trig", "violations": total_violations }),
            });
        }
        if cand_total >= base_total {
            return Err(LoError::Structured {
                status: 422,
                code: "holdout_validation_failed".into(),
                message: format!(
                    "candidate error ({cand_total}) did not strictly improve over base ({base_total})"
                ),
                details: serde_json::json!({ "pointer": "/holdout_receipt_ids" }),
            });
        }
        let fiber_ok = if req.require_fiber_certification {
            if !run_real_fiber_check(req.fiber_check_json.as_ref(), &holdout_rcpt_refs)? {
                return Err(LoError::Structured {
                    status: 422,
                    code: "holdout_fiber_uncertified".into(),
                    message: "pointwise fiber certification did not reach CertifiedInK".into(),
                    details: serde_json::json!({ "pointer": "/require_fiber_certification" }),
                });
            }
            true
        } else {
            false
        };
        let report = HoldoutValidationReportDto {
            base_epoch: prop.base_epoch,
            patch_sha256: prop.patch_sha256.clone(),
            base_total_error_micros: sat_u128_to_i128(base_total),
            candidate_total_error_micros: sat_u128_to_i128(cand_total),
            post_inference_shacl_violations: 0,
            fiber_certified: fiber_ok,
            samples,
        };
        let rep_json =
            serde_json::to_string(&report).map_err(|e| LoError::Internal(e.to_string()))?;

        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let cur_gen = read_live_ledger_gen(&live_snap, "canonical");
        require_cas_ledger_gen(req.cas_ledger_generation, cur_gen)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let pquads: Vec<Quad> = live_snap.quads_in_graph(&pg, None, None, None).collect();
        let mut live_prop = decode_proposals_from_quads(&pquads)?
            .remove(&pid)
            .ok_or_else(|| LoError::NotFound(format!("epoch proposal '{pid}' not found")))?;
        if live_prop.status != EpochProposalStatus::Proposed {
            return Err(lo_conflict_err(
                "invalid_proposal_state",
                format!(
                    "proposal '{pid}' drifted to '{}'",
                    live_prop.status.as_str()
                ),
                "/proposal_id",
            ));
        }
        let live_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        if live_epoch != live_prop.base_epoch {
            return Err(LoError::EpochConflict {
                expected: live_prop.base_epoch,
                actual: live_epoch,
            });
        }
        let live_wm = read_live_cursor_watermark(&live_snap);
        live_prop.holdout_evidence_digest = Some(sha256_hex(rep_json.as_bytes()));
        live_prop.holdout_report = Some(report);
        live_prop.status = EpochProposalStatus::HoldoutVerified;
        let next_gen = cur_gen + 1;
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
            ledger_header_quads(&lg, "canonical", next_gen, live_epoch, live_wm),
        )?;
        drop(live_snap);
        tx.commit().map_err(map_tx_err)?;
        self.ledger_store.invalidate_ref(inc, ds_name, "canonical");
        Ok((live_prop, next_gen))
    }
}
