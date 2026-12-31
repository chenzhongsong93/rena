//! CoW 分支元数据持久化（`urn:rena:lo:branches`，零污染控制面）与分枝增量/SPARQL Update 算子。

use crate::runtime::DatasetLoRuntime;
use rena_lo_engine::CanonicalSnapshotView;
pub use rena_lo_ops::format_ref_compact;
use rena_lo_ops::{
    bool_lit, int_lit as non_neg_int_lit, parse_bool_term as parse_bool,
    parse_str_term as parse_str, parse_u64_term as parse_u64, str_lit,
};
use rena_lo_spi::{
    lo_branch_graph_iri, lo_conflict_err, validate_user_delta_quads, AuthorityMode, LoError, LoRef,
    LoResult, RefKindTag, RefSummaryDto, LO_BRANCHES_GRAPH, LO_BRANCH_GRAPH_PREFIX,
    LO_SYS_BRANCH_BASE_STATE_GEN, LO_SYS_BRANCH_CREATED_AT_MS, LO_SYS_BRANCH_EXPIRES_AT_MS,
    LO_SYS_BRANCH_ISOLATE_BASE, LO_SYS_BRANCH_PERSISTENT, LO_SYS_BRANCH_TTL_MS,
    LO_SYS_REPLACES_PREDICATE_SLOT, LO_SYS_TOMBSTONE,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::{BTreeMap, BTreeSet};

const LO_SYS_BRANCH_BASE_REF: &str = "urn:rena:lo:sys#branchBaseRef";
const LO_SYS_BRANCH_PARENT: &str = "urn:rena:lo:sys#branchParent";
const LO_SYS_BRANCH_OP_SUBJECT: &str = "urn:rena:lo:branch-op";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchMeta {
    pub name: String,
    pub graph_iri: String,
    pub base_ref: String,
    pub created_at_ms: u64,
    pub ttl_ms: Option<u64>,
    pub expires_at_ms: Option<u64>,
    pub base_state_gen: u64,
    pub persistent: bool,
    pub parent_branch: Option<String>,
    pub isolate_base: bool,
}

/// 生成分支内函数型谓词槽位级遮蔽标记：`lo:branch-op lo-sys:replacesPredicateSlot <<(s, p, lo-sys:anyObject)>>`（符合 W3C RDF 1.2 宾语位置规则）。
pub fn replaces_predicate_slot_quad(subject: Term, predicate: NamedNode) -> Quad {
    let any_obj = Term::NamedNode(NamedNode::new(rena_lo_spi::LO_SYS_ANY_OBJECT));
    let tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        subject, predicate, any_obj,
    )));
    Quad::triple(
        Term::NamedNode(NamedNode::new(LO_SYS_BRANCH_OP_SUBJECT)),
        NamedNode::new(LO_SYS_REPLACES_PREDICATE_SLOT),
        tt,
    )
}

pub fn branch_head_string<G: Graph>(snap: &G, meta: &BranchMeta) -> String {
    let g_nn = NamedNode::new(&meta.graph_iri);
    let g_gen = snap
        .graph_generation(Some(&g_nn))
        .unwrap_or(meta.base_state_gen);
    format!("branch:{}:{g_gen}", meta.name)
}

pub fn branch_to_summary<G: Graph>(
    snap: &G,
    ds_name: &str,
    mode: AuthorityMode,
    epoch: u64,
    meta: &BranchMeta,
) -> RefSummaryDto {
    let head = branch_head_string(snap, meta);
    RefSummaryDto {
        id: meta.name.clone(),
        kind: RefKindTag::Branch,
        reference: LoRef::Branch {
            name: meta.name.clone(),
            head: Some(head.clone()),
        },
        dataset: ds_name.to_string(),
        authority_mode: mode,
        base_state_generation: meta.base_state_gen,
        schema_epoch: epoch,
        persistent: meta.persistent,
        created_at_ms: meta.created_at_ms,
        expires_at_ms: meta.expires_at_ms,
        etag: Some(format!("\"{head}\"")),
    }
}

pub fn read_branch_meta<G: Graph>(snap: &G, name: &str) -> LoResult<Option<BranchMeta>> {
    let graph_nn = NamedNode::new(LO_BRANCHES_GRAPH);
    let graph_iri = lo_branch_graph_iri(name);
    let subj = Term::NamedNode(NamedNode::new(&graph_iri));
    let mut created_at_ms = None;
    let mut ttl_ms = None;
    let mut expires_at_ms = None;
    let mut base_state_gen = None;
    let mut persistent = None;
    let mut base_ref = None;
    let mut parent_branch = None;
    let mut isolate_base = None;
    let mut any = false;

    for q in snap.quads_in_graph(&graph_nn, Some(&subj), None, None) {
        any = true;
        match q.p.0.as_str() {
            LO_SYS_BRANCH_CREATED_AT_MS => created_at_ms = parse_u64(&q.o),
            LO_SYS_BRANCH_TTL_MS => ttl_ms = parse_u64(&q.o),
            LO_SYS_BRANCH_EXPIRES_AT_MS => expires_at_ms = parse_u64(&q.o),
            LO_SYS_BRANCH_BASE_STATE_GEN => base_state_gen = parse_u64(&q.o),
            LO_SYS_BRANCH_PERSISTENT => persistent = parse_bool(&q.o),
            LO_SYS_BRANCH_BASE_REF => base_ref = parse_str(&q.o),
            LO_SYS_BRANCH_PARENT => parent_branch = parse_str(&q.o),
            LO_SYS_BRANCH_ISOLATE_BASE => isolate_base = parse_bool(&q.o),
            _ => {}
        }
    }
    if !any {
        return Ok(None);
    }
    Ok(Some(BranchMeta {
        name: name.to_string(),
        graph_iri,
        base_ref: base_ref.unwrap_or_else(|| "canonical".into()),
        created_at_ms: created_at_ms.unwrap_or(0),
        ttl_ms,
        expires_at_ms,
        base_state_gen: base_state_gen.unwrap_or(0),
        persistent: persistent.unwrap_or(false),
        parent_branch,
        isolate_base: isolate_base.unwrap_or(false),
    }))
}

pub fn list_branch_metas<G: Graph>(snap: &G) -> LoResult<Vec<BranchMeta>> {
    let graph_nn = NamedNode::new(LO_BRANCHES_GRAPH);
    let mut names = BTreeSet::new();
    for q in snap.quads_in_graph(&graph_nn, None, None, None) {
        if let Term::NamedNode(sn) = &q.s {
            if let Some(name) = sn.0.strip_prefix(LO_BRANCH_GRAPH_PREFIX) {
                if !name.is_empty() {
                    names.insert(name.to_string());
                }
            }
        }
    }
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if let Some(meta) = read_branch_meta(snap, &name)? {
            out.push(meta);
        }
    }
    Ok(out)
}

pub fn write_branch_meta_in_tx(tx: &mut dyn WriteTx, meta: &BranchMeta) -> LoResult<()> {
    let graph = Some(NamedNode::new(LO_BRANCHES_GRAPH));
    let subj = Term::NamedNode(NamedNode::new(&meta.graph_iri));
    let mut pairs = vec![
        (
            LO_SYS_BRANCH_CREATED_AT_MS,
            non_neg_int_lit(meta.created_at_ms),
        ),
        (
            LO_SYS_BRANCH_BASE_STATE_GEN,
            non_neg_int_lit(meta.base_state_gen),
        ),
        (LO_SYS_BRANCH_PERSISTENT, bool_lit(meta.persistent)),
        (LO_SYS_BRANCH_BASE_REF, str_lit(&meta.base_ref)),
    ];
    if let Some(ttl) = meta.ttl_ms {
        pairs.push((LO_SYS_BRANCH_TTL_MS, non_neg_int_lit(ttl)));
    }
    if let Some(exp) = meta.expires_at_ms {
        pairs.push((LO_SYS_BRANCH_EXPIRES_AT_MS, non_neg_int_lit(exp)));
    }
    if let Some(parent) = &meta.parent_branch {
        pairs.push((LO_SYS_BRANCH_PARENT, str_lit(parent)));
    }
    if meta.isolate_base {
        pairs.push((LO_SYS_BRANCH_ISOLATE_BASE, bool_lit(true)));
    }
    for (pred, obj) in pairs {
        tx.insert(&Quad {
            g: graph.clone(),
            s: subj.clone(),
            p: NamedNode::new(pred),
            o: obj,
        })
        .map_err(|e| LoError::Storage(format!("write branch meta failed: {e}")))?;
    }
    Ok(())
}

pub fn delete_branch_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    name: &str,
) -> LoResult<()> {
    let meta_graph = NamedNode::new(LO_BRANCHES_GRAPH);
    let b_iri = lo_branch_graph_iri(name);
    let subj = Term::NamedNode(NamedNode::new(&b_iri));
    let old_meta: Vec<Quad> = live_snap
        .quads_in_graph(&meta_graph, Some(&subj), None, None)
        .collect();
    for q in old_meta {
        tx.remove(&Quad {
            g: Some(meta_graph.clone()),
            s: q.s,
            p: q.p,
            o: q.o,
        })
        .map_err(|e| LoError::Storage(format!("remove branch meta failed: {e}")))?;
    }
    let b_nn = NamedNode::new(&b_iri);
    let _ = tx.drop_graph(&b_nn);
    Ok(())
}

pub fn read_branch_delta<G: Graph>(snap: &G, branch_name: &str) -> (Vec<Quad>, Vec<Quad>) {
    let b_nn = NamedNode::new(lo_branch_graph_iri(branch_name));
    let mut adds = Vec::new();
    let mut deletes = Vec::new();
    for q in snap.quads_in_graph(&b_nn, None, None, None) {
        if q.p.0 == LO_SYS_TOMBSTONE {
            let tt_opt = match (&q.o, &q.s) {
                (Term::Triple(tt), _) | (_, Term::Triple(tt)) => Some(tt),
                _ => None,
            };
            if let Some(tt) = tt_opt {
                deletes.push(Quad::triple(tt.s().clone(), tt.p.clone(), tt.o().clone()));
            }
        } else {
            adds.push(Quad::triple(q.s, q.p, q.o));
        }
    }
    (adds, deletes)
}

pub fn apply_branch_delta_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    branch_name: &str,
    adds: &[Quad],
    deletes: &[Quad],
) -> LoResult<()> {
    let b_nn = NamedNode::new(lo_branch_graph_iri(branch_name));
    let tomb_pred = NamedNode::new(LO_SYS_TOMBSTONE);
    let branch_op_s = Term::NamedNode(NamedNode::new(LO_SYS_BRANCH_OP_SUBJECT));
    for q in adds {
        let tomb_tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
            q.s.clone(),
            q.p.clone(),
            q.o.clone(),
        )));
        let mut old_tombs: Vec<Quad> = live_snap
            .quads_in_graph(&b_nn, Some(&branch_op_s), Some(&tomb_pred), Some(&tomb_tt))
            .collect();
        old_tombs.extend(live_snap.quads_in_graph(&b_nn, Some(&tomb_tt), Some(&tomb_pred), None));
        for oq in old_tombs {
            tx.remove(&Quad {
                g: Some(b_nn.clone()),
                s: oq.s,
                p: oq.p,
                o: oq.o,
            })
            .map_err(|e| LoError::Storage(format!("clear branch tombstone failed: {e}")))?;
        }
        tx.insert(&Quad {
            g: Some(b_nn.clone()),
            s: q.s.clone(),
            p: q.p.clone(),
            o: q.o.clone(),
        })
        .map_err(|e| LoError::Storage(format!("insert branch quad failed: {e}")))?;
    }
    for q in deletes {
        let existing: Vec<Quad> = live_snap
            .quads_in_graph(&b_nn, Some(&q.s), Some(&q.p), Some(&q.o))
            .collect();
        for eq in existing {
            tx.remove(&Quad {
                g: Some(b_nn.clone()),
                s: eq.s,
                p: eq.p,
                o: eq.o,
            })
            .map_err(|e| LoError::Storage(format!("remove branch quad failed: {e}")))?;
        }
        let tomb_tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
            q.s.clone(),
            q.p.clone(),
            q.o.clone(),
        )));
        tx.insert(&Quad {
            g: Some(b_nn.clone()),
            s: branch_op_s.clone(),
            p: tomb_pred.clone(),
            o: tomb_tt,
        })
        .map_err(|e| LoError::Storage(format!("insert branch tombstone failed: {e}")))?;
    }
    Ok(())
}

pub fn apply_delta_to_canonical_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    canonical_graphs: &[String],
    adds: &[Quad],
    deletes: &[Quad],
    txid: u64,
) -> LoResult<BTreeMap<String, u64>> {
    let mut touched = BTreeMap::new();
    for q in deletes {
        tx.remove(q)
            .map_err(|e| LoError::Storage(format!("canonical delete failed: {e}")))?;
        let key =
            q.g.as_ref()
                .map_or_else(|| "default".to_string(), |g| g.0.clone());
        touched.insert(key, txid);
        if q.g.is_none() {
            for cg in canonical_graphs {
                let g_nn = NamedNode::new(cg);
                if live_snap
                    .quads_in_graph(&g_nn, Some(&q.s), Some(&q.p), Some(&q.o))
                    .next()
                    .is_some()
                {
                    tx.remove(&Quad {
                        g: Some(g_nn),
                        s: q.s.clone(),
                        p: q.p.clone(),
                        o: q.o.clone(),
                    })
                    .map_err(|e| LoError::Storage(format!("canonical named delete failed: {e}")))?;
                    touched.insert(cg.clone(), txid);
                }
            }
        }
    }
    for q in adds {
        tx.insert(q)
            .map_err(|e| LoError::Storage(format!("canonical insert failed: {e}")))?;
        let key =
            q.g.as_ref()
                .map_or_else(|| "default".to_string(), |g| g.0.clone());
        touched.insert(key, txid);
    }
    Ok(touched)
}

/// 合并内存 `Overlay` 差集（同键增删互相抵消）
pub fn apply_delta_in_memory_vecs(
    base_adds: &mut Vec<Quad>,
    base_deletes: &mut Vec<Quad>,
    new_adds: &[Quad],
    new_deletes: &[Quad],
) {
    let mut add_map: BTreeMap<String, Quad> = base_adds
        .drain(..)
        .map(|q| (CanonicalSnapshotView::quad_key_str(&q), q))
        .collect();
    let mut del_map: BTreeMap<String, Quad> = base_deletes
        .drain(..)
        .map(|q| (CanonicalSnapshotView::quad_key_str(&q), q))
        .collect();
    for q in new_adds {
        let clean = Quad::triple(q.s.clone(), q.p.clone(), q.o.clone());
        let k = CanonicalSnapshotView::quad_key_str(&clean);
        del_map.remove(&k);
        add_map.insert(k, clean);
    }
    for q in new_deletes {
        let clean = Quad::triple(q.s.clone(), q.p.clone(), q.o.clone());
        let k = CanonicalSnapshotView::quad_key_str(&clean);
        add_map.remove(&k);
        del_map.insert(k, clean);
    }
    *base_adds = add_map.into_values().collect();
    *base_deletes = del_map.into_values().collect();
}

/// 验证写增量合法性（禁写 `urn:rena:lo:*`/`urn:rena:sys:*`/`rmeta:` + 上限检查）
pub fn guard_delta_quads<D: Dataset>(
    runtime: &DatasetLoRuntime,
    adds: &[Quad],
    deletes: &[Quad],
    ptr: &str,
) -> LoResult<()> {
    let quota = runtime.quota_snapshot()?;
    if adds.len().saturating_add(deletes.len()) > quota.max_delta_quads_per_request {
        return Err(LoError::PayloadTooLarge(format!(
            "delta exceeds max {} quads per request",
            quota.max_delta_quads_per_request
        )));
    }
    let _ = std::marker::PhantomData::<D>;
    validate_user_delta_quads(adds, deletes, ptr)
}

/// 检查分支可写性并拦截对已过期分支的写入
pub fn ensure_branch_live<G: Graph>(
    runtime: &DatasetLoRuntime,
    snap: &G,
    name: &str,
    now_ms: u64,
) -> LoResult<BranchMeta> {
    let Some(meta) = read_branch_meta(snap, name)? else {
        if runtime.is_tombstoned(name)? || runtime.is_tombstoned(&format!("branch:{name}"))? {
            return Err(lo_conflict_err(
                "ref_expired",
                format!("branch '{name}' has expired"),
                "/ref",
            ));
        }
        return Err(LoError::NotFound(format!("branch '{name}' not found")));
    };
    if meta.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        return Err(lo_conflict_err(
            "ref_expired",
            format!("branch '{name}' has expired"),
            "/ref",
        ));
    }
    Ok(meta)
}
