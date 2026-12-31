//! W3C `PROV-O` immutable snapshot provenance writers for `init`, `fork`, `step`, and `mutate` (`DEC-021`, `WP-P0-1`).

use crate::branch_meta::{branch_snapshot_iri, CowBranchMeta};
use crate::branch_schema::digest_to_hex;
use crate::codec::{pct_encode, plain_literal, term_identity};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    events_graph_iri, BranchGenesis, CanonizeStrategy, CognitionAssertion, IntentRecord, SpiError,
    SpiResult, StepReceiptMeta, WriteGate, PROV_ACTIVITY, PROV_ENTITY, PROV_USED,
    PROV_WAS_DERIVED_FROM, PROV_WAS_GENERATED_BY, PROV_WAS_REVISION_OF, RDF_TYPE,
    WORLD_ACTIVITY_KIND, WORLD_CAUSE_REF, WORLD_GENESIS_JSON, WORLD_GENESIS_TYPE,
    WORLD_HEAD_DIGEST, WORLD_INTENT_JSON, WORLD_INTENT_KERNEL_VERSION, WORLD_INTENT_KIND,
    WORLD_INTENT_SEQ, WORLD_INTENT_TYPE, WORLD_OP_ID, WORLD_SCHEMA_DIGEST,
};
use std::collections::{BTreeMap, BTreeSet};

fn prov_q(g: &NamedNode, s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: Some(g.clone()),
        s,
        p: NamedNode::new(p),
        o,
    }
}

fn append_schema_digest_triple(
    quads: &mut Vec<Quad>,
    events_gn: &NamedNode,
    snap: &Term,
    schema_digest: Option<[u8; 32]>,
) {
    if let Some(d) = schema_digest {
        quads.push(prov_q(
            events_gn,
            snap.clone(),
            WORLD_SCHEMA_DIGEST,
            Term::Literal(plain_literal(digest_to_hex(&d))),
        ));
    }
}

pub(crate) fn write_prov_init(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    events_gn: &NamedNode,
    head: &str,
    schema_digest: Option<[u8; 32]>,
) -> SpiResult<String> {
    let snap_iri = branch_snapshot_iri(world, branch, head);
    let snap = Term::NamedNode(NamedNode::new(&snap_iri));
    let act = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:activity:init:{head}"
    )));
    let mut quads = vec![
        prov_q(
            events_gn,
            snap.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ENTITY)),
        ),
        prov_q(
            events_gn,
            snap.clone(),
            WORLD_HEAD_DIGEST,
            Term::Literal(plain_literal(head)),
        ),
        prov_q(
            events_gn,
            act.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ACTIVITY)),
        ),
        prov_q(
            events_gn,
            act.clone(),
            WORLD_ACTIVITY_KIND,
            Term::Literal(plain_literal("init")),
        ),
        prov_q(events_gn, snap.clone(), PROV_WAS_GENERATED_BY, act),
    ];
    append_schema_digest_triple(&mut quads, events_gn, &snap, schema_digest);
    for q in quads {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(snap_iri)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_prov_fork(
    tx: &mut dyn WriteTx,
    world: &str,
    from_branch: &str,
    new_branch: &str,
    events_gn: &NamedNode,
    parent_snap_iri: Option<&str>,
    new_head: &str,
    schema_digest: Option<[u8; 32]>,
) -> SpiResult<String> {
    let snap_iri = branch_snapshot_iri(world, new_branch, new_head);
    let snap = Term::NamedNode(NamedNode::new(&snap_iri));
    let act = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{new_branch}:activity:fork:{from_branch}:{new_head}"
    )));
    let mut quads = vec![
        prov_q(
            events_gn,
            snap.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ENTITY)),
        ),
        prov_q(
            events_gn,
            snap.clone(),
            WORLD_HEAD_DIGEST,
            Term::Literal(plain_literal(new_head)),
        ),
        prov_q(
            events_gn,
            act.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ACTIVITY)),
        ),
        prov_q(
            events_gn,
            act.clone(),
            WORLD_ACTIVITY_KIND,
            Term::Literal(plain_literal("fork")),
        ),
        prov_q(events_gn, snap.clone(), PROV_WAS_GENERATED_BY, act.clone()),
    ];
    append_schema_digest_triple(&mut quads, events_gn, &snap, schema_digest);
    if let Some(parent_iri) = parent_snap_iri {
        let parent_term = Term::NamedNode(NamedNode::new(parent_iri));
        quads.push(prov_q(
            events_gn,
            snap,
            PROV_WAS_DERIVED_FROM,
            parent_term.clone(),
        ));
        quads.push(prov_q(events_gn, act, PROV_USED, parent_term));
    }
    for q in quads {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(snap_iri)
}

pub(crate) fn write_prov_commit(
    tx: &mut dyn WriteTx,
    meta: &CowBranchMeta,
    previous_head: &str,
    new_head: &str,
    has_schema_update: bool,
    schema_digest: Option<[u8; 32]>,
    receipt_meta: &StepReceiptMeta,
) -> SpiResult<String> {
    let activity_kind = if !has_schema_update
        && (receipt_meta.cause.starts_with("action:") || receipt_meta.cause == "continuous_advance")
    {
        "step"
    } else {
        "mutate"
    };
    let events_gn = NamedNode::new(events_graph_iri(&meta.world_id, &meta.branch_id));
    let _ = tx.create_graph(&events_gn);
    let snap_iri = branch_snapshot_iri(&meta.world_id, &meta.branch_id, new_head);
    let snap = Term::NamedNode(NamedNode::new(&snap_iri));
    let op_seg = if receipt_meta.operation_id.is_empty() {
        "op".to_string()
    } else {
        pct_encode(&receipt_meta.operation_id)
    };
    let act = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{}:branch:{}:activity:{activity_kind}:{new_head}:{op_seg}",
        meta.world_id, meta.branch_id
    )));
    let mut quads = vec![
        prov_q(
            &events_gn,
            snap.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ENTITY)),
        ),
        prov_q(
            &events_gn,
            snap.clone(),
            WORLD_HEAD_DIGEST,
            Term::Literal(plain_literal(new_head)),
        ),
        prov_q(
            &events_gn,
            act.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ACTIVITY)),
        ),
        prov_q(
            &events_gn,
            act.clone(),
            WORLD_ACTIVITY_KIND,
            Term::Literal(plain_literal(activity_kind)),
        ),
        prov_q(&events_gn, snap.clone(), PROV_WAS_GENERATED_BY, act.clone()),
    ];
    if !receipt_meta.operation_id.is_empty() {
        quads.push(prov_q(
            &events_gn,
            act.clone(),
            WORLD_OP_ID,
            Term::Literal(plain_literal(&receipt_meta.operation_id)),
        ));
    }
    if !receipt_meta.cause.is_empty() {
        quads.push(prov_q(
            &events_gn,
            act.clone(),
            WORLD_CAUSE_REF,
            Term::Literal(plain_literal(&receipt_meta.cause)),
        ));
    }
    append_schema_digest_triple(&mut quads, &events_gn, &snap, schema_digest);

    let prev_iri = meta
        .head_snapshot_iri
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (!previous_head.is_empty())
                .then(|| branch_snapshot_iri(&meta.world_id, &meta.branch_id, previous_head))
        });
    if let Some(prev) = prev_iri.filter(|p| p != &snap_iri) {
        let prev_term = Term::NamedNode(NamedNode::new(prev));
        quads.push(prov_q(
            &events_gn,
            snap.clone(),
            PROV_WAS_DERIVED_FROM,
            prev_term.clone(),
        ));
        quads.push(prov_q(
            &events_gn,
            snap,
            PROV_WAS_REVISION_OF,
            prev_term.clone(),
        ));
        quads.push(prov_q(&events_gn, act, PROV_USED, prev_term));
    }

    for q in quads {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(snap_iri)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_prov_merge_or_rebase(
    tx: &mut dyn WriteTx,
    meta: &CowBranchMeta,
    previous_head: &str,
    new_head: &str,
    source_branch: &str,
    source_head: &str,
    source_snapshot_iri: Option<&str>,
    strategy: CanonizeStrategy,
    schema_digest: Option<[u8; 32]>,
    receipt_meta: &StepReceiptMeta,
) -> SpiResult<String> {
    let activity_kind = match strategy {
        CanonizeStrategy::FastForward => "merge",
        CanonizeStrategy::CommutativeFastRebase | CanonizeStrategy::Resimulated => "rebase",
    };
    let events_gn = NamedNode::new(events_graph_iri(&meta.world_id, &meta.branch_id));
    let _ = tx.create_graph(&events_gn);
    let snap_iri = branch_snapshot_iri(&meta.world_id, &meta.branch_id, new_head);
    let snap = Term::NamedNode(NamedNode::new(&snap_iri));
    let op_seg = if receipt_meta.operation_id.is_empty() {
        activity_kind.to_string()
    } else {
        pct_encode(&receipt_meta.operation_id)
    };
    let act = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{}:branch:{}:activity:{activity_kind}:{new_head}:{op_seg}",
        meta.world_id, meta.branch_id
    )));
    let mut quads = vec![
        prov_q(
            &events_gn,
            snap.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ENTITY)),
        ),
        prov_q(
            &events_gn,
            snap.clone(),
            WORLD_HEAD_DIGEST,
            Term::Literal(plain_literal(new_head)),
        ),
        prov_q(
            &events_gn,
            act.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(PROV_ACTIVITY)),
        ),
        prov_q(
            &events_gn,
            act.clone(),
            WORLD_ACTIVITY_KIND,
            Term::Literal(plain_literal(activity_kind)),
        ),
        prov_q(&events_gn, snap.clone(), PROV_WAS_GENERATED_BY, act.clone()),
    ];
    if !receipt_meta.operation_id.is_empty() {
        quads.push(prov_q(
            &events_gn,
            act.clone(),
            WORLD_OP_ID,
            Term::Literal(plain_literal(&receipt_meta.operation_id)),
        ));
    }
    if !receipt_meta.cause.is_empty() {
        quads.push(prov_q(
            &events_gn,
            act.clone(),
            WORLD_CAUSE_REF,
            Term::Literal(plain_literal(&receipt_meta.cause)),
        ));
    }
    append_schema_digest_triple(&mut quads, &events_gn, &snap, schema_digest);

    let target_prev_iri = meta
        .head_snapshot_iri
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (!previous_head.is_empty())
                .then(|| branch_snapshot_iri(&meta.world_id, &meta.branch_id, previous_head))
        });
    if let Some(prev) = target_prev_iri.filter(|p| p != &snap_iri) {
        let prev_term = Term::NamedNode(NamedNode::new(prev));
        quads.push(prov_q(
            &events_gn,
            snap.clone(),
            PROV_WAS_DERIVED_FROM,
            prev_term.clone(),
        ));
        quads.push(prov_q(
            &events_gn,
            snap.clone(),
            PROV_WAS_REVISION_OF,
            prev_term.clone(),
        ));
        quads.push(prov_q(&events_gn, act.clone(), PROV_USED, prev_term));
    }

    let resolved_src_snap = source_snapshot_iri
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| branch_snapshot_iri(&meta.world_id, source_branch, source_head));
    let src_term = Term::NamedNode(NamedNode::new(resolved_src_snap));
    quads.push(prov_q(
        &events_gn,
        snap,
        PROV_WAS_DERIVED_FROM,
        src_term.clone(),
    ));
    quads.push(prov_q(&events_gn, act, PROV_USED, src_term));

    for q in quads {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(snap_iri)
}

fn write_prov_pairs(
    tx: &mut dyn WriteTx,
    events_gn: &NamedNode,
    subj: &Term,
    pairs: &[(&str, Term)],
) -> SpiResult<()> {
    for (p, o) in pairs {
        tx.insert(&prov_q(events_gn, subj.clone(), p, o.clone()))
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn write_intent_record(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    record: &IntentRecord,
) -> SpiResult<()> {
    let events_gn = NamedNode::new(events_graph_iri(world, branch));
    let _ = tx.create_graph(&events_gn);
    let subj = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:intent:{:08}",
        record.seq
    )));
    let json = serde_json::to_string(record)
        .map_err(|e| SpiError::Storage(format!("serialize IntentRecord: {e}")))?;
    let lit = |s: String| Term::Literal(plain_literal(s));
    write_prov_pairs(
        tx,
        &events_gn,
        &subj,
        &[
            (RDF_TYPE, Term::NamedNode(NamedNode::new(WORLD_INTENT_TYPE))),
            (WORLD_INTENT_SEQ, lit(record.seq.to_string())),
            (WORLD_INTENT_KIND, lit(record.kind_name().to_string())),
            (
                WORLD_INTENT_KERNEL_VERSION,
                lit(record.kernel_version.clone()),
            ),
            (WORLD_INTENT_JSON, lit(json)),
        ],
    )
}

pub(crate) fn read_all_intent_records<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<Vec<IntentRecord>> {
    let events_gn = NamedNode::new(events_graph_iri(world, branch));
    let rdf_type = NamedNode::new(RDF_TYPE);
    let intent_type = Term::NamedNode(NamedNode::new(WORLD_INTENT_TYPE));
    let intent_json_pred = NamedNode::new(WORLD_INTENT_JSON);
    let mut by_seq: BTreeMap<u64, IntentRecord> = BTreeMap::new();
    for q in g.quads_in_graph(&events_gn, None, Some(&rdf_type), Some(&intent_type)) {
        for jq in g.quads_in_graph(&events_gn, Some(&q.s), Some(&intent_json_pred), None) {
            let raw = term_identity(&jq.o);
            let parsed: IntentRecord = serde_json::from_str(&raw)
                .map_err(|e| SpiError::Storage(format!("corrupt IntentRecord JSON: {e}")))?;
            by_seq.insert(parsed.seq, parsed);
        }
    }
    Ok(by_seq.into_values().collect())
}

pub(crate) fn read_intent_records<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<Vec<IntentRecord>> {
    Ok(read_all_intent_records(g, world, branch)?
        .into_iter()
        .filter(|r| !r.inherited)
        .collect())
}

pub(crate) fn branch_genesis_from_parts<'a>(
    initial_time: f64,
    triples: &'a BTreeSet<(Term, NamedNode, Term)>,
    assertions: impl IntoIterator<Item = &'a CognitionAssertion>,
    gates: &[WriteGate],
) -> BranchGenesis {
    BranchGenesis::from_parts(initial_time, triples.iter(), assertions, gates)
}

pub(crate) fn write_branch_genesis(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    genesis: &BranchGenesis,
) -> SpiResult<()> {
    let events_gn = NamedNode::new(events_graph_iri(world, branch));
    let _ = tx.create_graph(&events_gn);
    let subj = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:genesis"
    )));
    let json = serde_json::to_string(genesis)
        .map_err(|e| SpiError::Storage(format!("serialize BranchGenesis: {e}")))?;
    write_prov_pairs(
        tx,
        &events_gn,
        &subj,
        &[
            (
                RDF_TYPE,
                Term::NamedNode(NamedNode::new(WORLD_GENESIS_TYPE)),
            ),
            (WORLD_GENESIS_JSON, Term::Literal(plain_literal(json))),
        ],
    )
}

pub(crate) fn read_branch_genesis<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<Option<BranchGenesis>> {
    let events_gn = NamedNode::new(events_graph_iri(world, branch));
    let rdf_t = NamedNode::new(RDF_TYPE);
    let gen_t = Term::NamedNode(NamedNode::new(WORLD_GENESIS_TYPE));
    let gen_j = NamedNode::new(WORLD_GENESIS_JSON);
    let jq = g
        .quads_in_graph(&events_gn, None, Some(&rdf_t), Some(&gen_t))
        .filter_map(|q| {
            g.quads_in_graph(&events_gn, Some(&q.s), Some(&gen_j), None)
                .next()
        })
        .next();
    jq.map(|q| {
        serde_json::from_str(&term_identity(&q.o))
            .map_err(|e| SpiError::Storage(format!("corrupt BranchGenesis JSON: {e}")))
    })
    .transpose()
}

pub(crate) fn copy_branch_replay_prov<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    from_branch: &str,
    new_branch: &str,
    fallback_genesis: &BranchGenesis,
) -> SpiResult<()> {
    let gen =
        read_branch_genesis(g, world, from_branch)?.unwrap_or_else(|| fallback_genesis.clone());
    write_branch_genesis(tx, world, new_branch, &gen)?;
    for mut rec in read_all_intent_records(g, world, from_branch)? {
        rec.inherited = true;
        write_intent_record(tx, world, new_branch, &rec)?;
    }
    Ok(())
}
