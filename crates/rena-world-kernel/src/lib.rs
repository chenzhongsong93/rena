//! Ultra-thin dependency-inverted orchestration kernel (L5a) for Rena ON-HDS.

pub mod auth_lattice;
pub mod canonize;
mod canonize_helpers;
pub mod hooks;
pub mod patch;
pub mod pipeline;
pub mod stage;

pub use auth_lattice::{AuthLatticeGrant, AuthLatticePolicy, AuthLatticeVerb};
pub use hooks::FiniteValueAdmissionHook;
pub use patch::PatchProbeConfig;
pub use pipeline::{AdvanceSummary, WorldKernel};
pub use stage::{validate_stage_reveals, WorldStageOutcome, WorldStageRequest};
