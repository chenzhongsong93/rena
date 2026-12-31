//! CoW branch metadata (`urn:rena:world:{w}:branch:{b}:meta`) and legacy `:state` fallback.

use crate::branch_schema::{digest_to_hex, parse_digest_hex};
use crate::codec::{
    branch_meta_subject, double_literal, encode_threshold_quads, pct_decode, plain_literal,
    term_identity, threshold_prefix,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_meta_graph_iri, state_graph_iri, BranchMetadata, HeadDigest, SpiError, SpiResult,
    ThresholdState, RDF_TYPE, WORLD_BASE_NS, WORLD_BASE_STATE_GRAPH, WORLD_BRANCH_META_TYPE,
    WORLD_BRANCH_TYPE, WORLD_CURRENT_TIME, WORLD_DEFAULT_PREFIX, WORLD_FORK_BASE_HEAD,
    WORLD_FORK_BASE_SNAPSHOT, WORLD_HEAD_DIGEST, WORLD_HEAD_SNAPSHOT, WORLD_INHERITS_DEFAULT_GRAPH,
    WORLD_PARENT_BRANCH, WORLD_SCHEMA_DIGEST, WORLD_STATE_FROZEN, WORLD_THRESHOLD_ARMED,
    WORLD_THRESHOLD_LAST, WORLD_THRESHOLD_ORDINAL,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub(crate) struct CowBranchMeta {
    pub world_id: String,
    pub branch_id: String,
    pub base_ns: String,
    pub prefix: String,
    pub parent_branch: Option<String>,
    pub fork_base_head: Option<HeadDigest>,
    pub fork_base_snapshot_iri: Option<String>,
    pub base_state_graph: String,
    pub state_frozen: bool,
    pub inherits_default_graph: bool,
    pub current_time: f64,
    pub head_digest: HeadDigest,
    pub head_snapshot_iri: Option<String>,
    pub schema_digest: Option<[u8; 32]>,
    pub schema_digest_malformed: bool,
    pub is_legacy_state_meta: bool,
    pub thresholds: BTreeMap<String, ThresholdState>,
}

impl CowBranchMeta {
    pub(crate) fn into_public(self, has_mechanisms: bool) -> BranchMetadata {
        BranchMetadata {
            world_id: self.world_id,
            branch_id: self.branch_id,
            base_ns: self.base_ns,
            prefix: self.prefix,
            parent_branch: self.parent_branch,
            base_state_graph: self.base_state_graph,
            state_frozen: self.state_frozen,
            inherits_default_graph: self.inherits_default_graph,
            current_time: self.current_time,
            head_digest: self.head_digest,
            head_snapshot_iri: self.head_snapshot_iri,
            schema_digest: self.schema_digest.as_ref().map(digest_to_hex),
            has_mechanisms,
        }
    }
}

pub(crate) fn branch_snapshot_iri(world: &str, branch: &str, head: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:snapshot:{head}")
}

pub(crate) fn parse_branch_meta_graph_iri(iri: &str) -> Option<(String, String)> {
    let rest = iri.strip_prefix("urn:rena:world:")?;
    let (world, tail) = rest.split_once(":branch:")?;
    let branch = tail.strip_suffix(":meta")?;
    if world.is_empty() || branch.is_empty() || branch.contains(':') {
        return None;
    }
    Some((world.to_string(), branch.to_string()))
}

#[derive(Default)]
struct ThresholdAccum {
    armed: Option<bool>,
    ordinal: Option<u64>,
    last: Option<f64>,
}

pub(crate) fn load_cow_meta<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<CowBranchMeta> {
    let meta_gn = NamedNode::new(branch_meta_graph_iri(world, branch));
    let meta_quads: Vec<Quad> = g.quads_in_graph(&meta_gn, None, None, None).collect();
    if !meta_quads.is_empty() {
        let meta = decode_meta_quads(world, branch, &meta_quads, false);
        if meta.schema_digest_malformed {
            return Err(SpiError::Storage(format!(
                "malformed world:schemaDigest in branch meta for {world}/{branch}"
            )));
        }
        return Ok(meta);
    }

    let meta_subj = branch_meta_subject(world, branch);
    let state_gn = NamedNode::new(state_graph_iri(world, branch));
    let state_quads: Vec<Quad> = g.quads_in_graph(&state_gn, None, None, None).collect();
    if state_quads.is_empty() || !state_quads.iter().any(|q| q.s == meta_subj) {
        return Err(SpiError::NotFound(format!("rdf branch {world}/{branch}")));
    }
    Ok(decode_meta_quads(world, branch, &state_quads, true))
}

fn decode_meta_quads(world: &str, branch: &str, quads: &[Quad], is_legacy: bool) -> CowBranchMeta {
    let meta_subj = branch_meta_subject(world, branch);
    let th_prefix = threshold_prefix(world, branch);
    let mut meta = CowBranchMeta {
        world_id: world.to_string(),
        branch_id: branch.to_string(),
        base_ns: "https://rena.dev/world/".to_string(),
        prefix: "jg".to_string(),
        parent_branch: None,
        fork_base_head: None,
        fork_base_snapshot_iri: None,
        base_state_graph: state_graph_iri(world, branch),
        state_frozen: false,
        inherits_default_graph: false,
        current_time: 0.0,
        head_digest: String::new(),
        head_snapshot_iri: None,
        schema_digest: None,
        schema_digest_malformed: false,
        is_legacy_state_meta: is_legacy,
        thresholds: BTreeMap::new(),
    };
    let mut th_props: BTreeMap<String, ThresholdAccum> = BTreeMap::new();

    for q in quads {
        let sid = term_identity(&q.s);
        if q.s == meta_subj {
            let val = term_identity(&q.o);
            match q.p.0.as_str() {
                WORLD_CURRENT_TIME => meta.current_time = val.parse::<f64>().unwrap_or(0.0),
                WORLD_HEAD_DIGEST => meta.head_digest = val,
                WORLD_BASE_STATE_GRAPH if !val.is_empty() => meta.base_state_graph = val,
                WORLD_STATE_FROZEN => meta.state_frozen = val == "true",
                WORLD_INHERITS_DEFAULT_GRAPH => meta.inherits_default_graph = val == "true",
                WORLD_BASE_NS if !val.is_empty() => meta.base_ns = val,
                WORLD_DEFAULT_PREFIX if !val.is_empty() => meta.prefix = val,
                WORLD_PARENT_BRANCH if !val.is_empty() => meta.parent_branch = Some(val),
                WORLD_FORK_BASE_HEAD if !val.is_empty() => meta.fork_base_head = Some(val),
                WORLD_FORK_BASE_SNAPSHOT if !val.is_empty() => {
                    meta.fork_base_snapshot_iri = Some(val)
                }
                WORLD_HEAD_SNAPSHOT if !val.is_empty() => meta.head_snapshot_iri = Some(val),
                WORLD_SCHEMA_DIGEST if !val.is_empty() => match parse_digest_hex(&val) {
                    Some(d) => meta.schema_digest = Some(d),
                    None => meta.schema_digest_malformed = true,
                },
                _ => {}
            }
            continue;
        }
        if let Some(encoded_tid) = sid.strip_prefix(&th_prefix) {
            let tid = pct_decode(encoded_tid);
            let entry = th_props.entry(tid).or_default();
            if let Term::Literal(l) = &q.o {
                match q.p.0.as_str() {
                    WORLD_THRESHOLD_ARMED => entry.armed = Some(l.lexical == "true"),
                    WORLD_THRESHOLD_ORDINAL => entry.ordinal = l.lexical.parse::<u64>().ok(),
                    WORLD_THRESHOLD_LAST => entry.last = l.lexical.parse::<f64>().ok(),
                    _ => {}
                }
            }
        }
    }

    for (tid, acc) in th_props {
        meta.thresholds.insert(
            tid,
            ThresholdState {
                armed: acc.armed.unwrap_or(true),
                ordinal: acc.ordinal.unwrap_or(0),
                last_value: acc.last.unwrap_or(0.0),
            },
        );
    }
    meta
}

pub(crate) fn write_cow_meta(
    tx: &mut dyn WriteTx,
    existing_quads: &[Quad],
    meta: &CowBranchMeta,
) -> SpiResult<()> {
    let meta_gn = NamedNode::new(branch_meta_graph_iri(&meta.world_id, &meta.branch_id));
    let _ = tx.create_graph(&meta_gn);
    let subj = branch_meta_subject(&meta.world_id, &meta.branch_id);
    for q in existing_quads {
        if q.s == subj {
            let _ = tx.remove(q);
        }
    }
    let bool_lit = |v: bool| Term::Literal(plain_literal(if v { "true" } else { "false" }));
    let mut pairs = vec![
        (
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(WORLD_BRANCH_META_TYPE)),
        ),
        (RDF_TYPE, Term::NamedNode(NamedNode::new(WORLD_BRANCH_TYPE))),
        (
            WORLD_CURRENT_TIME,
            Term::Literal(double_literal(meta.current_time)),
        ),
        (
            WORLD_HEAD_DIGEST,
            Term::Literal(plain_literal(&meta.head_digest)),
        ),
        (
            WORLD_BASE_STATE_GRAPH,
            Term::NamedNode(NamedNode::new(&meta.base_state_graph)),
        ),
        (WORLD_STATE_FROZEN, bool_lit(meta.state_frozen)),
        (
            WORLD_INHERITS_DEFAULT_GRAPH,
            bool_lit(meta.inherits_default_graph),
        ),
        (WORLD_BASE_NS, Term::Literal(plain_literal(&meta.base_ns))),
        (
            WORLD_DEFAULT_PREFIX,
            Term::Literal(plain_literal(&meta.prefix)),
        ),
    ];
    if let Some(parent) = &meta.parent_branch {
        pairs.push((WORLD_PARENT_BRANCH, Term::Literal(plain_literal(parent))));
    }
    if let Some(base_head) = &meta.fork_base_head {
        pairs.push((
            WORLD_FORK_BASE_HEAD,
            Term::Literal(plain_literal(base_head)),
        ));
    }
    if let Some(base_snap) = &meta.fork_base_snapshot_iri {
        pairs.push((
            WORLD_FORK_BASE_SNAPSHOT,
            Term::NamedNode(NamedNode::new(base_snap)),
        ));
    }
    if let Some(snap_iri) = &meta.head_snapshot_iri {
        pairs.push((
            WORLD_HEAD_SNAPSHOT,
            Term::NamedNode(NamedNode::new(snap_iri)),
        ));
    }
    if let Some(schema_digest) = &meta.schema_digest {
        pairs.push((
            WORLD_SCHEMA_DIGEST,
            Term::Literal(plain_literal(digest_to_hex(schema_digest))),
        ));
    }
    for (p, o) in pairs {
        let q = Quad {
            g: Some(meta_gn.clone()),
            s: subj.clone(),
            p: NamedNode::new(p),
            o,
        };
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn freeze_parent_meta<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    meta: &CowBranchMeta,
) -> SpiResult<()> {
    let mut frozen = meta.clone();
    frozen.state_frozen = true;
    frozen.is_legacy_state_meta = false;
    let meta_gn = NamedNode::new(branch_meta_graph_iri(&meta.world_id, &meta.branch_id));
    let existing_meta: Vec<Quad> = g.quads_in_graph(&meta_gn, None, None, None).collect();
    write_cow_meta(tx, &existing_meta, &frozen)?;
    if meta.is_legacy_state_meta {
        let state_gn = NamedNode::new(state_graph_iri(&meta.world_id, &meta.branch_id));
        let subj = branch_meta_subject(&meta.world_id, &meta.branch_id);
        let th_prefix = threshold_prefix(&meta.world_id, &meta.branch_id);
        for q in g.quads_in_graph(&state_gn, None, None, None) {
            if q.s == subj || term_identity(&q.s).starts_with(&th_prefix) {
                let _ = tx.remove(&q);
            }
        }
        for (tid, st) in &meta.thresholds {
            for q in encode_threshold_quads(&meta.world_id, &meta.branch_id, &meta_gn, tid, st) {
                tx.insert(&q)
                    .map_err(|e| SpiError::Storage(e.to_string()))?;
            }
        }
    }
    Ok(())
}
