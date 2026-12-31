//! ON-HDS L6 Composition Root: unified `WorldEngine` facade and distilled tenant/ACL admission hooks.

pub mod episode_session;
pub mod facade;
mod facade_timeline;
pub mod focus_budget;
pub mod p1_context;
pub mod p1_ops;
mod preview;
pub mod proposals;
mod proposals_dry;
pub mod reader_view;
pub mod shadow_focus;
pub mod tenant_acl;

pub use episode_session::{
    extract_named_graph_counts, CausalEpisodeSession, ChapterCausalReceipt,
    ChapterConsistencyAudit, ChapterCreationSession, ChapterRehearsalReport,
    EpisodeConsistencyAudit, EpisodeRehearsalReport, EpisodeTurnReceipt,
};
pub use facade::WorldEngine;
pub use focus_budget::{
    FocusBudgetHook, FocusBudgetLimits, FocusBudgetMode, SpotlightLease, SpotlightLeaseRegistry,
};
pub use reader_view::{WorldViewRequest, WorldViewResponse};
pub use rena_world_kernel::{WorldStageOutcome, WorldStageRequest};
pub use rena_world_store_rdf::{
    AliasResolution, EntityAliasIndex, PartialAdmitResult, QuarantineRecord, WorldContextNode,
    WorldContextRequest, WorldContextResult, WorldDiagError,
};
pub use shadow_focus::{normalize_caller_key, FocusPolicyCounter, FocusPolicyTracker};
pub use tenant_acl::{
    RequestPrincipal, SourceAclAuthority, SourceAclGrant, TenantBinding, TenantSourceAclHook,
    TrustedTenantRegistry,
};

pub use rena_dynamics_ode::{
    slicer::{analyze_backward_slice, BackwardSliceReport, OrphanStockFinding, OrphanStockKind},
    st_derive::{
        derive_st_graph, derive_st_quads, DerivedInfluenceEdge, DerivedLoop, DerivedLoopKind,
        StDerivationSummary,
    },
};
pub use rena_plugin_spi as plugin_spi;
pub use rena_world_compiler::{
    anonymize_draft, compile_isomorphic_draft, compile_meta_bindings, extract_l0_outline,
    load_and_verify_private_mount, CompiledWorldPackage, DraftDimensions, DraftStockSpec,
    IsomorphicBenchmarkDraft, L0ExtractionSummary, PrivateCorpusMount, ProgressiveLevel,
    ProgressiveWorldCompiler, VerifiedPrivateMount,
};
pub use rena_world_kernel::{
    hooks::{enter_active_caller, with_active_caller, ActiveCallerGuard},
    AdvanceSummary, FiniteValueAdmissionHook, PatchProbeConfig,
};
pub use rena_world_planner::{
    BeamHybridPlanner, MultiActorTurnSpec, TurnActionOption, TurnActorSpec, TurnSearchOutcome,
    TurnWitness,
};
pub use rena_world_policy::{
    audit_permutation_invariance, canonical_action_signature, PointwiseCalibratedPolicy,
    RuleBaselinePolicy, TrajectorySample, UtilityLookaheadPolicy,
};
pub use rena_world_spi as spi;
