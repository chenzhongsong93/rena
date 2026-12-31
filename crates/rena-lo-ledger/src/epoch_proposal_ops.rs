//! `EpochChangeProposal` 权限半格判定、RLS 过滤查询、提交与驳回（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、`ExplicitDeny ≻ Allow`、基线能力不可削减。

pub(crate) use crate::epoch_proposal_auth::{
    check_verb_auth, resolve_principal_caps, to_kernel_delta_reqs,
};
use crate::ledger_firewall::enforce_schema_proposal_firewall_with_ast;
use crate::ledger_rdf_codec::{
    ledger_header_iri, ledger_header_quads, proposal_quads, validate_ledger_slug,
};
use crate::ledger_rdf_decode::{
    decode_ledger_state_from_quads, decode_proposals_from_quads, DecodedLedgerState,
};
use crate::ledger_reconcile_ops::{
    validate_and_merge_proposal_patch, validate_train_holdout_disjoint,
};
use crate::ledger_rls::{
    derive_server_security_scopes, extract_base_rule_set_prologues, is_proposal_visible,
    is_receipt_visible, parse_patch_srl_ruleset,
};
use crate::ledger_store::LedgerRdfStore;
use crate::ledger_tx_helpers::{
    check_cancelled, map_tx_err, read_live_cursor_watermark, read_live_ledger_gen,
    replace_subject_quads_in_tx, require_cas_ledger_gen,
};
use rena_lo_engine::{
    read_control_state_from_graph, read_epoch_quads_from_graph, CanonicalSnapshotView,
    RowSecurityEngine, SchemaEpochService,
};
use rena_lo_spi::{
    lo_conflict_err, now_epoch_ms, EpochChangeProposalDto, EpochProposalStatus,
    ListEpochProposalsResponseDto, LoError, LoResult, LoSnapshotView, LoWriteGate,
    ProposalCapabilityReqDto, RejectEpochProposalRequestDto, SubmitEpochProposalRequestDto,
    LO_LEDGER_GRAPH, LO_PROPOSALS_GRAPH, LO_PROPOSALS_ITEM_PREFIX,
};
use rena_rdf::parser::trig::TriGStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, PrincipalMarkings, WriteTx};
use rena_world_kernel::auth_lattice::{AuthLatticeVerb, PrincipalAuthCapabilities};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// 纪元演进提案状态机服务（纯同步，零 `HashMap / HashSet`）。
pub struct EpochProposalService {
    pub epoch_service: Arc<SchemaEpochService>,
    pub ledger_store: Arc<LedgerRdfStore>,
    pub rls_engine: Arc<RowSecurityEngine>,
    pub(crate) principal_caps: RwLock<BTreeMap<(String, String), PrincipalAuthCapabilities>>,
}

pub(crate) fn parse_trig_patch(raw: &str) -> LoResult<Vec<Quad>> {
    TriGStarParser
        .parse(raw.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| LoError::SchemaParse(format!("invalid schema_delta_trig: {e}")))
}

pub(crate) fn collect_train_receipt_ids(
    decoded: &DecodedLedgerState,
    train_residual_ids: &[String],
    strict: bool,
) -> LoResult<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for raw in train_residual_ids {
        let tr_id = raw.trim();
        match decoded.residuals.get(tr_id) {
            Some(note) => {
                out.insert(note.receipt_id.clone());
            }
            None if strict => {
                return Err(LoError::NotFound(format!(
                    "train residual note '{tr_id}' not found"
                )));
            }
            None => {}
        }
    }
    Ok(out)
}

impl EpochProposalService {
    pub fn new(
        epoch_service: Arc<SchemaEpochService>,
        ledger_store: Arc<LedgerRdfStore>,
        rls_engine: Arc<RowSecurityEngine>,
    ) -> Self {
        Self {
            epoch_service,
            ledger_store,
            rls_engine,
            principal_caps: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn set_principal_capabilities(&self, ds_name: &str, caps: PrincipalAuthCapabilities) {
        let mut guard = self
            .principal_caps
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert((ds_name.to_string(), caps.principal_id.clone()), caps);
    }

    pub fn evict_dataset(&self, ds_name: &str) {
        let mut guard = self
            .principal_caps
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|(ds, _), _| ds != ds_name);
    }

    pub(crate) fn capture_business_quads<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        include_open_facts: bool,
    ) -> LoResult<Vec<Quad>> {
        let can_view = CanonicalSnapshotView::capture(dataset, ds_name, inc, 0, None, None)?;
        let mut out = Vec::new();
        can_view.visit_merged_quads(None, None, None, include_open_facts, &mut |q| {
            out.push(q.clone());
            true
        });
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn proposal_visible_checked(
        &self,
        caller: &PrincipalMarkings,
        filter: Option<&rena_lo_ops::CompiledLoSnapshotFilter>,
        decoded: &DecodedLedgerState,
        base_prologues: &[Quad],
        prop: &EpochChangeProposalDto,
    ) -> bool {
        let Some(flt) = filter else {
            return true;
        };
        if !flt.policy().marking_policy_enabled {
            return true;
        }
        let patch_quads = match parse_trig_patch(&prop.schema_delta_trig) {
            Ok(qs) => qs,
            Err(_) => return false,
        };
        let patch_ruleset = match parse_patch_srl_ruleset(base_prologues, &patch_quads) {
            Ok(rs) => rs,
            Err(_) => return false,
        };
        is_proposal_visible(
            Some(flt),
            caller,
            prop,
            decoded,
            &patch_quads,
            patch_ruleset.as_ref(),
        )
    }

    pub fn list_proposals<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        status_filter: Option<EpochProposalStatus>,
    ) -> LoResult<ListEpochProposalsResponseDto> {
        let filter = self
            .rls_engine
            .build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        let snap = dataset.default_graph().map_err(map_tx_err)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let pquads: Vec<Quad> = snap.quads_in_graph(&pg, None, None, None).collect();
        let all_props = decode_proposals_from_quads(&pquads)?;
        let mut prologues_by_epoch: BTreeMap<u64, Vec<Quad>> = BTreeMap::new();
        for p in all_props.values() {
            if p.base_epoch > 0 && !prologues_by_epoch.contains_key(&p.base_epoch) {
                let bq = read_epoch_quads_from_graph(&snap, p.base_epoch).unwrap_or_default();
                prologues_by_epoch.insert(p.base_epoch, extract_base_rule_set_prologues(&bq));
            }
        }
        drop(snap);
        let decoded = self
            .ledger_store
            .load_state(dataset, inc, ds_name, "canonical")?;
        let mut proposals: Vec<EpochChangeProposalDto> = all_props
            .into_values()
            .filter(|p| status_filter.is_none_or(|f| p.status == f))
            .filter(|p| {
                let prologues = prologues_by_epoch
                    .get(&p.base_epoch)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                self.proposal_visible_checked(caller, filter.as_deref(), &decoded, prologues, p)
            })
            .collect();
        proposals.sort_by(|a, b| a.proposal_id.cmp(&b.proposal_id));
        Ok(ListEpochProposalsResponseDto {
            dataset: ds_name.to_string(),
            ledger_generation: decoded.ledger_generation,
            proposals,
        })
    }

    pub fn get_proposal<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        proposal_id: &str,
    ) -> LoResult<EpochChangeProposalDto> {
        let slug = validate_ledger_slug(proposal_id, "/proposal_id")?;
        let filter = self
            .rls_engine
            .build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        let snap = dataset.default_graph().map_err(map_tx_err)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let pquads: Vec<Quad> = snap.quads_in_graph(&pg, None, None, None).collect();
        let not_found = || LoError::NotFound(format!("epoch proposal '{slug}' not found"));
        let prop = decode_proposals_from_quads(&pquads)?
            .remove(&slug)
            .ok_or_else(not_found)?;
        let prologues = if prop.base_epoch > 0 {
            let bq = read_epoch_quads_from_graph(&snap, prop.base_epoch).unwrap_or_default();
            extract_base_rule_set_prologues(&bq)
        } else {
            Vec::new()
        };
        drop(snap);
        let decoded = self
            .ledger_store
            .load_state(dataset, inc, ds_name, "canonical")?;
        if !self.proposal_visible_checked(caller, filter.as_deref(), &decoded, &prologues, &prop) {
            return Err(not_found());
        }
        Ok(prop)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_proposal<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        is_human_exempt: bool,
        req: &SubmitEpochProposalRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<(EpochChangeProposalDto, u64)> {
        check_cancelled(cancel)?;
        let pid = validate_ledger_slug(&req.proposal_id, "/proposal_id")?;
        let (mode, _, _) = self.epoch_service.control_metadata(dataset)?;
        let caps = resolve_principal_caps(&self.principal_caps, ds_name, caller, is_human_exempt)?;
        check_verb_auth(
            AuthLatticeVerb::Propose,
            &caps,
            &to_kernel_delta_reqs(&req.capability_reqs, mode),
            "/proposer",
        )?;
        let patch_quads = parse_trig_patch(&req.schema_delta_trig)?;
        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let v_before = dataset.committed_version();
        let mut live_business_quads = self.capture_business_quads(dataset, inc, ds_name, false)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        if dataset.committed_version() != v_before {
            live_business_quads = self.capture_business_quads(dataset, inc, ds_name, false)?;
        }
        let filter = self
            .rls_engine
            .build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let live_gen = read_live_ledger_gen(&live_snap, "canonical");
        require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let psubj = Term::NamedNode(NamedNode::new(format!("{LO_PROPOSALS_ITEM_PREFIX}{pid}")));
        if live_snap
            .quads_in_graph(&pg, Some(&psubj), None, None)
            .next()
            .is_some()
        {
            return Err(lo_conflict_err(
                "duplicate_proposal_id",
                format!("proposal '{pid}' already exists"),
                "/proposal_id",
            ));
        }
        let live_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        if req.base_epoch != live_epoch {
            return Err(LoError::EpochConflict {
                expected: req.base_epoch,
                actual: live_epoch,
            });
        }
        let base_quads = if live_epoch > 0 {
            read_epoch_quads_from_graph(&live_snap, live_epoch)?
        } else {
            Vec::new()
        };
        let live_wm = read_live_cursor_watermark(&live_snap);
        let (merged, patch_sha256, _) = validate_and_merge_proposal_patch(
            &base_quads,
            &patch_quads,
            req.valid_from_cursor,
            live_wm,
            &req.schema_delta_trig,
        )?;
        let base_entry = if live_epoch > 0 {
            Some(
                self.epoch_service
                    .prepare_compiled_entry_checked(live_epoch, base_quads.clone())?,
            )
        } else {
            None
        };
        let cand_entry = self
            .epoch_service
            .prepare_compiled_entry_checked(live_epoch + 1, merged)?;
        let lg = NamedNode::new(LO_LEDGER_GRAPH);
        let lquads: Vec<Quad> = live_snap.quads_in_graph(&lg, None, None, None).collect();
        let decoded = decode_ledger_state_from_quads(&lquads, "canonical")?;
        let train_receipts = collect_train_receipt_ids(&decoded, &req.train_residual_ids, true)?;
        for hr_id in &req.holdout_receipt_ids {
            let trimmed = hr_id.trim();
            let rcpt = decoded.receipts.get(trimmed).ok_or_else(|| {
                LoError::NotFound(format!("holdout receipt '{trimmed}' not found"))
            })?;
            if let Some(flt) = filter.as_deref() {
                if !is_receipt_visible(flt, rcpt) {
                    return Err(LoError::NotFound(format!(
                        "holdout receipt '{trimmed}' not found"
                    )));
                }
            }
        }
        if let Some(flt) = filter.as_deref() {
            for tr_id in &req.train_residual_ids {
                let note = decoded.residuals.get(tr_id.trim()).ok_or_else(|| {
                    LoError::NotFound(format!("train residual note '{}' not found", tr_id.trim()))
                })?;
                if decoded
                    .receipts
                    .get(&note.receipt_id)
                    .is_none_or(|r| !is_receipt_visible(flt, r))
                {
                    return Err(LoError::NotFound(format!(
                        "train residual note '{}' not found",
                        tr_id.trim()
                    )));
                }
            }
        }
        validate_train_holdout_disjoint(
            &req.train_residual_ids,
            &train_receipts,
            &req.holdout_receipt_ids,
            2,
        )?;
        enforce_schema_proposal_firewall_with_ast(
            &patch_quads,
            &base_quads,
            &live_business_quads,
            base_entry.as_ref().and_then(|e| e.ruleset.as_deref()),
            cand_entry.ruleset.as_deref(),
            req.valid_from_cursor,
            live_wm,
        )?;
        let base_prologues = extract_base_rule_set_prologues(&base_quads);
        let patch_ruleset = parse_patch_srl_ruleset(&base_prologues, &patch_quads)?;
        let derived_scopes =
            derive_server_security_scopes(filter.as_deref(), &patch_quads, patch_ruleset.as_ref());
        let mut merged_cap_reqs = req.capability_reqs.clone();
        if !derived_scopes.is_empty() {
            merged_cap_reqs.push(ProposalCapabilityReqDto {
                delta_id: "server_derived_rls_scopes".to_string(),
                required_by_verb: BTreeMap::new(),
                touched_security_scopes: derived_scopes.into_iter().collect(),
            });
        }
        check_verb_auth(
            AuthLatticeVerb::Propose,
            &caps,
            &to_kernel_delta_reqs(&merged_cap_reqs, mode),
            "/proposer",
        )?;
        let dto = EpochChangeProposalDto {
            proposal_id: pid,
            base_epoch: live_epoch,
            status: EpochProposalStatus::Proposed,
            valid_from_cursor: req.valid_from_cursor,
            train_residual_ids: req
                .train_residual_ids
                .iter()
                .map(|s| s.trim().to_string())
                .collect(),
            holdout_receipt_ids: req
                .holdout_receipt_ids
                .iter()
                .map(|s| s.trim().to_string())
                .collect(),
            competing_mechanism_iris: req.competing_mechanism_iris.clone(),
            schema_delta_trig: req.schema_delta_trig.clone(),
            patch_sha256,
            holdout_report: None,
            holdout_evidence_digest: None,
            capability_reqs: merged_cap_reqs,
            proposed_by: caller.principal_id.clone(),
            approved_by: None,
            activated_epoch: None,
            rejection_reason: None,
            proposed_at_ms: now_epoch_ms(),
        };
        if !is_proposal_visible(
            filter.as_deref(),
            caller,
            &dto,
            &decoded,
            &patch_quads,
            patch_ruleset.as_ref(),
        ) {
            return Err(LoError::Forbidden(
                "proposal touches security scopes or entities hidden from caller".to_string(),
            ));
        }
        for q in &proposal_quads(&pg, &dto)? {
            tx.insert(q).map_err(map_tx_err)?;
        }
        let next_gen = live_gen + 1;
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
        Ok((dto, next_gen))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reject_proposal<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        caller: &PrincipalMarkings,
        is_human_exempt: bool,
        proposal_id: &str,
        req: &RejectEpochProposalRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<(EpochChangeProposalDto, u64)> {
        check_cancelled(cancel)?;
        let pid = validate_ledger_slug(proposal_id, "/proposal_id")?;
        let (mode, _, _) = self.epoch_service.control_metadata(dataset)?;
        let caps = resolve_principal_caps(&self.principal_caps, ds_name, caller, is_human_exempt)?;
        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        let filter = self
            .rls_engine
            .build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let pg = NamedNode::new(LO_PROPOSALS_GRAPH);
        let pquads: Vec<Quad> = live_snap.quads_in_graph(&pg, None, None, None).collect();
        let not_found = || LoError::NotFound(format!("epoch proposal '{pid}' not found"));
        let mut prop = decode_proposals_from_quads(&pquads)?
            .remove(&pid)
            .ok_or_else(not_found)?;
        let lg = NamedNode::new(LO_LEDGER_GRAPH);
        let lquads: Vec<Quad> = live_snap.quads_in_graph(&lg, None, None, None).collect();
        let decoded = decode_ledger_state_from_quads(&lquads, "canonical")?;
        let base_prologues = if prop.base_epoch > 0 {
            let bq = read_epoch_quads_from_graph(&live_snap, prop.base_epoch).unwrap_or_default();
            extract_base_rule_set_prologues(&bq)
        } else {
            Vec::new()
        };
        if !self.proposal_visible_checked(
            caller,
            filter.as_deref(),
            &decoded,
            &base_prologues,
            &prop,
        ) {
            return Err(not_found());
        }
        check_verb_auth(
            AuthLatticeVerb::Commit,
            &caps,
            &to_kernel_delta_reqs(&prop.capability_reqs, mode),
            "/approver",
        )?;
        if matches!(
            prop.status,
            EpochProposalStatus::ApprovedAndActivated
                | EpochProposalStatus::Superseded
                | EpochProposalStatus::Rejected
        ) {
            return Err(lo_conflict_err(
                "invalid_proposal_state",
                format!(
                    "proposal '{pid}' is already finalized ('{}')",
                    prop.status.as_str()
                ),
                "/proposal_id",
            ));
        }
        let live_gen = read_live_ledger_gen(&live_snap, "canonical");
        require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
        let live_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        let live_wm = read_live_cursor_watermark(&live_snap);
        prop.status = EpochProposalStatus::Rejected;
        prop.rejection_reason = Some(req.reason.clone());
        let next_gen = live_gen + 1;
        replace_subject_quads_in_tx(
            tx.as_mut(),
            &live_snap,
            &pg,
            &format!("{LO_PROPOSALS_ITEM_PREFIX}{pid}"),
            proposal_quads(&pg, &prop)?,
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
        Ok((prop, next_gen))
    }
}
