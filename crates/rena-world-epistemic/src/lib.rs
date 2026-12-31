//! Four-valued epistemic non-interference & dynamic action grounding plugin (L5b).

pub mod eval;
pub mod grounder;
mod grounder_effects;
mod grounder_exec;
pub mod lo_epistemic_batch;
pub mod lo_epistemic_op;
pub mod lo_epistemic_policy;
mod observability;
mod patch_validate;
pub mod perspective;
pub mod reader_view;
pub mod view;
mod view_helpers;

pub use grounder::DefaultActionGrounder;
pub use lo_epistemic_batch::LoEpistemicGraphIndex;
pub use lo_epistemic_op::{
    evaluate_hub_guard, project_lo_epistemic_view, project_lo_epistemic_view_at_cursor,
    EpistemicGapKind, EpistemicGapRecord, HubGuardDecision, LoEpistemicProjection,
    ReifiedBeliefRecord,
};
pub use lo_epistemic_policy::materialize_scoped_effective_quads;
pub use perspective::{extract_epistemic_surface, normalize_perspective_term, EpistemicSurface};
pub use reader_view::{
    effective_entry_cursor, extract_reader_epistemic_surface, ReaderEpistemicSurface,
};
pub use view::DefaultEpistemicEngine;
