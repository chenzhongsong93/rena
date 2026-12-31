//! `LedgerRdfStore` 批量结构写入与 `rena-lo-evolve` 事务内回执签发算子（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、严禁悬空引用与非有限 `f64`。

use crate::ledger_rdf_codec::{
    assumption_quads, edge_quads, ledger_header_iri, ledger_header_quads, ledger_item_iri,
    mechanism_quads, nogood_quads, receipt_quads, validate_ledger_slug, verified_fact_quads,
};
use crate::ledger_rdf_decode::decode_ledger_state_from_quads;
use crate::ledger_store::LedgerRdfStore;
use crate::ledger_tx_helpers::{
    map_tx_err, read_live_cursor_watermark, read_live_ledger_gen, read_live_ref_header_cursor,
    replace_subject_quads_in_tx,
};
use rena_lo_engine::read_control_state_from_graph;
use rena_lo_spi::{
    lo_bad_req, LoError, LoResult, LoWriteGate, ObservationExpectation,
    PersistedPredictionReceiptDto, LO_LEDGER_GRAPH,
};
use rena_lo_verify::{AndOrDerivationEdge, AssumptionAtom, MechanismRecord, NogoodSet};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

impl LedgerRdfStore {
    /// 线性 $O(\Delta)$ 批量写入机制、假设、推导边、Nogood 与已核实事实（防多值残留与悬空引用）。
    #[allow(clippy::too_many_arguments)]
    pub fn append_structure_batch<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        write_gate: &LoWriteGate,
        inc: usize,
        ds_name: &str,
        ref_slug: &str,
        verified_facts: &[String],
        mechanisms: &[MechanismRecord],
        assumptions: &[AssumptionAtom],
        edges: &[AndOrDerivationEdge],
        nogoods: &[NogoodSet],
    ) -> LoResult<u64> {
        let slug = validate_ledger_slug(ref_slug, "/ref")?;
        let g = NamedNode::new(LO_LEDGER_GRAPH);
        let _gate = write_gate.acquire_wait(Duration::from_secs(5), None)?;
        let mut tx = dataset
            .begin_write_wait(Duration::from_secs(5))
            .map_err(|e| LoError::WriteConflict(e.to_string()))?;
        let live_snap = dataset.default_graph().map_err(map_tx_err)?;
        let existing_quads: Vec<Quad> = live_snap.quads_in_graph(&g, None, None, None).collect();
        let existing = decode_ledger_state_from_quads(&existing_quads, &slug)?;
        let mut known_mechs: BTreeSet<String> = existing.mechanisms.keys().cloned().collect();
        let mut known_assumps: BTreeSet<String> = existing.assumptions.keys().cloned().collect();
        for m in mechanisms {
            known_mechs.insert(m.mechanism_id.clone());
        }
        for a in assumptions {
            if let Some(mid) = &a.mechanism_id {
                if !known_mechs.contains(mid) {
                    return Err(lo_bad_req(
                        "/assumption/mechanism_id",
                        "unknown_mechanism_ref",
                        format!("assumption '{}' references unknown mechanism '{mid}'", a.id),
                        "existing mechanism_id",
                    ));
                }
            }
            known_assumps.insert(a.id.clone());
        }
        for e in edges {
            if let Some(mid) = &e.mechanism_id {
                if !known_mechs.contains(mid) {
                    return Err(lo_bad_req(
                        "/edge/mechanism_id",
                        "unknown_mechanism_ref",
                        format!("edge '{}' references unknown mechanism '{mid}'", e.edge_id),
                        "existing mechanism_id",
                    ));
                }
            }
            for ra in &e.required_assumptions {
                if !known_assumps.contains(ra) {
                    return Err(lo_bad_req(
                        "/edge/required_assumptions",
                        "unknown_assumption_ref",
                        format!("edge '{}' references unknown assumption '{ra}'", e.edge_id),
                        "existing assumption id",
                    ));
                }
            }
        }
        for n in nogoods {
            for a in &n.assumptions {
                if !known_assumps.contains(a) {
                    return Err(lo_bad_req(
                        "/nogood/assumptions",
                        "unknown_assumption_ref",
                        format!("nogood '{}' references unknown assumption '{a}'", n.id),
                        "existing assumption id",
                    ));
                }
            }
        }
        let next_gen = read_live_ledger_gen(&live_snap, &slug) + 1;
        let bound_epoch = read_control_state_from_graph(&live_snap)?.map_or(0, |(ep, _)| ep);
        let cursor = if slug == "canonical" {
            read_live_cursor_watermark(&live_snap)
        } else {
            read_live_ref_header_cursor(&live_snap, &slug)
        };
        for m in mechanisms {
            let iri = ledger_item_iri(
                &slug,
                "mech",
                &validate_ledger_slug(&m.mechanism_id, "/mechanism/mechanism_id")?,
            );
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &g,
                &iri,
                mechanism_quads(&g, &slug, m)?,
            )?;
        }
        for a in assumptions {
            let iri = ledger_item_iri(
                &slug,
                "assump",
                &validate_ledger_slug(&a.id, "/assumption/id")?,
            );
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &g,
                &iri,
                assumption_quads(&g, &slug, a)?,
            )?;
        }
        for e in edges {
            let iri = ledger_item_iri(
                &slug,
                "edge",
                &validate_ledger_slug(&e.edge_id, "/edge/edge_id")?,
            );
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &g,
                &iri,
                edge_quads(&g, &slug, e)?,
            )?;
        }
        for n in nogoods {
            let iri = ledger_item_iri(&slug, "nogood", &validate_ledger_slug(&n.id, "/nogood/id")?);
            replace_subject_quads_in_tx(
                tx.as_mut(),
                &live_snap,
                &g,
                &iri,
                nogood_quads(&g, &slug, n)?,
            )?;
        }
        for f in verified_facts {
            let fq = verified_fact_quads(&g, &slug, f, cursor);
            let f_iri = match &fq[0].s {
                Term::NamedNode(n) => n.0.clone(),
                _ => continue,
            };
            replace_subject_quads_in_tx(tx.as_mut(), &live_snap, &g, &f_iri, fq)?;
        }
        replace_subject_quads_in_tx(
            tx.as_mut(),
            &live_snap,
            &g,
            &ledger_header_iri(&slug),
            ledger_header_quads(&g, &slug, next_gen, bound_epoch, cursor),
        )?;
        drop(live_snap);
        tx.commit().map_err(map_tx_err)?;
        self.invalidate_ref(inc, ds_name, &slug);
        Ok(next_gen)
    }

    /// 供 `rena-lo-evolve` 在同一 `WriteTx` 内为演化输出目标签发预测回执（禁伪造与非有限 `f64`）。
    #[allow(clippy::too_many_arguments)]
    pub fn emit_evolve_receipts_in_tx<G: Graph>(
        tx: &mut dyn WriteTx,
        live_snap: &G,
        ref_slug: &str,
        schema_epoch: u64,
        cursor: u64,
        state_gen: u64,
        targets: &[String],
        tracked_stocks: &BTreeMap<String, f64>,
        unit_iri: &str,
    ) -> LoResult<Vec<String>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let g = NamedNode::new(LO_LEDGER_GRAPH);
        let slug = validate_ledger_slug(ref_slug, "/ref")?;
        let live_gen = read_live_ledger_gen(live_snap, &slug);
        let mut ids = Vec::with_capacity(targets.len());
        for (idx, ent) in targets.iter().enumerate() {
            let rid = format!("evo_{state_gen}_{idx}");
            let (k, v) = tracked_stocks
                .iter()
                .find(|(k, _)| k.starts_with(&format!("{ent}|")))
                .ok_or_else(|| {
                    lo_bad_req(
                        "/emit_prediction_receipts_for",
                        "missing_tracked_stock",
                        format!("no tracked stock found for evolve receipt target '{ent}'"),
                        "entity with tracked scalar stock",
                    )
                })?;
            if !v.is_finite() || (v.abs() * 1_000_000.0) > ((i128::MAX / 2) as f64) {
                return Err(lo_bad_req(
                    "/emit_prediction_receipts_for",
                    "non_finite_stock_value",
                    format!("stock value for '{k}' is non-finite or exceeds i128 micro range"),
                    "finite f64",
                ));
            }
            let pred_iri = k.split_once('|').map(|(_, p)| p).ok_or_else(|| {
                lo_bad_req(
                    "/emit_prediction_receipts_for",
                    "invalid_stock_key",
                    format!("tracked stock key '{k}' missing '|predicate' separator"),
                    "entity|predicate",
                )
            })?;
            let val_micros = (*v * 1_000_000.0).round() as i128;
            let dto = PersistedPredictionReceiptDto {
                receipt_id: rid.clone(),
                target_ref: slug.clone(),
                target_subject_iri: ent.clone(),
                mechanism_id: None,
                expectation: ObservationExpectation::NumericBandMicros {
                    predicate_iri: pred_iri.to_string(),
                    target_micros: val_micros,
                    tolerance_micros: 1_000_000,
                    unit_iri: unit_iri.to_string(),
                },
                dependent_assumptions: Vec::new(),
                recorded_at_cursor: cursor,
                due_at_cursor: cursor.saturating_add(1),
                status: "pending".into(),
                closure_complete: Some(true),
                observed_value_micros: None,
                observed_payload_json: None,
                residual_delta_micros: None,
                invalidated_reason: None,
            };
            let r_iri = ledger_item_iri(&slug, "receipt", &rid);
            replace_subject_quads_in_tx(
                tx,
                live_snap,
                &g,
                &r_iri,
                receipt_quads(&g, &slug, &dto)?,
            )?;
            ids.push(rid);
        }
        let cur_wm = if slug == "canonical" {
            read_live_cursor_watermark(live_snap).max(cursor)
        } else {
            read_live_ref_header_cursor(live_snap, &slug).max(cursor)
        };
        replace_subject_quads_in_tx(
            tx,
            live_snap,
            &g,
            &ledger_header_iri(&slug),
            ledger_header_quads(&g, &slug, live_gen + 1, schema_epoch, cur_wm),
        )?;
        Ok(ids)
    }
}
