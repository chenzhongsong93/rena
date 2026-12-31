//! Branch lifecycle write transactions (`init`, `fork`) extracted from `store_tx` to satisfy size gates.

use crate::branch_meta::{freeze_parent_meta, write_cow_meta, CowBranchMeta};
use crate::branch_proposals::clear_branch_proposals_raw;
use crate::branch_prov::{
    branch_genesis_from_parts, write_branch_genesis, write_prov_fork, write_prov_init,
};
use crate::branch_schema::{compute_schema_digest, write_branch_schema_anchor};
use crate::codec::{
    compute_canonical_head, encode_prefix_quads, encode_threshold_quads, parse_turtle_world,
};
use crate::ec_emit::{copy_named_graph_on_fork, emit_ec_init};
use crate::graph_io::{write_cognition_assertions, write_events};
use crate::shacl_gate::validate_state_and_observability_shacl;
use crate::shacl_mech::validate_mechanism_bundle_shacl;
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::{
    branch_ec_graph_iri, branch_meta_graph_iri, branch_schema_inferred_graph_iri, events_graph_iri,
    schema_graph_iri, state_graph_iri, BranchId, HeadDigest, MechanismBundle, SpiError, SpiResult,
    WorldId, PROV_NS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
pub(crate) fn init_branch_tx<D: Dataset>(
    store: &RdfWorldStore<D>,
    world_id: &str,
    branch_id: &str,
    ttl_bytes: &[u8],
    mechanisms: Option<MechanismBundle>,
    base_ns: &str,
    prefix: &str,
    inherit_default_graph: bool,
) -> SpiResult<HeadDigest> {
    let mech_entry = match mechanisms {
        Some(m) => {
            let (digest, _) = compute_schema_digest(&m)?;
            Some((Arc::new(m), digest))
        }
        None => None,
    };
    let schema_digest_opt = mech_entry.as_ref().map(|(_, d)| *d);

    let quota = store.quota_policy()?;
    if ttl_bytes.len() > quota.max_payload_bytes {
        return Err(SpiError::PayloadTooLarge(format!(
            "branch init Turtle payload ({} bytes) exceeds limit ({} bytes)",
            ttl_bytes.len(),
            quota.max_payload_bytes
        )));
    }

    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let mut parsed = parse_turtle_world(ttl_bytes)?;
    parsed.prefixes.insert("prov", PROV_NS);
    if !prefix.is_empty() && !base_ns.is_empty() && !parsed.prefixes.prefixes.contains_key(prefix) {
        parsed.prefixes.insert(prefix, base_ns);
    }

    let schema_gn = NamedNode::new(schema_graph_iri(world_id));
    let state_gn = NamedNode::new(state_graph_iri(world_id, branch_id));
    let events_gn = NamedNode::new(events_graph_iri(world_id, branch_id));
    let meta_gn = NamedNode::new(branch_meta_graph_iri(world_id, branch_id));

    let raw_triples: BTreeSet<_> = parsed.state_triples.iter().cloned().collect();
    let g = store.graph()?;
    let mut head_triples = raw_triples.clone();
    if inherit_default_graph {
        for q in g.quads(None, None, None) {
            if !crate::branch_cow::is_world_branch_internal_quad(world_id, &q.s, &q.p) {
                head_triples.insert((q.s, q.p, q.o));
            }
        }
    }
    if let Some((ref arc, _)) = mech_entry {
        validate_mechanism_bundle_shacl(&g, world_id, branch_id, arc.as_ref())?;
    }
    let head = compute_canonical_head(
        world_id,
        branch_id,
        0.0,
        &head_triples,
        &parsed.assertions_by_actor,
        &[],
        &BTreeMap::new(),
        schema_digest_opt,
        &[],
    );
    validate_state_and_observability_shacl(
        &g,
        world_id,
        &head_triples,
        mech_entry.as_ref().map(|(a, _)| a.as_ref()),
        &parsed.prefixes,
    )?;
    let existing_meta: Vec<Quad> = g.quads_in_graph(&meta_gn, None, None, None).collect();
    let branches = crate::branch_cow::list_world_branch_names(&g, world_id);
    if !branches.iter().any(|b| b == branch_id) && branches.len() >= quota.max_branches_per_dataset
    {
        return Err(SpiError::QuotaExceeded(format!(
            "world '{world_id}' branch count ({}) reached max_branches_per_dataset ({})",
            branches.len(),
            quota.max_branches_per_dataset
        )));
    }
    drop(g);

    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let _ = tx.create_graph(&schema_gn);
    let _ = tx.create_graph(&state_gn);
    let _ = tx.create_graph(&events_gn);
    let _ = tx.create_graph(&meta_gn);

    for q in encode_prefix_quads(world_id, &schema_gn, &parsed.prefixes) {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    for (s, p, o) in &raw_triples {
        tx.insert(&Quad {
            g: Some(state_gn.clone()),
            s: s.clone(),
            p: p.clone(),
            o: o.clone(),
        })
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    let snap_iri = write_prov_init(
        tx.as_mut(),
        world_id,
        branch_id,
        &events_gn,
        &head,
        schema_digest_opt,
    )?;
    let meta = CowBranchMeta {
        world_id: world_id.to_string(),
        branch_id: branch_id.to_string(),
        base_ns: base_ns.to_string(),
        prefix: prefix.to_string(),
        parent_branch: None,
        fork_base_head: None,
        fork_base_snapshot_iri: None,
        base_state_graph: state_gn.0.clone(),
        state_frozen: false,
        inherits_default_graph: inherit_default_graph,
        current_time: 0.0,
        head_digest: head.clone(),
        head_snapshot_iri: Some(snap_iri),
        schema_digest: schema_digest_opt,
        schema_digest_malformed: false,
        is_legacy_state_meta: false,
        thresholds: BTreeMap::new(),
    };
    write_cow_meta(tx.as_mut(), &existing_meta, &meta)?;
    write_cognition_assertions(
        tx.as_mut(),
        world_id,
        branch_id,
        parsed.assertions_by_actor.values().flatten(),
    )?;
    if let Some((ref arc, _)) = mech_entry {
        write_branch_schema_anchor(tx.as_mut(), world_id, branch_id, arc)?;
    }
    emit_ec_init(
        tx.as_mut(),
        world_id,
        branch_id,
        &head_triples,
        mech_entry.as_ref().map(|(arc, _)| arc.as_ref()),
    )?;
    let genesis = branch_genesis_from_parts(
        0.0,
        &head_triples,
        parsed.assertions_by_actor.values().flatten(),
        &[],
    );
    write_branch_genesis(tx.as_mut(), world_id, branch_id, &genesis)?;
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    if let Some((arc, digest)) = mech_entry {
        store.put_schema_cache(digest, arc)?;
    }
    Ok(head)
}

pub(crate) fn fork_branch_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    world: &WorldId,
    from_branch: &BranchId,
    new_branch: &BranchId,
) -> SpiResult<HeadDigest>
where
    D::G: Send + Sync,
{
    let quota = store.quota_policy()?;
    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let g = store.graph()?;
    let (src_meta, src) = store.load_snapshot_with_meta_on_graph(&g, world, from_branch)?;
    let branches = crate::branch_cow::list_world_branch_names(&g, world);
    if !branches.iter().any(|b| b == new_branch) && branches.len() >= quota.max_branches_per_dataset
    {
        return Err(SpiError::QuotaExceeded(format!(
            "world '{world}' branch count ({}) reached max_branches_per_dataset ({})",
            branches.len(),
            quota.max_branches_per_dataset
        )));
    }
    let src_gates: Vec<_> = src.write_gates.values().cloned().collect();
    let new_head = compute_canonical_head(
        world,
        new_branch,
        src.current_time,
        &src.triples,
        &src.cognition,
        &src.events,
        &src.thresholds,
        src.schema_digest,
        &src_gates,
    );
    let new_events_gn = NamedNode::new(events_graph_iri(world, new_branch));
    let new_meta_gn = NamedNode::new(branch_meta_graph_iri(world, new_branch));

    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    freeze_parent_meta(&g, tx.as_mut(), &src_meta)?;
    let _ = tx.create_graph(&new_events_gn);
    let _ = tx.create_graph(&new_meta_gn);

    let mut written_schema = None;
    if let Some(ref arc) = src.mechanisms {
        let (d, _) = write_branch_schema_anchor(tx.as_mut(), world, new_branch, arc)?;
        written_schema = Some((Arc::clone(arc), d));
    }
    let new_schema_digest = written_schema.as_ref().map(|(_, d)| *d);
    let new_snap_iri = write_prov_fork(
        tx.as_mut(),
        world,
        from_branch,
        new_branch,
        &new_events_gn,
        src_meta.head_snapshot_iri.as_deref(),
        &new_head,
        new_schema_digest,
    )?;
    let new_meta = CowBranchMeta {
        world_id: world.clone(),
        branch_id: new_branch.clone(),
        base_ns: src_meta.base_ns,
        prefix: src_meta.prefix,
        parent_branch: Some(from_branch.clone()),
        fork_base_head: Some(src.head_digest.clone()),
        fork_base_snapshot_iri: src_meta.head_snapshot_iri.clone(),
        base_state_graph: src_meta.base_state_graph,
        state_frozen: true,
        inherits_default_graph: src_meta.inherits_default_graph,
        current_time: src.current_time,
        head_digest: new_head.clone(),
        head_snapshot_iri: Some(new_snap_iri),
        schema_digest: new_schema_digest,
        schema_digest_malformed: false,
        is_legacy_state_meta: false,
        thresholds: src.thresholds.clone(),
    };
    write_cow_meta(tx.as_mut(), &[], &new_meta)?;
    for (tid, st) in &src.thresholds {
        for q in encode_threshold_quads(world, new_branch, &new_meta_gn, tid, st) {
            tx.insert(&q)
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
    }
    crate::branch_cow::copy_patch_graphs_on_fork(&g, tx.as_mut(), world, from_branch, new_branch)?;
    copy_named_graph_on_fork(
        &g,
        tx.as_mut(),
        &branch_ec_graph_iri(world, from_branch),
        &branch_ec_graph_iri(world, new_branch),
    )?;
    copy_named_graph_on_fork(
        &g,
        tx.as_mut(),
        &branch_schema_inferred_graph_iri(world, from_branch),
        &branch_schema_inferred_graph_iri(world, new_branch),
    )?;
    write_cognition_assertions(
        tx.as_mut(),
        world,
        new_branch,
        src.cognition.values().flatten(),
    )?;
    write_events(
        tx.as_mut(),
        world,
        new_branch,
        &new_events_gn,
        &src.prefixes,
        &src.events,
        None,
    )?;
    clear_branch_proposals_raw(&g, tx.as_mut(), world, new_branch)?;
    let fallback_gen = branch_genesis_from_parts(
        src.current_time,
        &src.triples,
        src.cognition.values().flatten(),
        &src_gates,
    );
    crate::branch_prov::copy_branch_replay_prov(
        &g,
        tx.as_mut(),
        world,
        from_branch,
        new_branch,
        &fallback_gen,
    )?;
    drop(g);
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    if let Some((arc, digest)) = written_schema {
        store.put_schema_cache(digest, arc)?;
    }
    Ok(new_head)
}
