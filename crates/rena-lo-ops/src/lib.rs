//! Living Ontology v2 纯同步共享算子、DTO、CSR 构图与 Wave 3 RDF 辅助包（`rena-lo-ops`）。
//!
//! 架构红线：
//! - 零异步运行时 / 网络出站依赖（纯同步、领域无关、零业务硬编码）；
//! - 保持 `rena-lo-spi` 纯 SPI 契约、`rena-lo-verify` 纯确定性零 `HashMap` 核验核与
//!   `rena-world-compiler` 通用世界编译器各自职责单一；
//! - `op5_csr` 热路径允许保留密集 `HashMap` / `HashSet` 索引。

pub mod awaken_dtos;
pub mod lo_http_helpers;
pub mod marking_compiler;
pub mod op5_csr;
pub mod op5_ppr_awaken;
pub mod open_eliminator;
pub mod ripple_helpers;
pub mod rls_filter;
pub mod schema_rdf_io;
pub mod wave3_rdf_helpers;
pub mod wave3_reconcile_ops;

use rena_lo_spi::{LoError, LoResult};
use std::sync::atomic::{AtomicBool, Ordering};

/// 协作式取消检查（供纯同步算子循环周期性调用）。
pub fn check_cancel(cancel: Option<&AtomicBool>) -> LoResult<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(LoError::Cancelled);
    }
    Ok(())
}

pub use awaken_dtos::{
    verify_err_to_lo_error, AwakenBudget, AwakenFacetsFilter, AwakenMetaDto, AwakenRequest,
    AwakenTruncations, BeliefTruthEntryDto, BridgeEdgeDto, ConvergenceItemDto, DormantNodeDto,
    DualFocusBridgeDto, EpistemicPerspectiveViewDto, FilterGuardDto, NegativeGuardDto,
    Op2Truncations, Op5Truncations, RippleCandidateOutcomeDto, RippleRequest, RippleResponse,
    SignalFacetDto, SignalItemDto, SrlProofNodeDto, MAX_RIPPLE_CANDIDATES,
};
pub use lo_http_helpers::{
    bool_lit, extract_authority_mode_from, extract_canonical_graphs_from,
    extract_schema_payload_from, format_canonical_name, format_from_content_type,
    format_ref_compact, int_lit, parse_accept_format_raw, parse_bool_term, parse_delta_from_body,
    parse_fork_body_params, parse_format_token_raw, parse_quad_inputs, parse_str_term,
    parse_u64_term, str_lit, valid_ref_name, ParsedForkBody,
};
pub use marking_compiler::{
    canonical_term_key, canonical_triple_key, compile_marking_policy, extract_marking_policy_dto,
    markings_control_entries, markings_rules_to_quads, validate_marking_rules,
};
pub use op5_csr::compute_staleness_gain;
pub use op5_ppr_awaken::{
    run_ppr_awaken, validate_staleness_weight, Op5AwakenOutput, Op5RunInput,
    DEFAULT_STALENESS_WEIGHT, MAX_STALENESS_WEIGHT,
};
pub use open_eliminator::{
    clean_iri as lo_clean_iri, lo_parse_uint, lo_term_key, DefaultConflictEliminator,
    MetaOntologyIndex, RDF_REIFIES as LO_RDF_REIFIES, RDF_TYPE as LO_RDF_TYPE,
};
pub use ripple_helpers::{
    build_candidate_quads, collect_json_term_iris, compute_convergences, compute_pareto_frontier,
    compute_request_digest, diff_facets, facet_allowed, format_json_triple_key,
    infer_perspectives_from_focus, is_rule_valid_at_cursor, outcome_dim_score, parse_ripple_quads,
    redacted_hidden_violation, resolve_ablation, sha256_hex, structural_fingerprint, violation_key,
    ViolationKey,
};
pub use rls_filter::{
    apply_markings_patch, parse_markings_expected_gen, parse_markings_patch_value,
    parse_markings_put_value, vis_class_hash, CompiledLoSnapshotFilter, RlsFilteredLoSnapshotView,
    RlsRefResolver, RDF_REIFIES as LO_RDF_REIFIES_FILTER,
};
pub use schema_rdf_io::{
    bool_true_lit, cached_rmeta_quads, check_markings_gen_match, check_markings_precondition,
    check_mode_immutable, compute_quads_digest, decode_persisted_feed_events,
    dedup_quads_canonical, feed_event_kind_name, non_neg_int_lit, paginate_feed_events,
    parse_feed_cursor, parse_payload_quads, parse_u64_control_term, reject_rmeta_subject_writes,
    serialize_epoch_quads, short_quad_hash, str_lit_plain, triple_to_quad, typed_lit,
    validate_canonical_graphs, FeedPageInput, FeedPageResult,
};
pub use wave3_rdf_helpers::{
    build_reclassify_to_belief_quads, format_json_term_sparql, parse_open_slot_records,
    serialize_open_slot_record, term_from_slot_key,
};
pub use wave3_reconcile_ops::{
    build_perspectival_reclassify_hint, collect_reifier_index, is_vocab_or_meta_pred,
    prepare_open_reconcile_delta, BuiltInOpenLifecycleReconciler,
};
