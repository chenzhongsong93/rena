//! `rena-lo-ledger` — Living Ontology L2 持久稀疏账本、Quine–Duhem 观测残差对账与受控 `SchemaEpoch N+1` 演进核（WP-4 `#219`）。
//!
//! 严格红线：`0 tokio`、`0 LLM`、`0 HashMap / HashSet`、严禁依赖 `rena-lo-evolve` 或 `rena-world-store-*`。

mod epoch_proposal_auth;
mod epoch_proposal_holdout;
mod epoch_proposal_holdout_helpers;
pub mod epoch_proposal_ops;
pub mod epoch_proposal_promote;
pub mod ledger_firewall;
mod ledger_firewall_safety;
pub mod ledger_patch_helpers;
pub mod ledger_rdf_codec;
pub mod ledger_rdf_decode;
pub mod ledger_reconcile_ops;
pub mod ledger_rls;
pub mod ledger_store;
mod ledger_store_ops;
mod ledger_tx_helpers;

pub use epoch_proposal_ops::EpochProposalService;
pub use ledger_firewall::{
    collect_all_srl_iris_and_predicates, collect_all_srl_predicates,
    enforce_schema_proposal_firewall_with_ast, extract_srl_ast_deps,
};
pub use ledger_patch_helpers::{build_counterfactual_holdout_quads, filter_quads_prefix_cursor};
pub use ledger_rdf_codec::{
    assumption_quads, edge_quads, encode_ref_slug, ledger_header_iri, ledger_header_quads,
    ledger_item_iri, ledger_item_prefix, ledger_ref_prefix, mechanism_quads, nogood_quads,
    proposal_quads, receipt_quads, residual_quads, short_fact_slug, validate_ledger_slug,
    verified_fact_quads,
};
pub use ledger_rdf_decode::{
    build_verify_ledger, decode_ledger_state_from_quads, decode_proposals_from_quads,
    DecodedLedgerState,
};
pub use ledger_reconcile_ops::{
    evaluate_observation_band, triage_quine_duhem, validate_and_merge_proposal_patch,
    validate_train_holdout_disjoint, BandEvaluationResult,
};
pub use ledger_rls::{
    check_ref_visible, derive_server_security_scopes, filter_ledger_for_rls, is_proposal_visible,
    is_receipt_visible, parse_patch_srl_ruleset,
};
pub use ledger_store::LedgerRdfStore;
pub use ledger_tx_helpers::read_live_cursor_watermark;
