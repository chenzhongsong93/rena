//! `LoEvolveService` 辅助函数：RDF 字面量转换、幂等性、窗口校验与谓词槽位清理。

use crate::solver_registry::SolverRegistry;
use rena_lo_ledger::LedgerRdfStore;
use rena_lo_spi::{
    lo_bad_req, lo_conflict_err, EvolveRequestDto, EvolveResponseDto, JsonTerm, LoError, LoRef,
    LoResult, LO_SYS_IDEMPOTENCY_DIGEST, LO_SYS_IDEMPOTENCY_KEY, LO_SYS_IDEMPOTENCY_RESULT_JSON,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use sha2::{Digest, Sha256};

pub(crate) fn json_term_to_rdf(t: &JsonTerm) -> LoResult<Term> {
    if matches!(t, JsonTerm::Triple { .. }) {
        return Err(lo_bad_req(
            "/schedule_events",
            "unsupported_nested_term",
            "SetProperty does not accept raw nested triple terms here",
            "IRI, blank node, or literal",
        ));
    }
    t.to_rdf_term().map_err(|msg| {
        lo_bad_req(
            "/schedule_events",
            "invalid_json_term",
            msg,
            "valid RDF term",
        )
    })
}

pub(crate) fn sha256_req(req: &EvolveRequestDto) -> String {
    let bytes = serde_json::to_vec(req).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn idem_subject(key: &str) -> String {
    format!("urn:rena:lo:idem:{key}")
}

pub(crate) fn check_idempotency<G: Graph>(
    snap: &G,
    graph_iri: &str,
    key: &str,
    req_digest: &str,
) -> LoResult<Option<EvolveResponseDto>> {
    let g_nn = NamedNode::new(graph_iri);
    let subj = Term::NamedNode(NamedNode::new(idem_subject(key)));
    let mut stored_digest = None;
    let mut stored_json = None;
    for q in snap.quads_in_graph(&g_nn, Some(&subj), None, None) {
        match q.p.0.as_str() {
            LO_SYS_IDEMPOTENCY_DIGEST => stored_digest = rena_lo_ops::parse_str_term(&q.o),
            LO_SYS_IDEMPOTENCY_RESULT_JSON => stored_json = rena_lo_ops::parse_str_term(&q.o),
            _ => {}
        }
    }
    if let Some(d) = stored_digest {
        if d != req_digest {
            return Err(lo_conflict_err(
                "idempotency_payload_mismatch",
                format!(
                    "idempotency_key '{key}' was already used with a different request payload"
                ),
                "/idempotency_key",
            ));
        }
        if let Some(raw) = stored_json {
            let resp: EvolveResponseDto = serde_json::from_str(&raw)
                .map_err(|e| LoError::Storage(format!("corrupt idempotency record: {e}")))?;
            return Ok(Some(resp));
        }
    }
    Ok(None)
}

pub(crate) fn idempotency_quads(
    key: &str,
    digest: &str,
    resp: &EvolveResponseDto,
) -> LoResult<Vec<Quad>> {
    let subj = Term::NamedNode(NamedNode::new(idem_subject(key)));
    let json = serde_json::to_string(resp).map_err(|e| LoError::Storage(e.to_string()))?;
    Ok(vec![
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_IDEMPOTENCY_KEY),
            rena_lo_ops::str_lit(key),
        ),
        Quad::triple(
            subj.clone(),
            NamedNode::new(LO_SYS_IDEMPOTENCY_DIGEST),
            rena_lo_ops::str_lit(digest),
        ),
        Quad::triple(
            subj,
            NamedNode::new(LO_SYS_IDEMPOTENCY_RESULT_JSON),
            rena_lo_ops::str_lit(&json),
        ),
    ])
}

pub(crate) fn validate_horizon(req: &EvolveRequestDto, registry: &SolverRegistry) -> LoResult<()> {
    let h = &req.horizon;
    if registry.get(&h.ode_solver_id).is_none() {
        return Err(LoError::Structured {
            status: 422,
            code: "unknown_solver".into(),
            message: format!("solver '{}' is not registered", h.ode_solver_id),
            details: serde_json::json!({ "pointer": "/horizon/ode_solver_id" }),
        });
    }
    if !h.advance_sim_time.is_finite() || h.advance_sim_time < 0.0 {
        return Err(lo_bad_req(
            "/horizon/advance_sim_time",
            "non_finite_sim_time",
            "advance_sim_time must be finite >= 0.0",
            "finite number >= 0.0",
        ));
    }
    if !h.integration_dt.is_finite() || h.integration_dt <= 0.0 {
        return Err(lo_bad_req(
            "/horizon/integration_dt",
            "invalid_request_field",
            "integration_dt must be finite > 0.0",
            "finite number > 0.0",
        ));
    }
    if let Some(c) = h.comm_dt {
        if !c.is_finite() || c <= 0.0 {
            return Err(lo_bad_req(
                "/horizon/comm_dt",
                "invalid_request_field",
                "comm_dt must be finite > 0.0",
                "finite number > 0.0",
            ));
        }
    }
    if h.max_substeps == 0 || h.max_hybrid_hops == 0 {
        return Err(lo_bad_req(
            "/horizon",
            "invalid_request_field",
            "max_substeps and max_hybrid_hops must be >= 1",
            ">= 1",
        ));
    }
    Ok(())
}

pub(crate) fn ref_ledger_slug(target_ref: &LoRef) -> String {
    match target_ref {
        LoRef::Branch { name, .. } => format!("branch:{name}"),
        LoRef::Overlay { id } => format!("overlay:{id}"),
        LoRef::Canonical { .. } => "canonical".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn maybe_emit_evolve_receipts_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    target_ref: &LoRef,
    active_epoch: u64,
    tick: u64,
    time_unit: &str,
    req: &EvolveRequestDto,
    resp: &mut EvolveResponseDto,
) -> LoResult<()> {
    if req.emit_prediction_receipts_for.is_empty() {
        return Ok(());
    }
    let ref_slug = ref_ledger_slug(target_ref);
    resp.prediction_receipt_ids = LedgerRdfStore::emit_evolve_receipts_in_tx(
        tx,
        live_snap,
        &ref_slug,
        active_epoch,
        tick,
        resp.state_generation,
        &req.emit_prediction_receipts_for,
        &resp.tracked_stocks_final,
        time_unit,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_evolve_tx_and_receipts<D: rena_storage::Dataset + Send + Sync>(
    dataset: &D,
    rt: &crate::runtime::DatasetLoRuntime,
    ledger_store: &LedgerRdfStore,
    incarnation: usize,
    dataset_name: &str,
    target_ref: &LoRef,
    active_epoch: u64,
    tick: u64,
    time_unit: &str,
    req: &EvolveRequestDto,
    req_digest: &str,
    pre_branch_meta: Option<&crate::branch_store::BranchMeta>,
    tx_adds: &mut Vec<Quad>,
    slot_vec: &[(Term, NamedNode)],
    resp: &mut EvolveResponseDto,
) -> LoResult<Vec<u64>> {
    use std::time::Duration;
    let mut tx = dataset
        .begin_write_wait(Duration::from_secs(5))
        .map_err(|e| LoError::WriteConflict(format!("begin_write failed: {e}")))?;
    let live_snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(e.to_string()))?;
    let mut feed_emitted = Vec::new();
    match (target_ref, pre_branch_meta) {
        (LoRef::Branch { name, .. }, Some(meta)) => {
            let live_head = crate::branch_store::branch_head_string(&live_snap, meta);
            if let Some(exp) = req.cas.as_ref().and_then(|c| c.head_digest.as_deref()) {
                if exp != live_head {
                    return Err(lo_conflict_err(
                        "ref_generation_mismatch",
                        format!(
                            "branch '{name}' head mismatch: expected '{exp}', live '{live_head}'"
                        ),
                        "/cas/head_digest",
                    ));
                }
            }
            if let Some(ref key) = req.idempotency_key {
                if let Some(prev) = check_idempotency(
                    &live_snap,
                    &rena_lo_spi::lo_branch_graph_iri(name),
                    key,
                    req_digest,
                )? {
                    *resp = prev;
                    return Ok(feed_emitted);
                }
            }
            let b_nn = NamedNode::new(rena_lo_spi::lo_branch_graph_iri(name));
            remove_predicate_slots_in_graph_tx(tx.as_mut(), &live_snap, Some(&b_nn), slot_vec)?;
            let next_gen = tx.pending_txid().unwrap_or_else(|| {
                live_snap
                    .graph_generation(Some(&b_nn))
                    .unwrap_or(meta.base_state_gen)
                    + 1
            });
            resp.committed = true;
            resp.state_generation = next_gen;
            resp.etag = Some(format!("\"branch:{name}:{next_gen}\""));
            resp.resolved_ref = LoRef::Branch {
                name: name.clone(),
                head: Some(format!("branch:{name}:{next_gen}")),
            };
            if let Some(ref key) = req.idempotency_key {
                tx_adds.extend(idempotency_quads(key, req_digest, resp)?);
            }
            crate::branch_store::apply_branch_delta_in_tx(
                tx.as_mut(),
                &live_snap,
                name,
                tx_adds,
                &[],
            )?;
        }
        _ => {
            let cur_ver = dataset.committed_version().unwrap_or(0);
            if let Some(exp_gen) = req.cas.as_ref().and_then(|c| c.generation) {
                if exp_gen != cur_ver {
                    return Err(lo_conflict_err(
                        "ref_generation_mismatch",
                        format!("expected canonical generation {exp_gen}, got {cur_ver}"),
                        "/cas/generation",
                    ));
                }
            }
            remove_predicate_slots_in_graph_tx(tx.as_mut(), &live_snap, None, slot_vec)?;
            for q in tx_adds.iter() {
                tx.insert(&Quad::triple(q.s.clone(), q.p.clone(), q.o.clone()))
                    .map_err(|e| LoError::Storage(e.to_string()))?;
            }
            let gen_after = tx.pending_txid().unwrap_or(cur_ver + 1);
            let mut touched_graphs = std::collections::BTreeMap::new();
            touched_graphs.insert("default".to_string(), gen_after);
            feed_emitted = rena_lo_engine::append_feed_events_in_tx_with_floor(
                tx.as_mut(),
                &live_snap,
                gen_after,
                Some(tick),
                rena_lo_spi::now_epoch_ms(),
                &[rena_lo_spi::LoFeedEventPayload::CanonicalUpdated { touched_graphs }],
                rt.feed_high_water(),
            )?;
            resp.committed = true;
            resp.state_generation = gen_after;
            resp.etag = Some(format!("\"canonical:{gen_after}\""));
        }
    }
    maybe_emit_evolve_receipts_in_tx(
        tx.as_mut(),
        &live_snap,
        target_ref,
        active_epoch,
        tick,
        time_unit,
        req,
        resp,
    )?;
    drop(live_snap);
    tx.commit()
        .map_err(|e| LoError::Storage(format!("evolve tx commit failed: {e}")))?;
    if !resp.prediction_receipt_ids.is_empty() {
        ledger_store.invalidate_ref(incarnation, dataset_name, &ref_ledger_slug(target_ref));
    }
    Ok(feed_emitted)
}

/// 清理指定图（`None` 为默认图）内将要被新值覆写的 `(s, p, *)` 旧三元组，防止多步演化产生重复值。
pub(crate) fn remove_predicate_slots_in_graph_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    graph: Option<&NamedNode>,
    slots: &[(Term, NamedNode)],
) -> LoResult<()> {
    for (s, p) in slots {
        let old: Vec<Quad> = match graph {
            Some(g) => live_snap
                .quads_in_graph(g, Some(s), Some(p), None)
                .collect(),
            None => live_snap.quads(Some(s), Some(p), None).collect(),
        };
        for oq in old {
            tx.remove(&Quad {
                g: graph.cloned(),
                s: oq.s,
                p: oq.p,
                o: oq.o,
            })
            .map_err(|e| LoError::Storage(format!("remove old slot value failed: {e}")))?;
        }
    }
    Ok(())
}
