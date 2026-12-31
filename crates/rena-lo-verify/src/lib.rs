//! Living Ontology v2 Phase 0 `E2`：纯同步确定性核验微内核（零异步、零 LLM 出网、零业务硬编码）。

pub mod anti_self_licensing;
pub mod commit_firewall;
pub mod discrete_step;
pub mod epistemic_receipt;
pub mod factored_eval;
pub mod fiber_certifier;
pub mod l0_span_index;
pub mod online_verify;
pub mod online_verify_types;
pub mod opponent_witness;
pub mod pass2_refutation;
pub mod pass2_types;
pub mod ripple_extract;
pub mod sparse_ledger;
pub mod verdict;

pub use anti_self_licensing::{
    admit_open_hypothesis, check_self_licensing_firewall, compute_backward_dependency_cone,
    BackwardConeResult, ChangeSlot, DependencyGraphModel, FirewallDecision, ProposalMutation,
    ProtectedCorePredicates, RuleDependency,
};
pub use commit_firewall::{
    enforce_mode_r_commit_firewall, enforce_mode_r_commit_firewall_lo, evaluate_explorer_firewall,
    extract_authoritative_protected_predicates, LO_SYS_PROTECTED_PREDICATE_CLASS,
    LO_SYS_PROTECTED_PROP,
};
pub use discrete_step::{
    evaluate_discrete_transitions, evaluate_due_scenario, BranchTraceSummary, C2ModalFlags,
    DiscreteStepState, ScheduledEvent, ScheduledEventKind, StepEnvelopeBudget, TieBreakPolicy,
    TransitionEvalReport, TransitionEvalRequest,
};
pub use epistemic_receipt::{
    derive_awaken_epistemic_receipt, derive_ripple_candidate_receipt, AwakenReceiptInputs,
    EpistemicReceiptDto, FactoredHypothesisQuery,
};
pub use factored_eval::{
    evaluate_competing_mechanisms, evaluate_proposition, CompetingMechanismsOutcome, EvalTelemetry,
    FactoredEvalBudget, FactoredPropResult,
};
pub use fiber_certifier::{
    certify_pointwise_fiber, ChallengeNullKind, ChallengeWorld, FiberCertificationReport,
    FiberCertificationRequest, FrozenChallengeFamily, HostObserverSpec,
};
pub use l0_span_index::{CallerAuthContext, L0SpanIndex, L0SpanRecord, SpanPolarityCue};
pub use online_verify::{
    evaluate_ripple_candidate_verification, evaluate_ripple_candidate_verification_prepared,
    execute_online_verify, execute_online_verify_with_context, prepare_ripple_verification,
    prepare_ripple_verification_with_context, OnlineFiberCertInput,
    OnlineRippleAntiSelfLicensingSpec, OnlineRippleOpponentSpec, OnlineRipplePass2Spec,
    OnlineRippleVerificationSpec, OnlineVerifyRequest, OnlineVerifyResponse,
    PreparedRippleVerification, RippleCandidateVerificationReceipt,
};
pub use opponent_witness::{
    compute_info_set_signature, max_uniform_deterministic_blocks, verify_opponent_witness,
    ActionChoice, ActionParamSpec, AgentObservation, ChallengeHistory, FrozenChallengeHistorySet,
    InfoSetSignature, NotificationMessage, OpponentStrategySpec, OpponentViolation,
    OpponentViolationCode, OpponentWitnessReport, ParamDerivation, StrategyAssumptionTag,
};
pub use pass2_refutation::{
    verify_refutation_frontier, CoverageObservationAxes, Pass2Budget, Pass2Channel,
    Pass2VerificationReceipt, Pass2VerificationRequest, PathRefutationOutcome, PathStatus,
    ProofPath,
};
pub use ripple_extract::{
    augment_proposal_from_quads, extract_dependency_graph_from_quads, extract_srl_rule_dependency,
    merge_dependency_graphs,
};
pub use sparse_ledger::{
    AndOrDerivationEdge, AssumptionAtom, CompetingResidualNote, LedgerSnapshotRef, MechanismRecord,
    NogoodSet, PredictionReceipt, ReceiptStatus, ReconcileOutcome, SparseEnsembleLedger,
};
pub use verdict::{
    BudgetTrigger, DistinguishingField, DivergingWorldPair, EpistemicVerdictStatus,
    QualificationLevel, ScopeCoverageCredential, UnlessCondition, VerifyError,
};
