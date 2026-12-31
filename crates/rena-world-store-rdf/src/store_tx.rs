//! CAS commit transactions (`commit_cas`, `commit_envelope`, `commit_delta_with_chassis`) for `RdfWorldStore<D>`.

use crate::branch_cow::write_cas_state_and_meta;
use crate::branch_gates::write_branch_gates_diff_in_tx;
use crate::branch_meta::CowBranchMeta;
use crate::branch_prov::{
    read_all_intent_records, write_intent_record, write_prov_commit, write_prov_merge_or_rebase,
};
use crate::branch_schema::{collect_branch_schema_quads, replace_branch_schema_anchor};
use crate::chassis_bridge::{finalize_branch_commit_with_chassis, RecordingTx};
use crate::ec_emit::{emit_ec_commit, replace_schema_inferred_graph};
use crate::graph_io::{write_cognition_assertions, write_events};
use crate::scratch::RdfWorldSnapshot;
use crate::shacl_gate::validate_state_and_observability_shacl;
use crate::shacl_mech::validate_mechanism_bundle_shacl;
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::build_recorded_intents;
use rena_world_spi::{
    events_graph_iri, BranchId, CanonizeStrategy, CommitReceipt, HeadDigest, IntentRecord,
    SpiError, SpiResult, StepReceiptMeta, WorldCommitEnvelope, WorldDelta,
};
use std::collections::BTreeMap;

pub(crate) enum CommitProvMode<'a> {
    Normal {
        intents: &'a [IntentRecord],
    },
    Canonize {
        source_branch: &'a BranchId,
        source_head: &'a HeadDigest,
        source_snapshot_iri: Option<&'a str>,
        strategy: CanonizeStrategy,
        appended_intents: &'a [IntentRecord],
    },
}

pub(crate) fn commit_envelope_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    expected_head: &HeadDigest,
    envelope: &WorldCommitEnvelope,
) -> SpiResult<CommitReceipt>
where
    D::G: Send + Sync,
{
    if envelope.trigger_webhooks {
        return Err(SpiError::PolicyError(
            "world commit envelope forbids webhook emission (0 webhook invariant)".into(),
        ));
    }
    let single: Vec<IntentRecord> = envelope.intent.iter().cloned().collect();
    commit_delta_with_chassis_tx(
        store,
        expected_head,
        &envelope.delta,
        &envelope.receipt_meta,
        CommitProvMode::Normal { intents: &single },
        envelope.anchored_at.as_deref(),
    )
}

pub(crate) fn commit_cas_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    expected_head: &HeadDigest,
    delta: &WorldDelta,
    receipt_meta: &StepReceiptMeta,
) -> SpiResult<CommitReceipt>
where
    D::G: Send + Sync,
{
    let env = WorldCommitEnvelope::from_delta(delta.clone(), receipt_meta.clone());
    commit_envelope_tx(store, expected_head, &env)
}

pub(crate) fn commit_delta_with_chassis_tx<D: Dataset + Send + Sync + 'static>(
    store: &RdfWorldStore<D>,
    expected_head: &HeadDigest,
    delta: &WorldDelta,
    receipt_meta: &StepReceiptMeta,
    prov_mode: CommitProvMode<'_>,
    anchored_at: Option<&str>,
) -> SpiResult<CommitReceipt>
where
    D::G: Send + Sync,
{
    let _guard = store
        .cas_lock
        .lock()
        .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
    let g = store.graph()?;
    let (meta, mut snap) =
        store.load_snapshot_with_meta_on_graph(&g, &delta.world_id, &delta.branch_id)?;
    if &snap.head_digest != expected_head {
        return Err(SpiError::CasConflict {
            expected: expected_head.clone(),
            actual: snap.head_digest.clone(),
        });
    }
    let old_mech_quads = if delta.updated_mechanisms.is_some() {
        collect_branch_schema_quads(&g, &delta.world_id, &delta.branch_id)
    } else {
        Vec::new()
    };
    let before_gates = snap.write_gates.clone();
    let previous_head = snap.head_digest.clone();
    snap.apply_delta(delta)?;
    if let Some(ref mech) = delta.updated_mechanisms {
        validate_mechanism_bundle_shacl(&g, &delta.world_id, &delta.branch_id, mech)?;
    }
    validate_state_and_observability_shacl(
        &g,
        &delta.world_id,
        &snap.triples,
        snap.mechanisms.as_deref(),
        &snap.prefixes,
    )?;

    let mut tx = store
        .dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let receipt = apply_world_delta_in_locked_tx(
        &g,
        tx.as_mut(),
        &meta,
        &snap,
        &old_mech_quads,
        &before_gates,
        &previous_head,
        delta,
        receipt_meta,
        prov_mode,
        anchored_at,
    )?;
    drop(g);
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    if let (true, Some(arc), Some(d)) = (
        delta.updated_mechanisms.is_some(),
        snap.mechanisms,
        snap.schema_digest,
    ) {
        store.put_schema_cache(d, arc)?;
    }
    Ok(receipt)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_world_delta_in_locked_tx<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    meta: &CowBranchMeta,
    snap: &RdfWorldSnapshot,
    old_mech_quads: &[Quad],
    before_gates: &BTreeMap<rena_world_spi::WriteGateKey, rena_world_spi::WriteGate>,
    previous_head: &HeadDigest,
    delta: &WorldDelta,
    receipt_meta: &StepReceiptMeta,
    prov_mode: CommitProvMode<'_>,
    anchored_at: Option<&str>,
) -> SpiResult<CommitReceipt> {
    let existing_intents = read_all_intent_records(g, &delta.world_id, &delta.branch_id)?;
    let mut next_intent_seq = existing_intents.last().map_or(1, |r| r.seq + 1);
    let new_head = snap.head_digest.clone();
    let new_time = snap.current_time;
    let events_gn = NamedNode::new(events_graph_iri(&delta.world_id, &delta.branch_id));

    let raw_ops = {
        let mut rec_tx = RecordingTx::new(g, tx);
        let mut new_schema_digest = meta.schema_digest;
        if let Some(bundle) = &delta.updated_mechanisms {
            let (d, _) = replace_branch_schema_anchor(
                old_mech_quads,
                &mut rec_tx,
                &delta.world_id,
                &delta.branch_id,
                bundle,
            )?;
            new_schema_digest = Some(d);
        }
        let prov_schema_digest = new_schema_digest.or(snap.schema_digest);
        let (new_snap_iri, intents_to_write): (String, &[IntentRecord]) = match prov_mode {
            CommitProvMode::Normal { intents } => {
                let iri = write_prov_commit(
                    &mut rec_tx,
                    meta,
                    previous_head,
                    &new_head,
                    delta.updated_mechanisms.is_some(),
                    prov_schema_digest,
                    receipt_meta,
                )?;
                (iri, intents)
            }
            CommitProvMode::Canonize {
                source_branch,
                source_head,
                source_snapshot_iri,
                strategy,
                appended_intents,
            } => {
                let iri = write_prov_merge_or_rebase(
                    &mut rec_tx,
                    meta,
                    previous_head,
                    &new_head,
                    source_branch,
                    source_head,
                    source_snapshot_iri,
                    strategy,
                    prov_schema_digest,
                    receipt_meta,
                )?;
                (iri, appended_intents)
            }
        };
        write_cas_state_and_meta(
            g,
            &mut rec_tx,
            meta,
            &delta.quad_deletes,
            &delta.quad_inserts,
            &delta.threshold_updates,
            new_time,
            &new_head,
            Some(new_snap_iri),
            new_schema_digest,
        )?;
        write_branch_gates_diff_in_tx(
            &mut rec_tx,
            &delta.world_id,
            &delta.branch_id,
            before_gates,
            &snap.write_gates,
        )?;
        if !delta.quad_inserts.is_empty() {
            crate::quarantine_codec::reconcile_quarantine_quads_in_tx(
                g,
                &mut rec_tx,
                &delta.world_id,
                &delta.branch_id,
                &delta.quad_inserts,
            )?;
        }
        write_cognition_assertions(
            &mut rec_tx,
            &delta.world_id,
            &delta.branch_id,
            &delta.cognition_adds,
        )?;
        write_events(
            &mut rec_tx,
            &delta.world_id,
            &delta.branch_id,
            &events_gn,
            &snap.prefixes,
            &delta.events,
            Some(&new_head),
        )?;
        for mut stamped in build_recorded_intents(delta, receipt_meta, intents_to_write) {
            stamped.seq = next_intent_seq;
            next_intent_seq += 1;
            write_intent_record(&mut rec_tx, &delta.world_id, &delta.branch_id, &stamped)?;
        }
        emit_ec_commit(
            &mut rec_tx,
            &delta.world_id,
            &delta.branch_id,
            &new_head,
            new_time,
            &delta.quad_deletes,
            &delta.quad_inserts,
            &delta.events,
            snap.mechanisms.as_deref(),
        )?;
        if let Some(ref inf_quads) = delta.schema_inferred_quads {
            replace_schema_inferred_graph(
                g,
                &mut rec_tx,
                &delta.world_id,
                &delta.branch_id,
                inf_quads,
            )?;
        }
        rec_tx.ops
    };
    let exec_id = finalize_branch_commit_with_chassis(
        g,
        tx,
        &delta.world_id,
        &delta.branch_id,
        &raw_ops,
        receipt_meta.actor.as_deref(),
        anchored_at,
    )?;
    Ok(CommitReceipt {
        world_id: delta.world_id.clone(),
        branch_id: delta.branch_id.clone(),
        previous_head: previous_head.clone(),
        new_head,
        committed_time: new_time,
        events_committed: delta.events.len(),
        exec_id: Some(exec_id),
    })
}
