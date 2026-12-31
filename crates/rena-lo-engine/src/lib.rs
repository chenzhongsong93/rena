//! Living Ontology v2 纯同步内核算子与控制面引擎（`L6`，零 `tokio` / 零网络 / 零业务词硬编码）。

pub mod awaken;
pub mod awaken_types;
pub mod canonical_snapshot;
pub mod feed;
pub mod op2_rule_eval;
pub mod op3_scoped;
pub use rena_lo_ops::op5_ppr_awaken;
pub mod open_op4;
pub mod reconcile;
pub mod rls_engine;
pub mod schema_epoch;
pub mod schema_epoch_io;
pub mod sparql_bridge;
pub mod wind_tunnel;

pub use awaken::LoAwakenService;
pub use awaken_types::{
    AwakenBudget, AwakenFacetsFilter, AwakenMetaDto, AwakenRequest, AwakenResponse,
    AwakenTruncations, BeliefTruthEntryDto, ConvergenceItemDto, EpistemicPerspectiveViewDto,
    LoReadCache,
};
pub use canonical_snapshot::{CanonicalSnapshotView, OverlaySnapshotView};
pub use feed::{
    append_feed_events_in_tx, append_feed_events_in_tx_with_floor, query_feed_snapshot,
    read_feed_watermarks, read_feed_watermarks_v2, FeedCatchupMemo, FeedPageResult,
};
pub use op2_rule_eval::{
    eval_lo_rules, FilterGuardDto, NegativeGuardDto, Op2EvalInput, Op2EvalOutput, Op2Truncations,
    SignalFacetDto, SignalItemDto, SrlProofNodeDto,
};
pub use op3_scoped::{
    run_scoped_op3_validation, run_scoped_op3_validation_with_derived, ScopedOp3Output,
};
pub use open_op4::{
    prepare_open_and_facts_on_commit, promote_open_facts_on_epoch_switch, DefaultOpenCollapseOp,
};
pub use reconcile::{
    execute_reconcile, execute_reconcile_with_floor, EpochOpenLifecycleReconciler,
};
pub use rena_lo_ops::{
    collect_json_term_iris, run_ppr_awaken, sha256_hex, verify_err_to_lo_error, BridgeEdgeDto,
    BuiltInOpenLifecycleReconciler, DormantNodeDto, DualFocusBridgeDto, Op5AwakenOutput,
    Op5RunInput, Op5Truncations,
};
pub use rena_lo_spi::{
    ParetoEvaluationMode, ParetoMetricBasis, ParetoObjective, ParetoPreferenceSpec,
};
pub use rena_lo_verify::{
    execute_online_verify, execute_online_verify_with_context, EpistemicReceiptDto,
    FactoredHypothesisQuery, OnlineRippleVerificationSpec, OnlineVerifyRequest,
    OnlineVerifyResponse, RippleCandidateVerificationReceipt, VerifyError,
};

/// 执行 `/lo/verify` 纯同步确定性核验分派（零 LLM、零出网、零状态写入）
pub fn execute_lo_verify(req: &OnlineVerifyRequest) -> rena_lo_spi::LoResult<OnlineVerifyResponse> {
    execute_online_verify(req).map_err(verify_err_to_lo_error)
}

/// 执行数据集作用域 `/lo/verify` 核验分派（自动合入激活 Schema Epoch 与正典快照依赖图）
pub fn execute_lo_verify_for_dataset<D: rena_storage::Dataset + Send + Sync>(
    service: &LoAwakenService,
    dataset: &D,
    incarnation: usize,
    dataset_name: &str,
    req: &OnlineVerifyRequest,
) -> rena_lo_spi::LoResult<OnlineVerifyResponse> {
    if !matches!(req, OnlineVerifyRequest::AntiSelfLicensing { .. }) {
        return execute_lo_verify(req);
    }
    let ep = service
        .epoch_service()
        .active_epoch(dataset, incarnation, dataset_name)?;
    let can_view =
        CanonicalSnapshotView::capture(dataset, dataset_name, incarnation, 0, None, None)?;
    let base_quads = collect_merged_quads(&can_view, false);
    let ep_quads = ep.as_deref().map_or(&[][..], |e| e.raw_quads.as_slice());
    execute_online_verify_with_context(req, ep_quads, &base_quads).map_err(verify_err_to_lo_error)
}

pub fn enforce_mode_r_commit_firewall_quads(
    epoch_entry: Option<&CompiledEpochEntry>,
    base_quads: &[rena_rdf::term::Quad],
    adds: &[rena_rdf::term::Quad],
    deletes: &[rena_rdf::term::Quad],
    commit_cursor: u64,
) -> rena_lo_spi::LoResult<()> {
    let ep_quads = epoch_entry.map_or(&[][..], |e| e.raw_quads.as_slice());
    rena_lo_verify::enforce_mode_r_commit_firewall_lo(
        adds,
        deletes,
        ep_quads,
        base_quads,
        commit_cursor,
    )
}

pub fn enforce_mode_r_commit_firewall_on_view(
    view: &dyn rena_lo_spi::LoSnapshotView,
    epoch_entry: Option<&CompiledEpochEntry>,
    adds: &[rena_rdf::term::Quad],
    deletes: &[rena_rdf::term::Quad],
    commit_cursor: u64,
) -> rena_lo_spi::LoResult<()> {
    let base_quads = collect_merged_quads(view, false);
    enforce_mode_r_commit_firewall_quads(epoch_entry, &base_quads, adds, deletes, commit_cursor)
}

pub use rls_engine::{
    is_branch_err_404, parse_markings_patch_value, parse_markings_put_value, EngineFilterAdapter,
    RlsFilteredLoSnapshotView, RowSecurityEngine,
};
pub use schema_epoch::{CompiledEpochEntry, SchemaEpochService, SchemaLoadOptions};
pub use schema_epoch_io::{read_control_state_from_graph, read_epoch_quads_from_graph};
pub use sparql_bridge::{diff_sparql_update_on_view, LoSparqlBridge};
pub use wind_tunnel::{execute_ripple, RippleCandidateOutcomeDto, RippleRequest, RippleResponse};

pub(crate) const CONTROL_SUBJECT: &str = "urn:rena:lo:dataset";

pub(crate) fn check_cancel(
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> rena_lo_spi::LoResult<()> {
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
        return Err(rena_lo_spi::LoError::Cancelled);
    }
    Ok(())
}

pub(crate) fn is_reserved_system_graph(iri: &str) -> bool {
    iri.starts_with("urn:rena:lo:") || iri.starts_with("urn:rena:sys:")
}

pub(crate) fn canonical_named_graphs<G: rena_storage::Graph>(
    snap: &G,
    declared_graphs: &[String],
) -> Vec<rena_rdf::term::NamedNode> {
    if !declared_graphs.is_empty() {
        declared_graphs
            .iter()
            .filter(|g| !is_reserved_system_graph(g))
            .map(|g| rena_rdf::term::NamedNode::new(g.clone()))
            .collect()
    } else {
        snap.named_graphs()
            .filter(|g| !is_reserved_system_graph(&g.0))
            .collect()
    }
}

pub(crate) fn tx_insert_quad(
    tx: &mut dyn rena_storage::WriteTx,
    g: &rena_rdf::term::NamedNode,
    s: &rena_rdf::term::Term,
    p: &rena_rdf::term::NamedNode,
    o: rena_rdf::term::Term,
) -> rena_lo_spi::LoResult<()> {
    let q = rena_rdf::term::Quad {
        g: Some(g.clone()),
        s: s.clone(),
        p: p.clone(),
        o,
    };
    tx.insert(&q)
        .map(|_| ())
        .map_err(|e| rena_lo_spi::LoError::Storage(e.to_string()))
}

pub(crate) fn tx_replace_control_prop<G: rena_storage::Graph>(
    tx: &mut dyn rena_storage::WriteTx,
    live_snap: &G,
    pred_iri: &str,
    obj: rena_rdf::term::Term,
) -> rena_lo_spi::LoResult<()> {
    let ctrl_g = rena_rdf::term::NamedNode::new(rena_lo_spi::LO_CONTROL_GRAPH);
    let subj = rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(CONTROL_SUBJECT));
    let pred = rena_rdf::term::NamedNode::new(pred_iri);
    for old in live_snap.quads_in_graph(&ctrl_g, Some(&subj), Some(&pred), None) {
        let q = rena_rdf::term::Quad {
            g: Some(ctrl_g.clone()),
            ..old
        };
        tx.remove(&q)
            .map_err(|e| rena_lo_spi::LoError::Storage(e.to_string()))?;
    }
    tx_insert_quad(tx, &ctrl_g, &subj, &pred, obj)
}

pub(crate) fn collect_merged_quads(
    snap: &dyn rena_lo_spi::LoSnapshotView,
    include_open_facts: bool,
) -> Vec<rena_rdf::term::Quad> {
    let mut out = Vec::new();
    snap.visit_merged_quads(None, None, None, include_open_facts, &mut |q| {
        out.push(q.clone());
        true
    });
    out
}

pub(crate) fn borrowed_or_collect<'a>(
    snap: &'a dyn rena_lo_spi::LoSnapshotView,
    include_open_facts: bool,
    pre: Option<&'a [rena_rdf::term::Quad]>,
    buf: &'a mut Vec<rena_rdf::term::Quad>,
) -> &'a [rena_rdf::term::Quad] {
    if let Some(q) = pre.or_else(|| snap.merged_quads_borrowed(include_open_facts)) {
        return q;
    }
    *buf = collect_merged_quads(snap, include_open_facts);
    buf
}
