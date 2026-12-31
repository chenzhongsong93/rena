//! Single-hop CoW `(Adds, Deletes)` branch overlay arithmetic, CAS delta writes, and safe GC.

use crate::branch_meta::{load_cow_meta, write_cow_meta, CowBranchMeta};
use crate::branch_schema::collect_branch_schema_quads;
use crate::codec::{
    branch_meta_subject, encode_threshold_quads, is_internal_meta_quad, term_identity,
    threshold_prefix,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_adds_graph_iri, branch_deletes_graph_iri, branch_meta_graph_iri,
    branch_schema_graph_iri, events_graph_iri, state_graph_iri, SpiError, SpiResult,
    ThresholdState, WORLD_NS,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub(crate) type TripleSet = BTreeSet<(Term, NamedNode, Term)>;

pub(crate) fn is_world_branch_internal_quad(world: &str, s: &Term, p: &NamedNode) -> bool {
    let prefix = format!("urn:rena:world:{world}:branch:");
    is_world_branch_internal_quad_with_prefix(&prefix, s, p)
}

pub(crate) fn is_world_branch_internal_quad_with_prefix(
    branch_prefix: &str,
    s: &Term,
    p: &NamedNode,
) -> bool {
    if p.0.starts_with(WORLD_NS) {
        return true;
    }
    if let Term::NamedNode(n) = s {
        if let Some(tail) = n.0.strip_prefix(branch_prefix) {
            return tail.ends_with(":meta") || tail.contains(":threshold:");
        }
    }
    false
}

pub(crate) fn collect_graph_triples<G: Graph>(g: &G, graph_iri: &str, world: &str) -> TripleSet {
    let gn = NamedNode::new(graph_iri);
    let prefix = format!("urn:rena:world:{world}:branch:");
    g.quads_in_graph(&gn, None, None, None)
        .filter(|q| !is_world_branch_internal_quad_with_prefix(&prefix, &q.s, &q.p))
        .map(|q| (q.s, q.p, q.o))
        .collect()
}

pub(crate) fn collect_base_triples<G: Graph>(g: &G, meta: &CowBranchMeta) -> TripleSet {
    let mut set = collect_graph_triples(g, &meta.base_state_graph, &meta.world_id);
    if meta.inherits_default_graph {
        let prefix = format!("urn:rena:world:{}:branch:", meta.world_id);
        for q in g.quads(None, None, None) {
            if !is_world_branch_internal_quad_with_prefix(&prefix, &q.s, &q.p) {
                set.insert((q.s, q.p, q.o));
            }
        }
    }
    set
}

pub(crate) fn effective_state_quads<G: Graph>(g: &G, meta: &CowBranchMeta) -> SpiResult<Vec<Quad>> {
    let prefix = format!("urn:rena:world:{}:branch:", meta.world_id);
    let base_gn = NamedNode::new(&meta.base_state_graph);
    let dels_gn = NamedNode::new(branch_deletes_graph_iri(&meta.world_id, &meta.branch_id));
    let adds_gn = NamedNode::new(branch_adds_graph_iri(&meta.world_id, &meta.branch_id));
    let has_dels = g
        .quads_in_graph(&dels_gn, None, None, None)
        .next()
        .is_some();
    let has_adds = g
        .quads_in_graph(&adds_gn, None, None, None)
        .next()
        .is_some();
    if !meta.inherits_default_graph && !has_dels && !has_adds {
        return Ok(g
            .quads_in_graph(&base_gn, None, None, None)
            .filter(|q| !is_world_branch_internal_quad_with_prefix(&prefix, &q.s, &q.p))
            .map(|q| Quad::triple(q.s, q.p, q.o))
            .collect());
    }
    let mut triples: HashSet<(Term, NamedNode, Term)> = g
        .quads_in_graph(&base_gn, None, None, None)
        .filter(|q| !is_world_branch_internal_quad_with_prefix(&prefix, &q.s, &q.p))
        .map(|q| (q.s, q.p, q.o))
        .collect();
    if meta.inherits_default_graph {
        for q in g.quads(None, None, None) {
            if !is_world_branch_internal_quad_with_prefix(&prefix, &q.s, &q.p) {
                triples.insert((q.s, q.p, q.o));
            }
        }
    }
    if has_dels {
        for q in g.quads_in_graph(&dels_gn, None, None, None) {
            triples.remove(&(q.s, q.p, q.o));
        }
    }
    if has_adds {
        for q in g.quads_in_graph(&adds_gn, None, None, None) {
            triples.insert((q.s, q.p, q.o));
        }
    }
    Ok(triples
        .into_iter()
        .map(|(s, p, o)| Quad::triple(s, p, o))
        .collect())
}

pub(crate) fn effective_state_triples<G: Graph>(
    g: &G,
    meta: &CowBranchMeta,
) -> SpiResult<TripleSet> {
    let mut triples = collect_base_triples(g, meta);
    let dels_gn = NamedNode::new(branch_deletes_graph_iri(&meta.world_id, &meta.branch_id));
    for q in g.quads_in_graph(&dels_gn, None, None, None) {
        triples.remove(&(q.s, q.p, q.o));
    }
    let adds_gn = NamedNode::new(branch_adds_graph_iri(&meta.world_id, &meta.branch_id));
    for q in g.quads_in_graph(&adds_gn, None, None, None) {
        triples.insert((q.s, q.p, q.o));
    }
    Ok(triples)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_cas_state_and_meta<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    meta: &CowBranchMeta,
    deletes: &[Quad],
    inserts: &[Quad],
    threshold_updates: &BTreeMap<String, ThresholdState>,
    new_time: f64,
    new_head: &str,
    new_head_snapshot_iri: Option<String>,
    new_schema_digest: Option<[u8; 32]>,
) -> SpiResult<()> {
    let adds_gn = NamedNode::new(branch_adds_graph_iri(&meta.world_id, &meta.branch_id));
    let dels_gn = NamedNode::new(branch_deletes_graph_iri(&meta.world_id, &meta.branch_id));
    let state_gn = NamedNode::new(state_graph_iri(&meta.world_id, &meta.branch_id));

    if !meta.state_frozen && meta.base_state_graph == state_gn.0 {
        for q in deletes {
            let rm_state = Quad {
                g: Some(state_gn.clone()),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            };
            tx.remove(&rm_state)
                .map_err(|e| SpiError::Storage(e.to_string()))?;
            let _ = tx.remove(&Quad {
                g: Some(adds_gn.clone()),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            });
            if meta.inherits_default_graph
                && g.quads(Some(&q.s), Some(&q.p), Some(&q.o)).next().is_some()
            {
                let _ = tx.create_graph(&dels_gn);
                let del_q = Quad {
                    g: Some(dels_gn.clone()),
                    s: q.s.clone(),
                    p: q.p.clone(),
                    o: q.o.clone(),
                };
                tx.insert(&del_q)
                    .map_err(|e| SpiError::Storage(e.to_string()))?;
            }
        }
        for q in inserts {
            let _ = tx.remove(&Quad {
                g: Some(dels_gn.clone()),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            });
            let ins_q = Quad {
                g: Some(state_gn.clone()),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            };
            tx.insert(&ins_q)
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
    } else {
        let base_set = collect_base_triples(g, meta);
        let old_adds: TripleSet = g
            .quads_in_graph(&adds_gn, None, None, None)
            .map(|q| (q.s, q.p, q.o))
            .collect();
        let old_dels: TripleSet = g
            .quads_in_graph(&dels_gn, None, None, None)
            .map(|q| (q.s, q.p, q.o))
            .collect();
        let mut new_adds = old_adds.clone();
        let mut new_dels = old_dels.clone();

        for q in deletes {
            let t = (q.s.clone(), q.p.clone(), q.o.clone());
            new_adds.remove(&t);
            if base_set.contains(&t) {
                new_dels.insert(t);
            }
        }
        for q in inserts {
            let t = (q.s.clone(), q.p.clone(), q.o.clone());
            new_dels.remove(&t);
            if !base_set.contains(&t) {
                new_adds.insert(t);
            }
        }
        sync_triple_diff(tx, &adds_gn, &old_adds, &new_adds)?;
        sync_triple_diff(tx, &dels_gn, &old_dels, &new_dels)?;
    }

    let meta_gn = NamedNode::new(branch_meta_graph_iri(&meta.world_id, &meta.branch_id));
    let existing_meta: Vec<Quad> = if meta.is_legacy_state_meta {
        let legacy_quads: Vec<Quad> = g.quads_in_graph(&state_gn, None, None, None).collect();
        let meta_subj = branch_meta_subject(&meta.world_id, &meta.branch_id);
        let th_prefix = threshold_prefix(&meta.world_id, &meta.branch_id);
        for q in &legacy_quads {
            if is_internal_meta_quad(&meta.world_id, &meta.branch_id, &q.s, &q.p)
                && (q.s == meta_subj || term_identity(&q.s).starts_with(&th_prefix))
            {
                let _ = tx.remove(q);
            }
        }
        Vec::new()
    } else {
        g.quads_in_graph(&meta_gn, None, None, None).collect()
    };

    let mut updated = meta.clone();
    updated.current_time = new_time;
    updated.head_digest = new_head.to_string();
    updated.head_snapshot_iri = new_head_snapshot_iri;
    updated.schema_digest = new_schema_digest;
    updated.is_legacy_state_meta = false;
    write_cow_meta(tx, &existing_meta, &updated)?;

    if meta.is_legacy_state_meta {
        for (tid, st) in &meta.thresholds {
            if !threshold_updates.contains_key(tid) {
                for q in encode_threshold_quads(&meta.world_id, &meta.branch_id, &meta_gn, tid, st)
                {
                    tx.insert(&q)
                        .map_err(|e| SpiError::Storage(e.to_string()))?;
                }
            }
        }
    }
    for (tid, new_st) in threshold_updates {
        if let Some(old_st) = meta.thresholds.get(tid) {
            for q in encode_threshold_quads(&meta.world_id, &meta.branch_id, &meta_gn, tid, old_st)
            {
                let _ = tx.remove(&q);
            }
        }
        for q in encode_threshold_quads(&meta.world_id, &meta.branch_id, &meta_gn, tid, new_st) {
            tx.insert(&q)
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
    }
    Ok(())
}

fn sync_triple_diff(
    tx: &mut dyn WriteTx,
    gn: &NamedNode,
    old_set: &TripleSet,
    new_set: &TripleSet,
) -> SpiResult<()> {
    if !new_set.is_empty() {
        let _ = tx.create_graph(gn);
    }
    for (s, p, o) in old_set.difference(new_set) {
        let q = Quad {
            g: Some(gn.clone()),
            s: s.clone(),
            p: p.clone(),
            o: o.clone(),
        };
        tx.remove(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    for (s, p, o) in new_set.difference(old_set) {
        let q = Quad {
            g: Some(gn.clone()),
            s: s.clone(),
            p: p.clone(),
            o: o.clone(),
        };
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    if new_set.is_empty() {
        let _ = tx.drop_graph(gn);
    }
    Ok(())
}

pub(crate) fn copy_patch_graphs_on_fork<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    from_branch: &str,
    new_branch: &str,
) -> SpiResult<()> {
    for (old_iri, new_iri) in [
        (
            branch_adds_graph_iri(world, from_branch),
            branch_adds_graph_iri(world, new_branch),
        ),
        (
            branch_deletes_graph_iri(world, from_branch),
            branch_deletes_graph_iri(world, new_branch),
        ),
        (
            crate::alias::branch_aliases_graph_iri(world, from_branch),
            crate::alias::branch_aliases_graph_iri(world, new_branch),
        ),
        (
            crate::quarantine::branch_quarantine_graph_iri(world, from_branch),
            crate::quarantine::branch_quarantine_graph_iri(world, new_branch),
        ),
        (
            rena_world_spi::branch_gates_graph_iri(world, from_branch),
            rena_world_spi::branch_gates_graph_iri(world, new_branch),
        ),
    ] {
        let old_gn = NamedNode::new(old_iri);
        let new_gn = NamedNode::new(new_iri);
        let quads: Vec<Quad> = g.quads_in_graph(&old_gn, None, None, None).collect();
        if !quads.is_empty() {
            let _ = tx.create_graph(&new_gn);
            for mut q in quads {
                q.g = Some(new_gn.clone());
                tx.insert(&q)
                    .map_err(|e| SpiError::Storage(e.to_string()))?;
            }
        }
    }
    Ok(())
}

pub(crate) fn list_world_branch_names<G: Graph>(g: &G, world: &str) -> Vec<String> {
    let prefix = format!("urn:rena:world:{world}:branch:");
    let mut names = BTreeSet::new();
    for ng in g.named_graphs() {
        if let Some(rest) = ng.0.strip_prefix(&prefix) {
            if let Some(b) = rest.strip_suffix(":meta") {
                if !b.is_empty() && !b.contains(':') && g.graph_nonempty(&ng) == Some(true) {
                    names.insert(b.to_string());
                }
            } else if let Some(b) = rest.strip_suffix(":state") {
                if !b.is_empty() && !b.contains(':') {
                    let meta_subj = branch_meta_subject(world, b);
                    if g.quads_in_graph(&ng, Some(&meta_subj), None, None)
                        .next()
                        .is_some()
                    {
                        names.insert(b.to_string());
                    }
                }
            }
        }
    }
    names.into_iter().collect()
}

pub(crate) fn drop_branch_graphs<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    meta: &CowBranchMeta,
) -> SpiResult<()> {
    let mut referenced_bases = BTreeSet::new();
    for other in list_world_branch_names(g, world) {
        if other != branch {
            if let Ok(other_meta) = load_cow_meta(g, world, &other) {
                referenced_bases.insert(other_meta.base_state_graph);
            }
        }
    }
    let own_state = state_graph_iri(world, branch);
    let mut candidates = vec![
        branch_meta_graph_iri(world, branch),
        branch_adds_graph_iri(world, branch),
        branch_deletes_graph_iri(world, branch),
        events_graph_iri(world, branch),
        branch_schema_graph_iri(world, branch),
        rena_world_spi::branch_ec_graph_iri(world, branch),
        rena_world_spi::branch_schema_inferred_graph_iri(world, branch),
        crate::quarantine::branch_quarantine_graph_iri(world, branch),
        crate::alias::branch_aliases_graph_iri(world, branch),
        rena_world_spi::branch_gates_graph_iri(world, branch),
        rena_world_spi::branch_proposals_graph_iri(world, branch),
    ];
    if !referenced_bases.contains(&own_state) {
        candidates.push(own_state.clone());
    }
    if meta.base_state_graph != own_state && !referenced_bases.contains(&meta.base_state_graph) {
        candidates.push(meta.base_state_graph.clone());
    }
    let cog_prefix = format!("urn:rena:world:{world}:branch:{branch}:cognition:");
    let all_graphs: Vec<NamedNode> = g.named_graphs().collect();
    for ng in all_graphs {
        if ng.0.starts_with(&cog_prefix) || candidates.iter().any(|c| c == &ng.0) {
            for q in g.quads_in_graph(&ng, None, None, None) {
                let _ = tx.remove(&q);
            }
            let _ = tx.drop_graph(&ng);
        }
    }
    for q in collect_branch_schema_quads(g, world, branch) {
        let _ = tx.remove(&q);
    }
    Ok(())
}
