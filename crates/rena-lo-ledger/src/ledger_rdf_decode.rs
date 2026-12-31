//! `urn:rena:lo:ledger` 与 `urn:rena:lo:proposals` Fail-Closed RDF 1.2 解码（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`、按 `ref_slug` 命名空间严格隔离、必填谓词缺失即报 `Storage`。

use crate::ledger_rdf_codec::{ledger_header_iri, ledger_item_prefix, ledger_ref_prefix};
use rena_lo_ops::{parse_bool_term, parse_str_term, parse_u64_term};
use rena_lo_spi::{
    AuthorityMode, EpochChangeProposalDto, EpochProposalStatus, HoldoutValidationReportDto,
    LoError, LoResult, ObservationExpectation, PersistedPredictionReceiptDto,
    PersistedResidualNoteDto, ProposalCapabilityReqDto, ResidualAttributionKind,
    LO_PROPOSALS_ITEM_PREFIX, LO_SYS_ACTIVATED_EPOCH, LO_SYS_APPROVER_PRINCIPAL,
    LO_SYS_ASSUMPTION_SOURCE, LO_SYS_ATTRIBUTION_KIND, LO_SYS_BASE_EPOCH, LO_SYS_BOUND_EPOCH,
    LO_SYS_CANDIDATE_MECHANISM, LO_SYS_CAPABILITY_REQS_JSON, LO_SYS_CLOSURE_COMPLETE,
    LO_SYS_COMPETING_MECHANISM_IRI, LO_SYS_DEPENDS_ON_ASSUMPTION, LO_SYS_DESCRIPTION,
    LO_SYS_DUE_AT_CURSOR, LO_SYS_EXPECTATION_SPEC_JSON, LO_SYS_FOR_RECEIPT, LO_SYS_HOLDOUT_DIGEST,
    LO_SYS_HOLDOUT_RECEIPT, LO_SYS_HOLDOUT_REPORT_JSON, LO_SYS_INVALIDATED_REASON,
    LO_SYS_LEDGER_GENERATION, LO_SYS_MECH_ACTIVE, LO_SYS_MECH_VERSION, LO_SYS_NEGATES_PROP,
    LO_SYS_NEGATION_CLOSED, LO_SYS_NOGOOD_ASSUMPTION, LO_SYS_NOTE, LO_SYS_OBSERVED_PAYLOAD_JSON,
    LO_SYS_OBSERVED_VALUE_MICROS, LO_SYS_PATCH_SHA256, LO_SYS_PROPOSAL_STATUS,
    LO_SYS_PROPOSED_AT_MS, LO_SYS_PROPOSER_PRINCIPAL, LO_SYS_PROP_KEY, LO_SYS_REASON,
    LO_SYS_RECEIPT_STATUS, LO_SYS_REJECTION_REASON, LO_SYS_REQUIRES_ASSUMPTION,
    LO_SYS_REQUIRES_PROP, LO_SYS_RESIDUAL_DELTA_MICROS, LO_SYS_SCHEMA_PATCH_TRIG,
    LO_SYS_TARGET_PROP, LO_SYS_TARGET_REF, LO_SYS_TARGET_SUBJECT, LO_SYS_TRAIN_RESIDUAL,
    LO_SYS_UNDER_MECHANISM, RMETA_CURSOR, RMETA_VALID_FROM,
};
use rena_lo_verify::{
    AndOrDerivationEdge, AssumptionAtom, CompetingResidualNote, LedgerSnapshotRef, MechanismRecord,
    NogoodSet, PredictionReceipt, ReceiptStatus, SparseEnsembleLedger,
};
use rena_rdf::term::{Quad, Term};
use std::collections::{BTreeMap, BTreeSet};

/// 账本解码中间态（严格绑定单一 `ref_slug`）。
#[derive(Debug, Clone, Default)]
pub struct DecodedLedgerState {
    pub ledger_generation: u64,
    pub bound_epoch: u64,
    pub cursor: u64,
    pub verified_facts: BTreeSet<String>,
    pub mechanisms: BTreeMap<String, MechanismRecord>,
    pub assumptions: BTreeMap<String, AssumptionAtom>,
    pub edges: Vec<AndOrDerivationEdge>,
    pub nogoods: BTreeMap<String, NogoodSet>,
    pub receipts: BTreeMap<String, PersistedPredictionReceiptDto>,
    pub residuals: BTreeMap<String, PersistedResidualNoteDto>,
}

fn parse_i128_term(t: &Term) -> Option<i128> {
    match t {
        Term::Literal(l) => l.lexical.trim().parse::<i128>().ok(),
        _ => None,
    }
}

fn strip_prefix_opt(iri: &str, prefix: &str) -> Option<String> {
    iri.strip_prefix(prefix).map(ToString::to_string)
}

fn group_by_subject(quads: &[Quad]) -> BTreeMap<String, Vec<&Quad>> {
    let mut map: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
    for q in quads {
        if let Term::NamedNode(sn) = &q.s {
            map.entry(sn.0.clone()).or_default().push(q);
        }
    }
    map
}

fn first_str(qs: &[&Quad], pred: &str) -> Option<String> {
    qs.iter()
        .find(|q| q.p.0 == pred)
        .and_then(|q| parse_str_term(&q.o))
}

fn first_u64(qs: &[&Quad], pred: &str) -> Option<u64> {
    qs.iter()
        .find(|q| q.p.0 == pred)
        .and_then(|q| parse_u64_term(&q.o))
}

fn opt_i128(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<Option<i128>> {
    match qs.iter().find(|q| q.p.0 == pred) {
        None => Ok(None),
        Some(q) => parse_i128_term(&q.o)
            .map(Some)
            .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: invalid {pred}"))),
    }
}

fn opt_bool(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<Option<bool>> {
    match qs.iter().find(|q| q.p.0 == pred) {
        None => Ok(None),
        Some(q) => parse_bool_term(&q.o)
            .map(Some)
            .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: invalid {pred}"))),
    }
}

fn first_bool(qs: &[&Quad], pred: &str) -> Option<bool> {
    qs.iter()
        .find(|q| q.p.0 == pred)
        .and_then(|q| parse_bool_term(&q.o))
}

fn first_iri(qs: &[&Quad], pred: &str) -> Option<String> {
    qs.iter().find(|q| q.p.0 == pred).and_then(|q| match &q.o {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    })
}

fn req_str(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<String> {
    first_str(qs, pred)
        .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: missing/invalid {pred}")))
}

fn req_u64(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<u64> {
    first_u64(qs, pred)
        .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: missing/invalid {pred}")))
}

fn req_bool(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<bool> {
    first_bool(qs, pred)
        .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: missing/invalid {pred}")))
}

fn req_iri(qs: &[&Quad], pred: &str, ctx: &str) -> LoResult<String> {
    first_iri(qs, pred)
        .ok_or_else(|| LoError::Storage(format!("corrupted {ctx}: missing/invalid {pred}")))
}

fn collect_stripped_iris(qs: &[&Quad], pred: &str, prefix: &str) -> Vec<String> {
    qs.iter()
        .filter(|q| q.p.0 == pred)
        .filter_map(|q| match &q.o {
            Term::NamedNode(n) => strip_prefix_opt(&n.0, prefix),
            _ => None,
        })
        .collect()
}

/// 从 `urn:rena:lo:ledger` 四元组全集按 `ref_slug` 确定性且 Fail-Closed 重建账本状态。
pub fn decode_ledger_state_from_quads(
    quads: &[Quad],
    ref_slug: &str,
) -> LoResult<DecodedLedgerState> {
    let mut state = DecodedLedgerState::default();
    let ref_pfx = ledger_ref_prefix(ref_slug);
    let header_iri = ledger_header_iri(ref_slug);
    let fact_pfx = ledger_item_prefix(ref_slug, "fact");
    let mech_pfx = ledger_item_prefix(ref_slug, "mech");
    let assump_pfx = ledger_item_prefix(ref_slug, "assump");
    let edge_pfx = ledger_item_prefix(ref_slug, "edge");
    let nogood_pfx = ledger_item_prefix(ref_slug, "nogood");
    let rcpt_pfx = ledger_item_prefix(ref_slug, "receipt");
    let res_pfx = ledger_item_prefix(ref_slug, "residual");

    for (subj, qs) in group_by_subject(quads) {
        if !subj.starts_with(&ref_pfx) {
            continue;
        }
        if subj == header_iri {
            let ctx = format!("ledger header '{ref_slug}'");
            state.ledger_generation = req_u64(&qs, LO_SYS_LEDGER_GENERATION, &ctx)?;
            state.bound_epoch = req_u64(&qs, LO_SYS_BOUND_EPOCH, &ctx)?;
            state.cursor = req_u64(&qs, RMETA_CURSOR, &ctx)?;
        } else if subj.starts_with(&fact_pfx) {
            let pk = req_str(&qs, LO_SYS_PROP_KEY, &format!("verified fact '{subj}'"))?;
            state.verified_facts.insert(pk);
        } else if let Some(mid) = strip_prefix_opt(&subj, &mech_pfx) {
            let ctx = format!("mechanism '{mid}'");
            state.mechanisms.insert(
                mid.clone(),
                MechanismRecord {
                    mechanism_id: mid,
                    version: req_str(&qs, LO_SYS_MECH_VERSION, &ctx)?,
                    valid_from_cursor: req_u64(&qs, RMETA_VALID_FROM, &ctx)?,
                    description: first_str(&qs, LO_SYS_DESCRIPTION).unwrap_or_default(),
                    active: req_bool(&qs, LO_SYS_MECH_ACTIVE, &ctx)?,
                },
            );
        } else if let Some(aid) = strip_prefix_opt(&subj, &assump_pfx) {
            let ctx = format!("assumption '{aid}'");
            let mech_id = first_iri(&qs, LO_SYS_UNDER_MECHANISM)
                .and_then(|u| strip_prefix_opt(&u, &mech_pfx));
            state.assumptions.insert(
                aid.clone(),
                AssumptionAtom {
                    id: aid,
                    source: req_str(&qs, LO_SYS_ASSUMPTION_SOURCE, &ctx)?,
                    mechanism_id: mech_id,
                    created_at_cursor: req_u64(&qs, RMETA_CURSOR, &ctx)?,
                },
            );
        } else if let Some(eid) = strip_prefix_opt(&subj, &edge_pfx) {
            let ctx = format!("edge '{eid}'");
            let req_assumps: BTreeSet<String> =
                collect_stripped_iris(&qs, LO_SYS_REQUIRES_ASSUMPTION, &assump_pfx)
                    .into_iter()
                    .collect();
            let req_props: Vec<String> = qs
                .iter()
                .filter(|q| q.p.0 == LO_SYS_REQUIRES_PROP)
                .filter_map(|q| parse_str_term(&q.o))
                .collect();
            let neg_props: Vec<String> = qs
                .iter()
                .filter(|q| q.p.0 == LO_SYS_NEGATES_PROP)
                .filter_map(|q| parse_str_term(&q.o))
                .collect();
            state.edges.push(AndOrDerivationEdge {
                edge_id: eid,
                target_prop: req_str(&qs, LO_SYS_TARGET_PROP, &ctx)?,
                mechanism_id: first_iri(&qs, LO_SYS_UNDER_MECHANISM)
                    .and_then(|u| strip_prefix_opt(&u, &mech_pfx)),
                required_props: req_props,
                required_assumptions: req_assumps,
                negated_props: neg_props,
                negation_closed: req_bool(&qs, LO_SYS_NEGATION_CLOSED, &ctx)?,
            });
        } else if let Some(nid) = strip_prefix_opt(&subj, &nogood_pfx) {
            let assumps: BTreeSet<String> =
                collect_stripped_iris(&qs, LO_SYS_NOGOOD_ASSUMPTION, &assump_pfx)
                    .into_iter()
                    .collect();
            state.nogoods.insert(
                nid.clone(),
                NogoodSet {
                    id: nid,
                    assumptions: assumps,
                    reason: first_str(&qs, LO_SYS_REASON).unwrap_or_default(),
                },
            );
        } else if let Some(rid) = strip_prefix_opt(&subj, &rcpt_pfx) {
            let ctx = format!("receipt '{rid}'");
            let target_ref = req_str(&qs, LO_SYS_TARGET_REF, &ctx)?;
            if target_ref != ref_slug {
                return Err(LoError::Storage(format!(
                    "corrupted receipt '{rid}': target_ref '{target_ref}' != '{ref_slug}'"
                )));
            }
            let exp_raw = req_str(&qs, LO_SYS_EXPECTATION_SPEC_JSON, &ctx)?;
            let expectation: ObservationExpectation = serde_json::from_str(&exp_raw)
                .map_err(|e| LoError::Storage(format!("corrupted {ctx}: {e}")))?;
            let status = req_str(&qs, LO_SYS_RECEIPT_STATUS, &ctx)?;
            if !matches!(
                status.as_str(),
                "pending" | "matched" | "deviated" | "invalidated"
            ) {
                return Err(LoError::Storage(format!(
                    "corrupted {ctx}: unknown status '{status}'"
                )));
            }
            let dep_assumps = collect_stripped_iris(&qs, LO_SYS_DEPENDS_ON_ASSUMPTION, &assump_pfx);
            state.receipts.insert(
                rid.clone(),
                PersistedPredictionReceiptDto {
                    receipt_id: rid,
                    target_ref,
                    target_subject_iri: req_iri(&qs, LO_SYS_TARGET_SUBJECT, &ctx)?,
                    mechanism_id: first_iri(&qs, LO_SYS_UNDER_MECHANISM)
                        .and_then(|u| strip_prefix_opt(&u, &mech_pfx)),
                    expectation,
                    dependent_assumptions: dep_assumps,
                    recorded_at_cursor: req_u64(&qs, RMETA_CURSOR, &ctx)?,
                    due_at_cursor: req_u64(&qs, LO_SYS_DUE_AT_CURSOR, &ctx)?,
                    status,
                    closure_complete: opt_bool(&qs, LO_SYS_CLOSURE_COMPLETE, &ctx)?,
                    observed_value_micros: opt_i128(&qs, LO_SYS_OBSERVED_VALUE_MICROS, &ctx)?,
                    observed_payload_json: first_str(&qs, LO_SYS_OBSERVED_PAYLOAD_JSON),
                    residual_delta_micros: opt_i128(&qs, LO_SYS_RESIDUAL_DELTA_MICROS, &ctx)?,
                    invalidated_reason: first_str(&qs, LO_SYS_INVALIDATED_REASON),
                },
            );
        } else if let Some(res_id) = strip_prefix_opt(&subj, &res_pfx) {
            let ctx = format!("residual '{res_id}'");
            let rcpt_iri = req_iri(&qs, LO_SYS_FOR_RECEIPT, &ctx)?;
            let receipt_id = strip_prefix_opt(&rcpt_iri, &rcpt_pfx).ok_or_else(|| {
                LoError::Storage(format!(
                    "corrupted {ctx}: invalid forReceipt '{rcpt_iri}' for ref '{ref_slug}'"
                ))
            })?;
            let attr_raw = req_str(&qs, LO_SYS_ATTRIBUTION_KIND, &ctx)?;
            let attribution_kind =
                ResidualAttributionKind::parse_str(&attr_raw).ok_or_else(|| {
                    LoError::Storage(format!(
                        "corrupted {ctx}: unknown attributionKind '{attr_raw}'"
                    ))
                })?;
            let candidate_mechanism_ids =
                collect_stripped_iris(&qs, LO_SYS_CANDIDATE_MECHANISM, &mech_pfx);
            state.residuals.insert(
                res_id.clone(),
                PersistedResidualNoteDto {
                    residual_id: res_id,
                    receipt_id,
                    recorded_at_cursor: req_u64(&qs, RMETA_CURSOR, &ctx)?,
                    attribution_kind,
                    candidate_mechanism_ids,
                    observed_value_micros: opt_i128(&qs, LO_SYS_OBSERVED_VALUE_MICROS, &ctx)?,
                    residual_delta_micros: opt_i128(&qs, LO_SYS_RESIDUAL_DELTA_MICROS, &ctx)?,
                    observed_payload_json: first_str(&qs, LO_SYS_OBSERVED_PAYLOAD_JSON),
                    note: first_str(&qs, LO_SYS_NOTE).unwrap_or_default(),
                },
            );
        }
    }
    Ok(state)
}

/// 从 `urn:rena:lo:proposals` 四元组全集确定性且 Fail-Closed 重建提案表。
pub fn decode_proposals_from_quads(
    quads: &[Quad],
) -> LoResult<BTreeMap<String, EpochChangeProposalDto>> {
    let mut out = BTreeMap::new();
    for (subj, qs) in group_by_subject(quads) {
        let Some(proposal_id) = strip_prefix_opt(&subj, LO_PROPOSALS_ITEM_PREFIX) else {
            continue;
        };
        let ctx = format!("proposal '{proposal_id}'");
        let status_raw = req_str(&qs, LO_SYS_PROPOSAL_STATUS, &ctx)?;
        let status = EpochProposalStatus::parse_str(&status_raw).ok_or_else(|| {
            LoError::Storage(format!("corrupted {ctx}: unknown status '{status_raw}'"))
        })?;
        let capability_reqs: Vec<ProposalCapabilityReqDto> =
            match first_str(&qs, LO_SYS_CAPABILITY_REQS_JSON) {
                Some(raw) => serde_json::from_str(&raw)
                    .map_err(|e| LoError::Storage(format!("corrupted {ctx} caps: {e}")))?,
                None => Vec::new(),
            };
        let holdout_report: Option<HoldoutValidationReportDto> =
            match first_str(&qs, LO_SYS_HOLDOUT_REPORT_JSON) {
                Some(raw) => Some(
                    serde_json::from_str(&raw)
                        .map_err(|e| LoError::Storage(format!("corrupted {ctx} report: {e}")))?,
                ),
                None => None,
            };
        let collect_str = |pred: &str| -> Vec<String> {
            qs.iter()
                .filter(|q| q.p.0 == pred)
                .filter_map(|q| parse_str_term(&q.o))
                .collect()
        };
        out.insert(
            proposal_id.clone(),
            EpochChangeProposalDto {
                proposal_id,
                base_epoch: req_u64(&qs, LO_SYS_BASE_EPOCH, &ctx)?,
                status,
                valid_from_cursor: req_u64(&qs, RMETA_VALID_FROM, &ctx)?,
                train_residual_ids: collect_str(LO_SYS_TRAIN_RESIDUAL),
                holdout_receipt_ids: collect_str(LO_SYS_HOLDOUT_RECEIPT),
                competing_mechanism_iris: collect_str(LO_SYS_COMPETING_MECHANISM_IRI),
                schema_delta_trig: req_str(&qs, LO_SYS_SCHEMA_PATCH_TRIG, &ctx)?,
                patch_sha256: req_str(&qs, LO_SYS_PATCH_SHA256, &ctx)?,
                holdout_report,
                holdout_evidence_digest: first_str(&qs, LO_SYS_HOLDOUT_DIGEST),
                capability_reqs,
                proposed_by: req_str(&qs, LO_SYS_PROPOSER_PRINCIPAL, &ctx)?,
                approved_by: first_str(&qs, LO_SYS_APPROVER_PRINCIPAL),
                activated_epoch: first_u64(&qs, LO_SYS_ACTIVATED_EPOCH),
                rejection_reason: first_str(&qs, LO_SYS_REJECTION_REASON),
                proposed_at_ms: req_u64(&qs, LO_SYS_PROPOSED_AT_MS, &ctx)?,
            },
        );
    }
    Ok(out)
}

/// 将解码后的账本记录回填至内存态 `SparseEnsembleLedger`（出错直接 Fail-Closed，不再吞错）。
pub fn build_verify_ledger(
    decoded: &DecodedLedgerState,
    ref_slug: &str,
    authority_mode: AuthorityMode,
) -> LoResult<SparseEnsembleLedger> {
    let mut ledger = SparseEnsembleLedger::new(LedgerSnapshotRef {
        ref_id: ref_slug.to_string(),
        graph_generations: BTreeMap::new(),
        schema_epoch: decoded.bound_epoch,
        cursor: decoded.cursor,
        authority_mode,
    });
    for f in &decoded.verified_facts {
        ledger.add_verified_fact(f.clone());
    }
    for m in decoded.mechanisms.values() {
        ledger
            .register_mechanism(m.clone())
            .map_err(|e| LoError::Storage(format!("restore mechanism failed: {e}")))?;
    }
    for a in decoded.assumptions.values() {
        ledger
            .register_assumption(a.clone())
            .map_err(|e| LoError::Storage(format!("restore assumption failed: {e}")))?;
    }
    for e in &decoded.edges {
        ledger
            .add_support_edge(e.clone())
            .map_err(|err| LoError::Storage(format!("restore edge failed: {err}")))?;
    }
    for n in decoded.nogoods.values() {
        ledger
            .add_nogood(n.clone())
            .map_err(|e| LoError::Storage(format!("restore nogood failed: {e}")))?;
    }
    for r in decoded.receipts.values() {
        let mut expected = BTreeMap::new();
        match &r.expectation {
            ObservationExpectation::ExactTerm { expected: jt, .. } => {
                expected.insert(
                    "term".into(),
                    serde_json::to_value(jt)
                        .map_err(|e| LoError::Storage(format!("serialize receipt term: {e}")))?,
                );
            }
            ObservationExpectation::NumericBandMicros {
                target_micros,
                tolerance_micros,
                unit_iri,
                ..
            } => {
                expected.insert(
                    "target_micros".into(),
                    serde_json::json!(target_micros.to_string()),
                );
                expected.insert(
                    "tolerance_micros".into(),
                    serde_json::json!(tolerance_micros.to_string()),
                );
                expected.insert("unit_iri".into(), serde_json::json!(unit_iri));
            }
        }
        let status = match r.status.as_str() {
            "matched" => ReceiptStatus::Matched,
            "deviated" => ReceiptStatus::Deviated {
                observed: BTreeMap::new(),
            },
            "invalidated" => ReceiptStatus::Invalidated {
                reason: r.invalidated_reason.clone().unwrap_or_default(),
            },
            _ => ReceiptStatus::Pending,
        };
        ledger.restore_prediction_receipt(PredictionReceipt {
            receipt_id: r.receipt_id.clone(),
            target_prop: r.expectation.predicate_iri().to_string(),
            mechanism_id: r.mechanism_id.clone(),
            expected_observation: expected,
            dependent_assumptions: r.dependent_assumptions.iter().cloned().collect(),
            recorded_at_cursor: r.recorded_at_cursor,
            status,
        });
    }
    for res in decoded.residuals.values() {
        ledger.restore_competing_residual(CompetingResidualNote {
            receipt_id: res.receipt_id.clone(),
            recorded_at_cursor: res.recorded_at_cursor,
            candidate_mechanism_ids: res.candidate_mechanism_ids.clone(),
            note: res.note.clone(),
        });
    }
    Ok(ledger)
}
