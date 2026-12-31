//! Pure RDF 1.1 `:proposals` ledger subgraph persistence (`WP-P2-2b` / `#125`).
//!
//! All writes bypass `RecordingTx` so `CommitChassis::revert_commit` never erases
//! proposal audit/approval records, `:proposals` never enters `head_digest`, and
//! `fork_branch` starts with an empty `:proposals` subgraph.

use crate::codec::plain_literal;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_proposals_graph_iri, proposal_subject_iri, ProposalRecord, ProposalStatus, SpiError,
    SpiResult,
};
use std::collections::BTreeMap;

const PROP_ID: &str = "urn:rena:world-vocab:proposalId";
const PROP_STATUS: &str = "urn:rena:world-vocab:proposalStatus";
const PROP_BASE_HEAD: &str = "urn:rena:world-vocab:proposalBaseHead";
const PROP_PAYLOAD_DIGEST: &str = "urn:rena:world-vocab:proposalPayloadDigest";
const PROP_CREATED_AT: &str = "urn:rena:world-vocab:proposalCreatedAt";
const PROP_UPDATED_AT: &str = "urn:rena:world-vocab:proposalUpdatedAt";
const PROP_EXPIRES_AT: &str = "urn:rena:world-vocab:proposalExpiresAt";
const PROP_TTL_SECS: &str = "urn:rena:world-vocab:proposalTtlSeconds";
const PROP_IDEM_KEY: &str = "urn:rena:world-vocab:proposalIdempotencyKey";
const PROP_COMMIT_IDEM_KEY: &str = "urn:rena:world-vocab:proposalCommitIdempotencyKey";
const PROP_CREATED_BY: &str = "urn:rena:world-vocab:proposalCreatedBy";
const PROP_DECIDED_BY: &str = "urn:rena:world-vocab:proposalDecidedBy";
const PROP_DECISION_REASON: &str = "urn:rena:world-vocab:proposalDecisionReason";
const PROP_COMMITTED_EXEC_ID: &str = "urn:rena:world-vocab:proposalCommittedExecId";
const PROP_COMMITTED_HEAD: &str = "urn:rena:world-vocab:proposalCommittedHead";
const PROP_RECORD_JSON: &str = "urn:rena:world-vocab:proposalRecordJson";

fn lit_quad(gn: &NamedNode, subj: &Term, pred: &str, val: &str) -> Quad {
    Quad {
        g: Some(gn.clone()),
        s: subj.clone(),
        p: NamedNode::new(pred),
        o: Term::Literal(plain_literal(val)),
    }
}

fn prop_subj(world: &str, id: &str) -> Term {
    Term::NamedNode(NamedNode::new(proposal_subject_iri(world, id)))
}

fn encode_proposal_quads(world: &str, branch: &str, rec: &ProposalRecord) -> SpiResult<Vec<Quad>> {
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    let subj = prop_subj(world, &rec.proposal_id);
    let json = serde_json::to_string(rec)
        .map_err(|e| SpiError::Storage(format!("serialize proposal record failed: {e}")))?;

    let mut out = vec![
        lit_quad(&gn, &subj, PROP_ID, &rec.proposal_id),
        lit_quad(&gn, &subj, PROP_STATUS, rec.status.as_str()),
        lit_quad(&gn, &subj, PROP_BASE_HEAD, &rec.base_head),
        lit_quad(&gn, &subj, PROP_PAYLOAD_DIGEST, &rec.payload_digest),
        lit_quad(&gn, &subj, PROP_CREATED_AT, &rec.created_at),
        lit_quad(&gn, &subj, PROP_UPDATED_AT, &rec.updated_at),
        lit_quad(&gn, &subj, PROP_EXPIRES_AT, &rec.expires_at),
        lit_quad(&gn, &subj, PROP_TTL_SECS, &rec.ttl_seconds.to_string()),
        lit_quad(&gn, &subj, PROP_RECORD_JSON, &json),
    ];
    for (pred, opt) in [
        (PROP_IDEM_KEY, &rec.idempotency_key),
        (PROP_COMMIT_IDEM_KEY, &rec.commit_idempotency_key),
        (PROP_CREATED_BY, &rec.created_by),
        (PROP_DECIDED_BY, &rec.decided_by),
        (PROP_DECISION_REASON, &rec.decision_reason),
        (PROP_COMMITTED_EXEC_ID, &rec.committed_exec_id),
        (PROP_COMMITTED_HEAD, &rec.committed_head),
    ] {
        if let Some(v) = opt {
            out.push(lit_quad(&gn, &subj, pred, v));
        }
    }
    Ok(out)
}

/// Inserts/replaces one `ProposalRecord` directly on `tx` (NEVER via `RecordingTx`).
pub(crate) fn write_proposal_record_raw<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    rec: &ProposalRecord,
) -> SpiResult<()> {
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    let subj = prop_subj(world, &rec.proposal_id);
    let _ = tx.create_graph(&gn);
    for old in g.quads_in_graph(&gn, Some(&subj), None, None) {
        let _ = tx.remove(&old);
    }
    for q in encode_proposal_quads(world, branch, rec)? {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(format!("write proposal record failed: {e}")))?;
    }
    Ok(())
}

/// Removes all triples in `branch` `:proposals` directly on `tx` (used on `fork_branch`).
pub(crate) fn clear_branch_proposals_raw<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
) -> SpiResult<()> {
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    for old in g.quads_in_graph(&gn, None, None, None) {
        tx.remove(&old)
            .map_err(|e| SpiError::Storage(format!("clear proposal quad failed: {e}")))?;
    }
    let _ = tx.drop_graph(&gn);
    Ok(())
}

/// Decodes all persisted `ProposalRecord` rows from `:proposals` sorted deterministically.
pub(crate) fn read_branch_proposals<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<Vec<ProposalRecord>> {
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    let mut grouped: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for q in g.quads_in_graph(&gn, None, None, None) {
        let Term::NamedNode(s) = q.s else {
            continue;
        };
        let Term::Literal(l) = q.o else {
            continue;
        };
        grouped.entry(s.0).or_default().insert(q.p.0, l.lexical);
    }
    let mut out = Vec::with_capacity(grouped.len());
    for (subj_iri, props) in grouped {
        let raw_json = props.get(PROP_RECORD_JSON).ok_or_else(|| {
            SpiError::Storage(format!(
                "corrupt proposal '{subj_iri}': missing record JSON"
            ))
        })?;
        let rec: ProposalRecord = serde_json::from_str(raw_json).map_err(|e| {
            SpiError::Storage(format!("corrupt proposal '{subj_iri}' record JSON: {e}"))
        })?;
        let status_code = props.get(PROP_STATUS).ok_or_else(|| {
            SpiError::Storage(format!("corrupt proposal '{subj_iri}': missing status"))
        })?;
        let pred_status = ProposalStatus::from_code(status_code)?;
        if pred_status != rec.status
            || props.get(PROP_ID).map(String::as_str) != Some(rec.proposal_id.as_str())
            || props.get(PROP_BASE_HEAD).map(String::as_str) != Some(rec.base_head.as_str())
            || props.get(PROP_PAYLOAD_DIGEST).map(String::as_str)
                != Some(rec.payload_digest.as_str())
        {
            return Err(SpiError::Storage(format!(
                "corrupt proposal '{subj_iri}': predicate metadata disagrees with record JSON"
            )));
        }
        out.push(rec);
    }
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.proposal_id.cmp(&b.proposal_id))
    });
    Ok(out)
}

pub(crate) fn delete_proposal_record_raw<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    proposal_id: &str,
) -> SpiResult<()> {
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    let subj = prop_subj(world, proposal_id);
    for old in g.quads_in_graph(&gn, Some(&subj), None, None) {
        tx.remove(&old)
            .map_err(|e| SpiError::Storage(format!("remove proposal quad failed: {e}")))?;
    }
    Ok(())
}

pub(crate) fn read_branch_proposal_by_id<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
    proposal_id: &str,
) -> SpiResult<ProposalRecord> {
    let not_found = || {
        SpiError::NotFound(format!(
            "proposal '{proposal_id}' not found on branch '{branch}'"
        ))
    };
    let gn = NamedNode::new(branch_proposals_graph_iri(world, branch));
    let subj = prop_subj(world, proposal_id);
    if g.quads_in_graph(&gn, Some(&subj), None, None)
        .next()
        .is_none()
    {
        return Err(not_found());
    }
    read_branch_proposals(g, world, branch)?
        .into_iter()
        .find(|r| r.proposal_id == proposal_id)
        .ok_or_else(not_found)
}
