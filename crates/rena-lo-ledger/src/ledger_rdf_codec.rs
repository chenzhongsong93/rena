//! `urn:rena:lo:ledger` 与 `urn:rena:lo:proposals` RDF 1.2 编码端（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `HashMap / HashSet`、线性 $O(E)$ 空间、全部 8 类账本实体按 `ref_slug`
//! 双射隔离（`urn:rena:lo:ledger:ref:{enc}:...`），全量控制谓词落于 `urn:rena:lo:sys#`。

use rena_lo_ops::{bool_lit, int_lit, str_lit};
use rena_lo_spi::{
    lo_bad_req, EpochChangeProposalDto, JsonTerm, LoError, LoResult, ObservationExpectation,
    PersistedPredictionReceiptDto, PersistedResidualNoteDto, LO_PROPOSALS_ITEM_PREFIX,
    LO_SYS_ACTIVATED_EPOCH, LO_SYS_AND_OR_EDGE, LO_SYS_APPROVER_PRINCIPAL, LO_SYS_ASSUMPTION_ATOM,
    LO_SYS_ASSUMPTION_SOURCE, LO_SYS_ATTRIBUTION_KIND, LO_SYS_BASE_EPOCH, LO_SYS_BOUND_EPOCH,
    LO_SYS_CANDIDATE_MECHANISM, LO_SYS_CAPABILITY_REQS_JSON, LO_SYS_CLOSURE_COMPLETE,
    LO_SYS_COMPETING_MECHANISM_IRI, LO_SYS_COMPETING_RESIDUAL_NOTE, LO_SYS_DEPENDS_ON_ASSUMPTION,
    LO_SYS_DESCRIPTION, LO_SYS_DUE_AT_CURSOR, LO_SYS_EPOCH_CHANGE_PROPOSAL,
    LO_SYS_EXPECTATION_SPEC_JSON, LO_SYS_FOR_RECEIPT, LO_SYS_HOLDOUT_DIGEST,
    LO_SYS_HOLDOUT_RECEIPT, LO_SYS_HOLDOUT_REPORT_JSON, LO_SYS_INVALIDATED_REASON,
    LO_SYS_LEDGER_GENERATION, LO_SYS_LEDGER_HEADER, LO_SYS_MECHANISM_RECORD, LO_SYS_MECH_ACTIVE,
    LO_SYS_MECH_VERSION, LO_SYS_NEGATES_PROP, LO_SYS_NEGATION_CLOSED, LO_SYS_NOGOOD_ASSUMPTION,
    LO_SYS_NOGOOD_SET, LO_SYS_NOTE, LO_SYS_OBSERVED_PAYLOAD_JSON, LO_SYS_OBSERVED_VALUE_MICROS,
    LO_SYS_PATCH_SHA256, LO_SYS_PREDICTION_RECEIPT, LO_SYS_PROPOSAL_STATUS, LO_SYS_PROPOSED_AT_MS,
    LO_SYS_PROPOSER_PRINCIPAL, LO_SYS_PROP_KEY, LO_SYS_REASON, LO_SYS_RECEIPT_STATUS,
    LO_SYS_REJECTION_REASON, LO_SYS_REQUIRES_ASSUMPTION, LO_SYS_REQUIRES_PROP,
    LO_SYS_RESIDUAL_DELTA_MICROS, LO_SYS_SCHEMA_PATCH_TRIG, LO_SYS_TARGET_PROP, LO_SYS_TARGET_REF,
    LO_SYS_TARGET_SUBJECT, LO_SYS_TOLERANCE_MICROS, LO_SYS_TRAIN_RESIDUAL, LO_SYS_UNDER_MECHANISM,
    LO_SYS_UNIT_IRI, LO_SYS_VERIFIED_FACT, RMETA_CURSOR, RMETA_VALID_FROM,
};
use rena_lo_verify::{AndOrDerivationEdge, AssumptionAtom, MechanismRecord, NogoodSet};
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(crate) const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub(crate) const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// 校验局部记录 ID（仅允许 `[A-Za-z0-9_.:-]` 且 `1..=128` 字节，阻断 IRI 注入）。
pub fn validate_ledger_slug(id: &str, pointer: &str) -> LoResult<String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(lo_bad_req(
            pointer,
            "invalid_ledger_id",
            format!("invalid ledger/proposal id '{trimmed}'"),
            "1..=128 ASCII characters matching [A-Za-z0-9_.:-]",
        ));
    }
    Ok(trimmed.to_string())
}

/// 对 `ref_slug` 做双射转义（`~` -> `~t`、`:` -> `~c`），确保跨 Ref IRI 空间严格不相交。
pub fn encode_ref_slug(ref_slug: &str) -> String {
    let mut out = String::with_capacity(ref_slug.len() + 4);
    for ch in ref_slug.chars() {
        match ch {
            '~' => out.push_str("~t"),
            ':' => out.push_str("~c"),
            c => out.push(c),
        }
    }
    out
}

pub fn ledger_ref_prefix(ref_slug: &str) -> String {
    format!("urn:rena:lo:ledger:ref:{}:", encode_ref_slug(ref_slug))
}

pub fn ledger_header_iri(ref_slug: &str) -> String {
    format!("{}header", ledger_ref_prefix(ref_slug))
}

pub fn ledger_item_prefix(ref_slug: &str, kind: &str) -> String {
    format!("{}{kind}:", ledger_ref_prefix(ref_slug))
}

pub fn ledger_item_iri(ref_slug: &str, kind: &str, id: &str) -> String {
    format!("{}{kind}:{id}", ledger_ref_prefix(ref_slug))
}

/// 使用完整 64 字符 SHA-256 摘要，消除 64-bit 截断碰撞丢事实风险。
pub fn short_fact_slug(fact: &str) -> String {
    format!("{:x}", Sha256::digest(fact.as_bytes()))
}

pub(crate) fn i128_lit(v: i128) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn q(g: &NamedNode, s: &Term, p: &str, o: Term) -> Quad {
    Quad {
        g: Some(g.clone()),
        s: s.clone(),
        p: NamedNode::new(p),
        o,
    }
}

pub(crate) fn json_term_to_rdf_simple(jt: &JsonTerm) -> Term {
    match jt {
        JsonTerm::Iri { value } => Term::NamedNode(NamedNode::new(value.clone())),
        JsonTerm::Bnode { id } => Term::BlankNode(id.clone()),
        JsonTerm::Literal {
            lexical,
            datatype,
            lang,
            dir,
        } => Term::Literal(Literal {
            lexical: lexical.clone(),
            datatype: datatype.as_ref().map(|dt| NamedNode::new(dt.clone())),
            lang: lang.clone(),
            dir: dir.as_deref().and_then(|d| match d {
                "ltr" => Some(BaseDir::Ltr),
                "rtl" => Some(BaseDir::Rtl),
                _ => None,
            }),
        }),
        JsonTerm::Triple { triple_term } => {
            let s = json_term_to_rdf_simple(&triple_term.s);
            let p = NamedNode::new(triple_term.p.clone());
            let o = json_term_to_rdf_simple(&triple_term.o);
            Term::Triple(Arc::new(TripleTerm::new(s, p, o)))
        }
    }
}

pub fn ledger_header_quads(
    g: &NamedNode,
    ref_slug: &str,
    ledger_generation: u64,
    bound_epoch: u64,
    cursor: u64,
) -> Vec<Quad> {
    let s = Term::NamedNode(NamedNode::new(ledger_header_iri(ref_slug)));
    vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_LEDGER_HEADER)),
        ),
        q(g, &s, LO_SYS_LEDGER_GENERATION, int_lit(ledger_generation)),
        q(g, &s, LO_SYS_BOUND_EPOCH, int_lit(bound_epoch)),
        q(g, &s, RMETA_CURSOR, int_lit(cursor)),
    ]
}

pub fn verified_fact_quads(g: &NamedNode, ref_slug: &str, fact: &str, cursor: u64) -> Vec<Quad> {
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(
        ref_slug,
        "fact",
        &short_fact_slug(fact),
    )));
    vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_VERIFIED_FACT)),
        ),
        q(g, &s, LO_SYS_PROP_KEY, str_lit(fact)),
        q(g, &s, RMETA_CURSOR, int_lit(cursor)),
    ]
}

pub fn mechanism_quads(
    g: &NamedNode,
    ref_slug: &str,
    rec: &MechanismRecord,
) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&rec.mechanism_id, "/mechanism/mechanism_id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "mech", &slug)));
    Ok(vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_MECHANISM_RECORD)),
        ),
        q(g, &s, LO_SYS_MECH_VERSION, str_lit(&rec.version)),
        q(g, &s, RMETA_VALID_FROM, int_lit(rec.valid_from_cursor)),
        q(g, &s, LO_SYS_MECH_ACTIVE, bool_lit(rec.active)),
        q(g, &s, LO_SYS_DESCRIPTION, str_lit(&rec.description)),
    ])
}

pub fn assumption_quads(
    g: &NamedNode,
    ref_slug: &str,
    atom: &AssumptionAtom,
) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&atom.id, "/assumption/id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "assump", &slug)));
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_ASSUMPTION_ATOM)),
        ),
        q(g, &s, LO_SYS_ASSUMPTION_SOURCE, str_lit(&atom.source)),
        q(g, &s, RMETA_CURSOR, int_lit(atom.created_at_cursor)),
    ];
    if let Some(mid) = &atom.mechanism_id {
        let ms = validate_ledger_slug(mid, "/assumption/mechanism_id")?;
        let mech = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "mech", &ms)));
        out.push(q(g, &s, LO_SYS_UNDER_MECHANISM, mech));
    }
    Ok(out)
}

pub fn edge_quads(
    g: &NamedNode,
    ref_slug: &str,
    edge: &AndOrDerivationEdge,
) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&edge.edge_id, "/edge/edge_id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "edge", &slug)));
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_AND_OR_EDGE)),
        ),
        q(g, &s, LO_SYS_TARGET_PROP, str_lit(&edge.target_prop)),
        q(
            g,
            &s,
            LO_SYS_NEGATION_CLOSED,
            bool_lit(edge.negation_closed),
        ),
    ];
    if let Some(mid) = &edge.mechanism_id {
        let ms = validate_ledger_slug(mid, "/edge/mechanism_id")?;
        let mech = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "mech", &ms)));
        out.push(q(g, &s, LO_SYS_UNDER_MECHANISM, mech));
    }
    for rp in &edge.required_props {
        out.push(q(g, &s, LO_SYS_REQUIRES_PROP, str_lit(rp)));
    }
    for ra in &edge.required_assumptions {
        let a_slug = validate_ledger_slug(ra, "/edge/required_assumptions")?;
        let a_term = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "assump", &a_slug)));
        out.push(q(g, &s, LO_SYS_REQUIRES_ASSUMPTION, a_term));
    }
    for np in &edge.negated_props {
        out.push(q(g, &s, LO_SYS_NEGATES_PROP, str_lit(np)));
    }
    Ok(out)
}

pub fn nogood_quads(g: &NamedNode, ref_slug: &str, ng: &NogoodSet) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&ng.id, "/nogood/id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "nogood", &slug)));
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_NOGOOD_SET)),
        ),
        q(g, &s, LO_SYS_REASON, str_lit(&ng.reason)),
    ];
    for a in &ng.assumptions {
        let a_slug = validate_ledger_slug(a, "/nogood/assumptions")?;
        let a_term = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "assump", &a_slug)));
        out.push(q(g, &s, LO_SYS_NOGOOD_ASSUMPTION, a_term));
    }
    Ok(out)
}

/// 编码预测回执为原生 RDF 1.2 `rdf:reifies <<( target_subject predicate expected )>>` 四元组集。
pub fn receipt_quads(
    g: &NamedNode,
    ref_slug: &str,
    rcpt: &PersistedPredictionReceiptDto,
) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&rcpt.receipt_id, "/receipt/receipt_id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "receipt", &slug)));
    let exp_json = serde_json::to_string(&rcpt.expectation)
        .map_err(|e| LoError::Internal(format!("serialize expectation failed: {e}")))?;
    let subj_term = Term::NamedNode(NamedNode::new(rcpt.target_subject_iri.clone()));
    let pred_nn = NamedNode::new(rcpt.expectation.predicate_iri().to_string());
    let obj_term = match &rcpt.expectation {
        ObservationExpectation::ExactTerm { expected, .. } => json_term_to_rdf_simple(expected),
        ObservationExpectation::NumericBandMicros { target_micros, .. } => i128_lit(*target_micros),
    };
    let reified_tt = Term::Triple(Arc::new(TripleTerm::new(
        subj_term.clone(),
        pred_nn,
        obj_term,
    )));
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_PREDICTION_RECEIPT)),
        ),
        q(g, &s, RDF_REIFIES, reified_tt),
        q(g, &s, LO_SYS_TARGET_REF, str_lit(&rcpt.target_ref)),
        q(g, &s, LO_SYS_TARGET_SUBJECT, subj_term),
        q(g, &s, LO_SYS_EXPECTATION_SPEC_JSON, str_lit(&exp_json)),
        q(g, &s, RMETA_CURSOR, int_lit(rcpt.recorded_at_cursor)),
        q(g, &s, LO_SYS_DUE_AT_CURSOR, int_lit(rcpt.due_at_cursor)),
        q(g, &s, LO_SYS_RECEIPT_STATUS, str_lit(&rcpt.status)),
    ];
    if let ObservationExpectation::NumericBandMicros {
        tolerance_micros,
        unit_iri,
        ..
    } = &rcpt.expectation
    {
        out.push(q(
            g,
            &s,
            LO_SYS_TOLERANCE_MICROS,
            i128_lit(*tolerance_micros),
        ));
        let u_term = Term::NamedNode(NamedNode::new(unit_iri.clone()));
        out.push(q(g, &s, LO_SYS_UNIT_IRI, u_term));
    }
    if let Some(mid) = &rcpt.mechanism_id {
        let ms = validate_ledger_slug(mid, "/receipt/mechanism_id")?;
        let m_term = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "mech", &ms)));
        out.push(q(g, &s, LO_SYS_UNDER_MECHANISM, m_term));
    }
    for a in &rcpt.dependent_assumptions {
        let a_slug = validate_ledger_slug(a, "/receipt/dependent_assumptions")?;
        let a_term = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "assump", &a_slug)));
        out.push(q(g, &s, LO_SYS_DEPENDS_ON_ASSUMPTION, a_term));
    }
    if let Some(cc) = rcpt.closure_complete {
        out.push(q(g, &s, LO_SYS_CLOSURE_COMPLETE, bool_lit(cc)));
    }
    if let Some(ov) = rcpt.observed_value_micros {
        out.push(q(g, &s, LO_SYS_OBSERVED_VALUE_MICROS, i128_lit(ov)));
    }
    if let Some(op) = &rcpt.observed_payload_json {
        out.push(q(g, &s, LO_SYS_OBSERVED_PAYLOAD_JSON, str_lit(op)));
    }
    if let Some(rd) = rcpt.residual_delta_micros {
        out.push(q(g, &s, LO_SYS_RESIDUAL_DELTA_MICROS, i128_lit(rd)));
    }
    if let Some(ir) = &rcpt.invalidated_reason {
        out.push(q(g, &s, LO_SYS_INVALIDATED_REASON, str_lit(ir)));
    }
    Ok(out)
}

pub fn residual_quads(
    g: &NamedNode,
    ref_slug: &str,
    note: &PersistedResidualNoteDto,
) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&note.residual_id, "/residual/residual_id")?;
    let r_slug = validate_ledger_slug(&note.receipt_id, "/residual/receipt_id")?;
    let s = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "residual", &slug)));
    let rcpt = Term::NamedNode(NamedNode::new(ledger_item_iri(
        ref_slug, "receipt", &r_slug,
    )));
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_COMPETING_RESIDUAL_NOTE)),
        ),
        q(g, &s, LO_SYS_FOR_RECEIPT, rcpt),
        q(g, &s, RMETA_CURSOR, int_lit(note.recorded_at_cursor)),
        q(
            g,
            &s,
            LO_SYS_ATTRIBUTION_KIND,
            str_lit(note.attribution_kind.as_str()),
        ),
        q(g, &s, LO_SYS_NOTE, str_lit(&note.note)),
    ];
    for mid in &note.candidate_mechanism_ids {
        let ms = validate_ledger_slug(mid, "/residual/candidate_mechanism_ids")?;
        let m_term = Term::NamedNode(NamedNode::new(ledger_item_iri(ref_slug, "mech", &ms)));
        out.push(q(g, &s, LO_SYS_CANDIDATE_MECHANISM, m_term));
    }
    if let Some(ov) = note.observed_value_micros {
        out.push(q(g, &s, LO_SYS_OBSERVED_VALUE_MICROS, i128_lit(ov)));
    }
    if let Some(rd) = note.residual_delta_micros {
        out.push(q(g, &s, LO_SYS_RESIDUAL_DELTA_MICROS, i128_lit(rd)));
    }
    if let Some(op) = &note.observed_payload_json {
        out.push(q(g, &s, LO_SYS_OBSERVED_PAYLOAD_JSON, str_lit(op)));
    }
    Ok(out)
}

pub fn proposal_quads(g: &NamedNode, prop: &EpochChangeProposalDto) -> LoResult<Vec<Quad>> {
    let slug = validate_ledger_slug(&prop.proposal_id, "/proposal_id")?;
    let s = Term::NamedNode(NamedNode::new(format!("{LO_PROPOSALS_ITEM_PREFIX}{slug}")));
    let caps_json = serde_json::to_string(&prop.capability_reqs)
        .map_err(|e| LoError::Internal(format!("serialize capability_reqs failed: {e}")))?;
    let mut out = vec![
        q(
            g,
            &s,
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(LO_SYS_EPOCH_CHANGE_PROPOSAL)),
        ),
        q(g, &s, LO_SYS_PROPOSAL_STATUS, str_lit(prop.status.as_str())),
        q(g, &s, LO_SYS_BASE_EPOCH, int_lit(prop.base_epoch)),
        q(g, &s, RMETA_VALID_FROM, int_lit(prop.valid_from_cursor)),
        q(
            g,
            &s,
            LO_SYS_SCHEMA_PATCH_TRIG,
            str_lit(&prop.schema_delta_trig),
        ),
        q(g, &s, LO_SYS_PATCH_SHA256, str_lit(&prop.patch_sha256)),
        q(g, &s, LO_SYS_CAPABILITY_REQS_JSON, str_lit(&caps_json)),
        q(g, &s, LO_SYS_PROPOSER_PRINCIPAL, str_lit(&prop.proposed_by)),
        q(g, &s, LO_SYS_PROPOSED_AT_MS, int_lit(prop.proposed_at_ms)),
    ];
    for tr in &prop.train_residual_ids {
        out.push(q(g, &s, LO_SYS_TRAIN_RESIDUAL, str_lit(tr)));
    }
    for hr in &prop.holdout_receipt_ids {
        out.push(q(g, &s, LO_SYS_HOLDOUT_RECEIPT, str_lit(hr)));
    }
    for cm in &prop.competing_mechanism_iris {
        out.push(q(g, &s, LO_SYS_COMPETING_MECHANISM_IRI, str_lit(cm)));
    }
    if let Some(rep) = &prop.holdout_report {
        let rep_json = serde_json::to_string(rep)
            .map_err(|e| LoError::Internal(format!("serialize holdout_report failed: {e}")))?;
        out.push(q(g, &s, LO_SYS_HOLDOUT_REPORT_JSON, str_lit(&rep_json)));
    }
    if let Some(hd) = &prop.holdout_evidence_digest {
        out.push(q(g, &s, LO_SYS_HOLDOUT_DIGEST, str_lit(hd)));
    }
    if let Some(ab) = &prop.approved_by {
        out.push(q(g, &s, LO_SYS_APPROVER_PRINCIPAL, str_lit(ab)));
    }
    if let Some(ae) = prop.activated_epoch {
        out.push(q(g, &s, LO_SYS_ACTIVATED_EPOCH, int_lit(ae)));
    }
    if let Some(rr) = &prop.rejection_reason {
        out.push(q(g, &s, LO_SYS_REJECTION_REASON, str_lit(rr)));
    }
    Ok(out)
}
