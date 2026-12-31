//! Left-brain ON-HDS bounded hybrid planner, bottleneck diagnosis & bifurcation prober (L5b).

mod actor_discovery;
pub mod beam;
pub mod bifurcation;
pub mod bottleneck;
mod effects;
mod explorer_dto;
pub mod explorer_helpers;
pub mod explorer_oracle;
pub mod goals;
pub mod hypergraph_build;
pub mod hypergraph_cut;
mod invariant_linear;
pub mod mus_quickxplain;
pub mod turns;
pub mod unsat_diagnosis;

pub use beam::BeamHybridPlanner;
pub use goals::{
    collect_all_scalars, evaluate_goal, evaluate_goal_tristate, evaluate_goal_tristate_with_quads,
    evaluate_goal_with_quads, segment_to_delta, GoalTriState,
};
pub use hypergraph_cut::{
    build_world_hypergraph, compute_dominator_cut, AndEdge, AndOrHypergraph, BottleneckAtomKey,
    BottleneckCutBudget, BoundPolarity, CutBudgetTrigger, DominatorCutOutcome, FixedWordBitSet,
    OrNode, RigidityTier, TruncationAbort,
};
pub use mus_quickxplain::{
    extract_deterministic_mus, FeasibilityOracle, MusExtractionOutcome, MusSearchVerdict,
    VerifiedCutAtom,
};
pub use turns::{
    MultiActorTurnSpec, TurnActionOption, TurnActorSpec, TurnSearchOutcome, TurnWitness,
};
pub use unsat_diagnosis::{
    classify_unsat_5way, verify_inductive_invariant, FlowEdgeSpec, InvariantCheckContext,
    InvariantVerificationReport, ScheduledInflowEvent,
};
