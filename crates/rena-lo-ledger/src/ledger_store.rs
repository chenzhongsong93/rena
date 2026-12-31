//! `urn:rena:lo:ledger` 持久稀疏账本存储与 Quine–Duhem 观测残差对账服务（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、按 `ref_slug` 隔离、全入口接 RLS 与取消令牌。

use crate::ledger_rdf_codec::{
    ledger_header_quads, ledger_item_iri, receipt_quads, residual_quads, validate_ledger_slug,
};
use crate::ledger_rdf_decode::{
    build_verify_ledger, decode_ledger_state_from_quads, DecodedLedgerState,
};
use crate::ledger_reconcile_ops::{
    evaluate_observation_band, triage_quine_duhem, BandEvaluationResult,
};
use crate::ledger_rls::{check_ref_visible, filter_ledger_for_rls, is_receipt_visible};
pub use crate::ledger_tx_helpers::read_live_cursor_watermark;
pub(crate) use crate::ledger_tx_helpers::{
    check_cancelled, map_tx_err, read_live_ledger_gen, read_live_ref_header_cursor,
    replace_subject_quads_in_tx, require_cas_ledger_gen,
};
use rena_lo_engine::{read_control_state_from_graph, RowSecurityEngine};
use rena_lo_spi::{
    lo_bad_req, lo_branch_graph_iri, lo_conflict_err, AuthorityMode, LedgerQueryResponseDto,
    LoError, LoResult, LoWriteGate, ObservationExpectation, PersistedPredictionReceiptDto,
    PersistedResidualNoteDto, ReconcileLedgerRequestDto, ReconcileLedgerResponseDto,
    RecordReceiptRequestDto, RecordReceiptResponseDto, LO_LEDGER_GRAPH,
};
use rena_lo_verify::SparseEnsembleLedger;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, PrincipalMarkings, WriteTx};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

type LedgerCacheKey = (usize, String, String);
type LedgerCacheEntry = (u64, Arc<DecodedLedgerState>);

fn poisoned_cache_err<T>(_: T) -> LoError {
    LoError::Storage("ledger cache lock poisoned".into())
}

/// `urn:rena:lo:ledger` 持久化存储管理器（内存仅保存 S3 可重建快照缓存）。
#[derive(Debug, Default)]
pub struct LedgerRdfStore {
    cache: RwLock<BTreeMap<LedgerCacheKey, LedgerCacheEntry>>,
}

impl LedgerRdfStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn evict_dataset(&self, ds_name: &str) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, name, _), _| name != ds_name);
    }

    pub fn invalidate_ref(&self, inc: usize, ds_name: &str, ref_slug: &str) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(inc, ds_name.to_string(), ref_slug.to_string()));
    }

    fn update_cache(
        &self,
        inc: usize,
        ds_name: &str,
        ref_slug: &str,
        state: Arc<DecodedLedgerState>,
    ) -> LoResult<()> {
        let key = (inc, ds_name.to_string(), ref_slug.to_string());
        let mut guard = self.cache.write().map_err(poisoned_cache_err)?;
        let should = guard
            .get(&key)
            .is_none_or(|(gen, _)| state.ledger_generation >= *gen);
        if should {
            guard.insert(key, (state.ledger_generation, state));
        }
        Ok(())
    }

    pub fn load_state<D: Dataset>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        ref_slug: &str,
    ) -> LoResult<Arc<DecodedLedgerState>> {
        let slug = validate_ledger_slug(ref_slug, "/ref")?;
        let snap = dataset.default_graph().map_err(map_tx_err)?;
        let live_gen = read_live_ledger_gen(&snap, &slug);
        let key = (inc, ds_name.to_string(), slug.clone());
        {
            let guard = self.cache.read().map_err(poisoned_cache_err)?;
            if let Some((cached_gen, cached)) = guard.get(&key) {
                if *cached_gen == live_gen {
                    return Ok(Arc::clone(cached));
                }
            }
        }
        let g = NamedNode::new(LO_LEDGER_GRAPH);
        let quads: Vec<Quad> = snap.quads_in_graph(&g, None, None, None).collect();
        drop(snap);
        let decoded = Arc::new(decode_ledger_state_from_quads(&quads, &slug)?);
        self.update_cache(inc, ds_name, &slug, Arc::clone(&decoded))?;
        Ok(decoded)
    }

    pub fn load_verify_ledger<D: Dataset>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        ref_slug: &str,
        authority_mode: AuthorityMode,
    ) -> LoResult<SparseEnsembleLedger> {
        let state = self.load_state(dataset, inc, ds_name, ref_slug)?;
        build_verify_ledger(&state, ref_slug, authority_mode)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn query_ledger<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        inc: usize,
        ds_name: &str,
        rls_engine: &RowSecurityEngine,
        caller: &PrincipalMarkings,
        ref_slug: &str,
        include_receipts: bool,
        include_residuals: bool,
    ) -> LoResult<LedgerQueryResponseDto> {
        let slug = validate_ledger_slug(ref_slug, "/ref")?;
        let filter = rls_engine.build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        check_ref_visible(filter.as_deref(), &slug)?;
        let state = self.load_state(dataset, inc, ds_name, &slug)?;
        let snap = dataset.default_graph().map_err(map_tx_err)?;
        let schema_epoch =
            read_control_state_from_graph(&snap)?.map_or(state.bound_epoch, |(ep, _)| ep);
        let cursor = if slug == "canonical" {
            read_live_cursor_watermark(&snap).max(state.cursor)
        } else {
            read_live_ref_header_cursor(&snap, &slug).max(state.cursor)
        };
        drop(snap);
        let resp = LedgerQueryResponseDto {
            dataset: ds_name.to_string(),
            ref_slug: slug,
            ledger_generation: state.ledger_generation,
            schema_epoch,
            cursor,
            mechanism_count: state.mechanisms.len(),
            assumption_count: state.assumptions.len(),
            edge_count: state.edges.len(),
            nogood_count: state.nogoods.len(),
            verified_fact_count: state.verified_facts.len(),
            receipts: if include_receipts {
                state.receipts.values().cloned().collect()
            } else {
                Vec::new()
            },
            residuals: if include_residuals {
                state.residuals.values().cloned().collect()
            } else {
                Vec::new()
            },
        };
        Ok(filter_ledger_for_rls(
            resp,
            &state,
            filter.as_deref(),
            caller,
        ))
    }

    /// 差量登记预测回执（强制 CAS、RLS 可见性检查、取消令牌与单调头部水位）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_receipt<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        rls_engine: &RowSecurityEngine,
        caller: &PrincipalMarkings,
        req: &RecordReceiptRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<RecordReceiptResponseDto> {
        check_cancelled(cancel)?;
        let ref_slug =
            validate_ledger_slug(req.target_ref.as_deref().unwrap_or("canonical"), "/ref")?;
        let receipt_id = validate_ledger_slug(&req.receipt.receipt_id, "/receipt/receipt_id")?;
        let bad_iri =
            |s: &str| s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control());
        if bad_iri(&req.receipt.target_subject_iri) {
            return Err(lo_bad_req(
                "/receipt/target_subject_iri",
                "invalid_iri",
                "target_subject_iri must be non-empty without whitespace or control chars",
                "valid IRI",
            ));
        }
        if bad_iri(req.receipt.expectation.predicate_iri()) {
            return Err(lo_bad_req(
                "/receipt/expectation/predicate_iri",
                "invalid_iri",
                "predicate_iri must be non-empty without whitespace or control chars",
                "valid IRI",
            ));
        }
        if let ObservationExpectation::NumericBandMicros {
            tolerance_micros,
            unit_iri,
            ..
        } = &req.receipt.expectation
        {
            if bad_iri(unit_iri) {
                return Err(lo_bad_req(
                    "/receipt/expectation/unit_iri",
                    "invalid_iri",
                    "unit_iri must be non-empty without whitespace or control chars",
                    "valid IRI",
                ));
            }
            if *tolerance_micros < 0 {
                return Err(lo_bad_req(
                    "/receipt/expectation/tolerance_micros",
                    "invalid_tolerance",
                    "tolerance_micros must be >= 0",
                    "non-negative integer",
                ));
            }
        }
        let filter = rls_engine.build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        check_ref_visible(filter.as_deref(), &ref_slug)?;
        let g = NamedNode::new(LO_LEDGER_GRAPH);
        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let live_gen = read_live_ledger_gen(&live_snap, &ref_slug);
        require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
        let rcpt_iri = ledger_item_iri(&ref_slug, "receipt", &receipt_id);
        let subj = Term::NamedNode(NamedNode::new(rcpt_iri));
        if live_snap
            .quads_in_graph(&g, Some(&subj), None, None)
            .next()
            .is_some()
        {
            return Err(lo_conflict_err(
                "duplicate_receipt_id",
                format!("prediction receipt '{receipt_id}' already exists"),
                "/receipt/receipt_id",
            ));
        }
        let live_wm = if ref_slug == "canonical" {
            read_live_cursor_watermark(&live_snap)
        } else {
            read_live_ref_header_cursor(&live_snap, &ref_slug)
        };
        let cursor = req.receipt.recorded_at_cursor.unwrap_or(live_wm);
        let bound_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        let dto = PersistedPredictionReceiptDto {
            receipt_id: receipt_id.clone(),
            target_ref: ref_slug.clone(),
            target_subject_iri: req.receipt.target_subject_iri.clone(),
            mechanism_id: req.receipt.mechanism_id.clone(),
            expectation: req.receipt.expectation.clone(),
            dependent_assumptions: req.receipt.dependent_assumptions.clone(),
            recorded_at_cursor: cursor,
            due_at_cursor: req.receipt.due_at_cursor,
            status: "pending".into(),
            closure_complete: req.receipt.closure_complete,
            observed_value_micros: None,
            observed_payload_json: None,
            residual_delta_micros: None,
            invalidated_reason: None,
        };
        if let Some(flt) = filter.as_deref() {
            if !is_receipt_visible(flt, &dto) {
                return Err(LoError::Forbidden(
                    "caller lacks marking clearance for receipt target/predicate".into(),
                ));
            }
        }
        for q in &receipt_quads(&g, &ref_slug, &dto)? {
            tx.insert(q).map_err(map_tx_err)?;
        }
        let next_gen = live_gen + 1;
        let header_wm = live_wm.max(cursor);
        replace_subject_quads_in_tx(
            tx.as_mut(),
            &live_snap,
            &g,
            &crate::ledger_rdf_codec::ledger_header_iri(&ref_slug),
            ledger_header_quads(&g, &ref_slug, next_gen, bound_epoch, header_wm),
        )?;
        drop(live_snap);
        tx.commit().map_err(map_tx_err)?;
        self.invalidate_ref(inc, ds_name, &ref_slug);
        Ok(RecordReceiptResponseDto {
            ledger_generation: next_gen,
            receipt_id,
            status: "pending".into(),
        })
    }

    /// Quine–Duhem 观测对账：强制 `ref` 隔离、Oracle-Free RLS `404`、终态不可逆（`status != "pending"` 返 `409`）。
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_observation<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        rls_engine: &RowSecurityEngine,
        caller: &PrincipalMarkings,
        ref_slug: &str,
        req: &ReconcileLedgerRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<ReconcileLedgerResponseDto> {
        check_cancelled(cancel)?;
        let slug = validate_ledger_slug(ref_slug, "/ref")?;
        let receipt_id = validate_ledger_slug(&req.receipt_id, "/receipt_id")?;
        let filter = rls_engine.build_filter_for_dataset(dataset, inc, ds_name, caller)?;
        check_ref_visible(filter.as_deref(), &slug)?;
        let g = NamedNode::new(LO_LEDGER_GRAPH);
        let _gate = write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        check_cancelled(cancel)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let live_gen = read_live_ledger_gen(&live_snap, &slug);
        require_cas_ledger_gen(req.cas_ledger_generation, live_gen)?;
        let quads: Vec<Quad> = live_snap.quads_in_graph(&g, None, None, None).collect();
        let decoded = decode_ledger_state_from_quads(&quads, &slug)?;
        let not_found =
            || LoError::NotFound(format!("prediction receipt '{receipt_id}' not found"));
        let mut rcpt = decoded
            .receipts
            .get(&receipt_id)
            .cloned()
            .ok_or_else(not_found)?;
        if rcpt.target_ref != slug {
            return Err(not_found());
        }
        // 在状态/单位/游标检查之前执行 Oracle-Free RLS 判定，防两步数值/单位神谕泄露。
        if let Some(flt) = filter.as_deref() {
            if !is_receipt_visible(flt, &rcpt) {
                return Err(not_found());
            }
            if let Some(obs_term) = &req.observed_term {
                let probe = Quad {
                    g: slug
                        .strip_prefix("branch:")
                        .map(|n| NamedNode::new(lo_branch_graph_iri(n))),
                    s: Term::NamedNode(NamedNode::new(rcpt.target_subject_iri.clone())),
                    p: NamedNode::new(rcpt.expectation.predicate_iri().to_string()),
                    o: crate::ledger_rdf_codec::json_term_to_rdf_simple(obs_term),
                };
                if !flt.is_merged_quad_visible(&probe) {
                    return Err(not_found());
                }
            }
        }
        if rcpt.status != "pending" {
            return Err(lo_conflict_err(
                "receipt_already_finalized",
                format!("receipt '{receipt_id}' is already '{}'", rcpt.status),
                "/receipt_id",
            ));
        }
        if req.observed_at_cursor < rcpt.recorded_at_cursor {
            return Err(lo_bad_req(
                "/observed_at_cursor",
                "observed_before_receipt",
                format!(
                    "observed_at_cursor ({}) < recorded_at_cursor ({})",
                    req.observed_at_cursor, rcpt.recorded_at_cursor
                ),
                ">= receipt.recorded_at_cursor",
            ));
        }
        let eval = evaluate_observation_band(
            &rcpt.expectation,
            req.observed_value_micros,
            req.observed_term.as_ref(),
            req.unit_iri.as_deref(),
        )?;
        let payload_json = req
            .observed_term
            .as_ref()
            .and_then(|t| serde_json::to_string(t).ok());
        let next_gen = live_gen + 1;
        let bound_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        let (status, attr_kind, residual_note) = match eval {
            BandEvaluationResult::Matched {
                observed_value_micros,
                residual_delta_micros,
            } => {
                rcpt.status = "matched".into();
                rcpt.observed_value_micros = observed_value_micros;
                rcpt.residual_delta_micros = residual_delta_micros;
                rcpt.observed_payload_json = payload_json;
                ("matched".to_string(), None, None)
            }
            BandEvaluationResult::Deviated {
                observed_value_micros,
                residual_delta_micros,
            } => {
                let (attr, cands) = triage_quine_duhem(
                    &rcpt.dependent_assumptions,
                    rcpt.closure_complete,
                    &decoded.nogoods,
                    req.observation_anomaly,
                    rcpt.mechanism_id.as_deref(),
                    &req.candidate_mechanism_ids,
                );
                rcpt.status = "deviated".into();
                rcpt.observed_value_micros = observed_value_micros;
                rcpt.residual_delta_micros = residual_delta_micros;
                rcpt.observed_payload_json = payload_json.clone();
                let res_id = format!("res_{receipt_id}_{next_gen}");
                let note = PersistedResidualNoteDto {
                    residual_id: res_id,
                    receipt_id: receipt_id.clone(),
                    recorded_at_cursor: req.observed_at_cursor,
                    attribution_kind: attr,
                    candidate_mechanism_ids: cands,
                    observed_value_micros,
                    residual_delta_micros,
                    observed_payload_json: payload_json,
                    note: req.note.clone(),
                };
                for q in &residual_quads(&g, &slug, &note)? {
                    tx.insert(q).map_err(map_tx_err)?;
                }
                ("deviated".to_string(), Some(attr), Some(note))
            }
        };
        replace_subject_quads_in_tx(
            tx.as_mut(),
            &live_snap,
            &g,
            &ledger_item_iri(&slug, "receipt", &receipt_id),
            receipt_quads(&g, &slug, &rcpt)?,
        )?;
        let cur_wm = if slug == "canonical" {
            read_live_cursor_watermark(&live_snap).max(req.observed_at_cursor)
        } else {
            read_live_ref_header_cursor(&live_snap, &slug).max(req.observed_at_cursor)
        };
        replace_subject_quads_in_tx(
            tx.as_mut(),
            &live_snap,
            &g,
            &crate::ledger_rdf_codec::ledger_header_iri(&slug),
            ledger_header_quads(&g, &slug, next_gen, bound_epoch, cur_wm),
        )?;
        drop(live_snap);
        tx.commit().map_err(map_tx_err)?;
        self.invalidate_ref(inc, ds_name, &slug);
        Ok(ReconcileLedgerResponseDto {
            ledger_generation: next_gen,
            receipt_id,
            status,
            attribution_kind: attr_kind,
            verified_facts_mutated: false,
            active_epoch_mutated: false,
            residual_recorded: residual_note,
        })
    }
}
