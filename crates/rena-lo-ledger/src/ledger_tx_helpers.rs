//! `urn:rena:lo:ledger` 与 `urn:rena:lo:proposals` 公共事务、取消与水位辅助函数（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`。

use crate::ledger_rdf_codec::ledger_header_iri;
use rena_lo_ops::parse_u64_term;
use rena_lo_spi::{
    lo_conflict_err, LoError, LoResult, LO_CLOCK_SUBJECT, LO_CONTROL_GRAPH,
    LO_DEFAULT_GRAPH_SENTINEL, LO_LEDGER_GRAPH, LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH,
    LO_SYS_CANONICAL_GRAPH, LO_SYS_CURSOR_WATERMARK, LO_SYS_FACT_CURSOR, LO_SYS_LEDGER_GENERATION,
    LO_SYS_SLOT_CURSOR, LO_SYS_TICK, RMETA_CURSOR,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

const CONTROL_SUBJECT: &str = "urn:rena:lo:dataset";

fn is_non_canonical_system_graph(iri: &str) -> bool {
    iri.starts_with("urn:rena:lo:")
        || iri.starts_with("urn:rena:sys:")
        || iri.starts_with("urn:rena:world:")
}

pub(crate) fn check_cancelled(cancel: Option<&AtomicBool>) -> LoResult<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    Ok(())
}

/// 读取当前数据集正典实时游标水位线（严格排除 `urn:rena:world:*` 与非正典/Feed 图，纳入开放事实与槽）。
pub fn read_live_cursor_watermark<G: Graph>(snap: &G) -> u64 {
    let ctrl_g = NamedNode::new(LO_CONTROL_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let wm_pred = NamedNode::new(LO_SYS_CURSOR_WATERMARK);
    let mut max_c = snap
        .quads_in_graph(&ctrl_g, Some(&subj), Some(&wm_pred), None)
        .filter_map(|q| parse_u64_term(&q.o))
        .max()
        .unwrap_or(0);

    let cg_pred = NamedNode::new(LO_SYS_CANONICAL_GRAPH);
    let configured: BTreeSet<String> = snap
        .quads_in_graph(&ctrl_g, Some(&subj), Some(&cg_pred), None)
        .filter_map(|q| match &q.o {
            Term::NamedNode(n) => Some(n.0.clone()),
            Term::Literal(l) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    let cp = NamedNode::new(RMETA_CURSOR);
    if configured.is_empty() {
        max_c = max_c.max(
            snap.quads(None, Some(&cp), None)
                .filter_map(|q| parse_u64_term(&q.o))
                .max()
                .unwrap_or(0),
        );
        for gn in snap
            .named_graphs()
            .filter(|g| !is_non_canonical_system_graph(&g.0))
        {
            max_c = max_c.max(
                snap.quads_in_graph(&gn, None, Some(&cp), None)
                    .filter_map(|q| parse_u64_term(&q.o))
                    .max()
                    .unwrap_or(0),
            );
        }
    } else {
        for g_iri in &configured {
            if g_iri == LO_DEFAULT_GRAPH_SENTINEL {
                max_c = max_c.max(
                    snap.quads(None, Some(&cp), None)
                        .filter_map(|q| parse_u64_term(&q.o))
                        .max()
                        .unwrap_or(0),
                );
            } else {
                let gn = NamedNode::new(g_iri.clone());
                max_c = max_c.max(
                    snap.quads_in_graph(&gn, None, Some(&cp), None)
                        .filter_map(|q| parse_u64_term(&q.o))
                        .max()
                        .unwrap_or(0),
                );
            }
        }
    }

    for (g_iri, p_iri) in [
        (LO_OPEN_FACTS_GRAPH, LO_SYS_FACT_CURSOR),
        (LO_OPEN_SLOTS_GRAPH, LO_SYS_SLOT_CURSOR),
    ] {
        let gn = NamedNode::new(g_iri);
        let pn = NamedNode::new(p_iri);
        max_c = max_c.max(
            snap.quads_in_graph(&gn, None, Some(&pn), None)
                .filter_map(|q| parse_u64_term(&q.o))
                .max()
                .unwrap_or(0),
        );
    }

    let clk_s = Term::NamedNode(NamedNode::new(LO_CLOCK_SUBJECT));
    let tick_p = NamedNode::new(LO_SYS_TICK);
    max_c = max_c.max(
        snap.quads(Some(&clk_s), Some(&tick_p), None)
            .filter_map(|q| parse_u64_term(&q.o))
            .max()
            .unwrap_or(0),
    );
    max_c = max_c.max(read_live_ref_header_cursor(snap, "canonical"));
    max_c
}

pub(crate) fn read_live_ref_header_cursor<G: Graph>(snap: &G, ref_slug: &str) -> u64 {
    let lg = NamedNode::new(LO_LEDGER_GRAPH);
    let lh_s = Term::NamedNode(NamedNode::new(ledger_header_iri(ref_slug)));
    let cp = NamedNode::new(RMETA_CURSOR);
    snap.quads_in_graph(&lg, Some(&lh_s), Some(&cp), None)
        .filter_map(|q| parse_u64_term(&q.o))
        .max()
        .unwrap_or(0)
}

pub(crate) fn replace_subject_quads_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    graph: &NamedNode,
    subject_iri: &str,
    new_quads: Vec<Quad>,
) -> LoResult<()> {
    let subj = Term::NamedNode(NamedNode::new(subject_iri));
    for old in live_snap.quads_in_graph(graph, Some(&subj), None, None) {
        tx.remove(&Quad {
            g: Some(graph.clone()),
            ..old
        })
        .map_err(|e| LoError::Storage(e.to_string()))?;
    }
    for q in &new_quads {
        tx.insert(q).map_err(|e| LoError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn read_live_ledger_gen<G: Graph>(snap: &G, ref_slug: &str) -> u64 {
    let g = NamedNode::new(LO_LEDGER_GRAPH);
    let subj = Term::NamedNode(NamedNode::new(ledger_header_iri(ref_slug)));
    let pred = NamedNode::new(LO_SYS_LEDGER_GENERATION);
    snap.quads_in_graph(&g, Some(&subj), Some(&pred), None)
        .filter_map(|q| parse_u64_term(&q.o))
        .max()
        .unwrap_or(0)
}

pub(crate) fn require_cas_ledger_gen(cas_gen: Option<u64>, live_gen: u64) -> LoResult<u64> {
    let expected = cas_gen.ok_or_else(|| {
        LoError::PreconditionRequired(
            "cas_ledger_generation (or If-Match) is required for ledger/proposal mutations".into(),
        )
    })?;
    if expected != live_gen {
        return Err(lo_conflict_err(
            "ledger_cas_conflict",
            format!("ledger_generation mismatch: expected {expected}, live {live_gen}"),
            "/cas_ledger_generation",
        ));
    }
    Ok(expected)
}

pub(crate) fn map_tx_err(e: impl std::fmt::Display) -> LoError {
    LoError::Storage(e.to_string())
}
