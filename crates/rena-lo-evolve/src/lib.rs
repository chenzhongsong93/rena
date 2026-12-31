//! `rena-lo-evolve` — Living Ontology L2 纯同步统一演化微内核（WP-2 `#217`）。
//!
//! 严格红线：`0 tokio`、`0 LLM`、`0 HashMap / HashSet`、`0 rena-world-store-*`。

pub mod branch_store;
pub mod clock;
pub mod evolve;
mod evolve_helpers;
pub mod evolve_mech_compiler;
pub mod explorer_bottleneck;
mod explorer_gates;
pub mod explorer_protocol;
pub mod refs_commit;
pub mod refs_ops;
pub mod refs_reclassify;
pub mod resolver;
pub mod runtime;
pub mod solver_registry;
pub mod world_bridge;

pub use evolve::LoEvolveService;
pub use explorer_protocol::{map_cut_budget_trigger, ExplorerEvaluationReceiptV1};
pub use rena_lo_engine::SchemaEpochService;
pub use rena_lo_ledger::{read_live_cursor_watermark, EpochProposalService, LedgerRdfStore};
pub use rena_lo_verify::OnlineRippleVerificationSpec;
pub use solver_registry::{
    SolverBackend, SolverRegistry, SOLVER_ID_DISCRETE, SOLVER_ID_ODE_RK4, SOLVER_ID_ODE_RK45,
};
