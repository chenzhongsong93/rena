//! Living Ontology v2 纯 W3C 1.2 SPI 契约与只读 `rmeta:` 元元数据词表。
//!
//! 架构红线：
//! - 零业务词硬编码（仅包含纯 W3C 1.2 元元数据词表与通用数据结构）；
//! - 零异步运行时 / 网络出站依赖（纯同步、领域中立）。

pub mod clock;
pub mod epoch_proposal;
pub mod error;
pub mod evolve;
pub mod explorer;
pub mod i128_wire;
pub mod lo_contract;
pub mod overlay_view;
pub mod ripple_pareto;
pub mod rls;
pub mod rmeta_vocab;
pub mod solver;
pub mod wave2_contract;
pub mod wave3_contract;

pub use clock::{
    HybridHorizonSpec, HybridTieBreakPolicy, HybridTime, ScheduledActionPayload,
    UnifiedScheduledEvent,
};
pub use epoch_proposal::{
    ApproveEpochProposalRequestDto, ApproveEpochProposalResponseDto, EpochChangeProposalDto,
    EpochProposalStatus, HoldoutSampleErrorDto, HoldoutValidationReportDto, LedgerQueryResponseDto,
    ListEpochProposalsResponseDto, ObservationExpectation, PersistedPredictionReceiptDto,
    PersistedResidualNoteDto, ProposalCapabilityReqDto, ReceiptInputDto, ReconcileLedgerRequestDto,
    ReconcileLedgerResponseDto, RecordReceiptRequestDto, RecordReceiptResponseDto,
    RejectEpochProposalRequestDto, ResidualAttributionKind, SubmitEpochProposalRequestDto,
    ValidateHoldoutRequestDto, LO_LEDGER_ASSUMP_PREFIX, LO_LEDGER_EDGE_PREFIX,
    LO_LEDGER_FACT_PREFIX, LO_LEDGER_HEADER_PREFIX, LO_LEDGER_MECH_PREFIX, LO_LEDGER_NOGOOD_PREFIX,
    LO_LEDGER_RECEIPT_PREFIX, LO_LEDGER_RESIDUAL_PREFIX, LO_PROPOSALS_ITEM_PREFIX,
    LO_SYS_ACTIVATED_EPOCH, LO_SYS_AND_OR_EDGE, LO_SYS_APPROVER_PRINCIPAL, LO_SYS_ASSUMPTION_ATOM,
    LO_SYS_ASSUMPTION_SOURCE, LO_SYS_ATTRIBUTION_KIND, LO_SYS_BASE_EPOCH, LO_SYS_BOUND_EPOCH,
    LO_SYS_CANDIDATE_MECHANISM, LO_SYS_CAPABILITY_REQS_JSON, LO_SYS_CLOSURE_COMPLETE,
    LO_SYS_COMPETING_MECHANISM_IRI, LO_SYS_COMPETING_RESIDUAL_NOTE, LO_SYS_DEPENDS_ON_ASSUMPTION,
    LO_SYS_DESCRIPTION, LO_SYS_DUE_AT_CURSOR, LO_SYS_EPOCH_CHANGE_PROPOSAL,
    LO_SYS_EXPECTATION_SPEC_JSON, LO_SYS_FOR_RECEIPT, LO_SYS_HOLDOUT_DIGEST,
    LO_SYS_HOLDOUT_RECEIPT, LO_SYS_HOLDOUT_REPORT_JSON, LO_SYS_INVALIDATED_REASON,
    LO_SYS_LEDGER_GENERATION, LO_SYS_LEDGER_HEADER, LO_SYS_MECHANISM_RECORD, LO_SYS_MECH_ACTIVE,
    LO_SYS_MECH_VERSION, LO_SYS_NEGATES_PROP, LO_SYS_NEGATION_CLOSED, LO_SYS_NOGOOD_ASSUMPTION,
    LO_SYS_NOGOOD_SET, LO_SYS_NOTE, LO_SYS_OBSERVED_PAYLOAD_JSON, LO_SYS_OBSERVED_VALUE_MICROS,
    LO_SYS_PATCH_SHA256, LO_SYS_PREDICTION_RECEIPT, LO_SYS_PROPOSAL_STATUS, LO_SYS_PROPOSED_AT_MS,
    LO_SYS_PROPOSER_PRINCIPAL, LO_SYS_PROP_KEY, LO_SYS_REASON, LO_SYS_RECEIPT_STATUS,
    LO_SYS_REJECTION_REASON, LO_SYS_REQUIRES_ASSUMPTION, LO_SYS_REQUIRES_PROP,
    LO_SYS_RESIDUAL_DELTA_MICROS, LO_SYS_SCHEMA_PATCH_TRIG, LO_SYS_TARGET_PROP, LO_SYS_TARGET_REF,
    LO_SYS_TARGET_SUBJECT, LO_SYS_TOLERANCE_MICROS, LO_SYS_TRAIN_RESIDUAL, LO_SYS_UNDER_MECHANISM,
    LO_SYS_UNIT_IRI, LO_SYS_VERIFIED_FACT,
};
pub use error::{LoError, LoResult};
pub use evolve::{EvolveRequestDto, EvolveResponseDto, HybridHopSegmentDto};
pub use explorer::{
    BottleneckCandidateConstraintDto, BottleneckRequestDto, CutBudgetRequestDto, CutScopeBound,
    ExplorerChangeSlot, ExplorerInboundProposal, ExplorerOutboundPacket, InvariantCertificateSpec,
    MinimalCutAtomDto, MinimalityGuarantee, NextPromotionGate, UnsatDiagnosis5Way,
    UnsatDiagnosisSummaryDto, WeightedStockTermDto, EXPLORER_PROTOCOL_V1,
    OPAQUE_MANDATORY_POLICY_TOKEN,
};
pub use lo_contract::{
    AblateParam, AblationSpec, AuthorityMode, EpistemicStageOutput, ExposureFanoutCapEntry,
    JsonTerm, JsonTripleTerm, LoFeedEventPayload, LoRef, LoSnapshotView, OpenAwakenOutput,
    OpenCollapseReadOp, OpenLifecycleReconciler, OpenReconcileDelta, PerspectivalReclassifyHintDto,
    RefResolverReadPort, SchemaEpochSnapshot, SnapshotCacheKey, Truth4,
};
pub use overlay_view::OverlaySnapshotView;
pub use ripple_pareto::{
    basis_objective_score, pareto_dominates, validate_pareto_preferences, ParetoEvaluationMode,
    ParetoMetricBasis, ParetoObjective, ParetoPreferenceSpec, LO_REDACTED_IRI,
    LO_REDACTED_SHAPE_IRI, LO_SH_VIOLATION,
};
pub use rmeta_vocab::{
    is_rmeta_iri, lo_branch_graph_iri, removed_rmeta_primitive_local,
    removed_rmeta_replacement_hint, schema_epoch_graph_iri, MetaBindings, ALL_RMETA_VOCAB_IRIS,
    DEFAULT_EXPOSURE_MAX_FANOUT, HARD_CEILING_EXPOSURE_MAX_FANOUT, LO_BRANCHES_GRAPH,
    LO_BRANCH_GRAPH_PREFIX, LO_CLOCK_SUBJECT, LO_CONTROL_GRAPH, LO_DEFAULT_GRAPH_SENTINEL,
    LO_FEED_GRAPH, LO_LEDGER_GRAPH, LO_MARKINGS_GRAPH, LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH,
    LO_PROPOSALS_GRAPH, LO_SCHEMA_EPOCH_GRAPH_PREFIX, LO_SYS_ACTIVE_EPOCH, LO_SYS_ANY_OBJECT,
    LO_SYS_ARCHIVED_SLOT_FLOOR, LO_SYS_AUTHORITY_MODE, LO_SYS_BRANCH_BASE_REF,
    LO_SYS_BRANCH_BASE_STATE_GEN, LO_SYS_BRANCH_CREATED_AT_MS, LO_SYS_BRANCH_EXPIRES_AT_MS,
    LO_SYS_BRANCH_ISOLATE_BASE, LO_SYS_BRANCH_PARENT, LO_SYS_BRANCH_PERSISTENT,
    LO_SYS_BRANCH_TTL_MS, LO_SYS_CANCELLED, LO_SYS_CANONICAL_GRAPH, LO_SYS_CURSOR_WATERMARK,
    LO_SYS_DEFAULT_REQUIRED_MARKING, LO_SYS_DENIED_MARKING, LO_SYS_DUE_SIM_TIME, LO_SYS_DUE_TICK,
    LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN, LO_SYS_EVENT_ID, LO_SYS_EVENT_PAYLOAD_JSON,
    LO_SYS_EXPOSURE_PROPAGATION_ENABLED, LO_SYS_FACT_CURSOR, LO_SYS_FACT_OBSERVED_COUNT,
    LO_SYS_FACT_PREDICATE, LO_SYS_FACT_PROMOTED_EPOCH, LO_SYS_FEED_CURSOR, LO_SYS_FEED_EVENT_KIND,
    LO_SYS_FEED_GENERATION, LO_SYS_FEED_PAYLOAD_JSON, LO_SYS_FEED_TS_MS, LO_SYS_IDEMPOTENCY_DIGEST,
    LO_SYS_IDEMPOTENCY_KEY, LO_SYS_IDEMPOTENCY_RESULT_JSON, LO_SYS_LAST_PERSISTED_FEED_GEN,
    LO_SYS_LAST_PERSISTED_TXID, LO_SYS_LAST_RECONCILE_KEY, LO_SYS_LAST_RECONCILE_RESULT,
    LO_SYS_MARKINGS_GENERATION, LO_SYS_MARKING_POLICY_ENABLED, LO_SYS_MARKING_REIFIER_IRI,
    LO_SYS_MARKING_RULE, LO_SYS_MARKING_TARGET_IRI, LO_SYS_MARKING_TARGET_KIND,
    LO_SYS_MARKING_TRIPLE_TERM, LO_SYS_MECHANISMS_JSON, LO_SYS_MIN_RETAINED_FEED_GEN, LO_SYS_NS,
    LO_SYS_PRIORITY, LO_SYS_RECLASSIFY_TX_ID, LO_SYS_REPLACES_PREDICATE_SLOT,
    LO_SYS_REQUIRED_MARKING, LO_SYS_SCHEDULED_EVENT, LO_SYS_SIM_TIME, LO_SYS_SLOT_ARCHIVED_AT,
    LO_SYS_SLOT_COLLAPSED_AT, LO_SYS_SLOT_COLLAPSED_VALUE, LO_SYS_SLOT_CURSOR, LO_SYS_SLOT_STATUS,
    LO_SYS_TICK, LO_SYS_TIME_UNIT, LO_SYS_TOMBSTONE, LO_SYS_UPSTREAM_REV, LO_VIRTUAL_CLOCK_IRI,
    RMETA_ABOUT, RMETA_BELIEF, RMETA_BRIDGEABLE, RMETA_CANDIDATE, RMETA_CHANNEL,
    RMETA_COLLAPSE_GUARD, RMETA_CONFLICT, RMETA_CO_PRESENCE, RMETA_CURSOR, RMETA_ENTANGLED_WITH,
    RMETA_EPOCH, RMETA_EXPOSURE, RMETA_FALSE, RMETA_HOLDER, RMETA_IN_EPOCH, RMETA_IN_RULE_SET,
    RMETA_KEEP_OPEN, RMETA_MAX_FANOUT, RMETA_MEMBERSHIP, RMETA_NS, RMETA_ONTOLOGY_IRI,
    RMETA_ON_PROPERTY, RMETA_OPEN, RMETA_PERSPECTIVAL, RMETA_PERSPECTIVE, RMETA_PROLOGUE,
    RMETA_RULE, RMETA_RULE_SET, RMETA_SALIENCE, RMETA_SHAPES_TTL_RAW, RMETA_SIGNAL, RMETA_SOURCE,
    RMETA_SRL, RMETA_SRL_TEXT, RMETA_STALENESS_WINDOW, RMETA_SUPERSEDES, RMETA_TRUE, RMETA_TRUTH4,
    RMETA_TRUTH4_INDIVIDUALS, RMETA_TRUTH_VALUE, RMETA_TTL_RAW, RMETA_UNKNOWN, RMETA_VALID_FROM,
    RMETA_VALID_UNTIL, RMETA_WORLD_TRUTH,
};
pub use solver::{SolverDescriptor, SolverDeterminismGrade, SolverDomainKind};
pub use wave2_contract::{
    lo_bad_req, lo_conflict_err, now_epoch_ms, validate_user_delta_quads, CasTarget, ForkRequest,
    LoFeedEventDto, LoQuotaPolicy, LoWriteGate, LoWriteGateGuard, ReconcileMode,
    ReconcileRequestDto, ReconcileResponseDto, RefKindTag, RefSummaryDto, RippleCandidateInput,
    RippleClusterDto, RippleMetaDto, RippleQuadJson, TombstoneRing,
};
pub use wave3_contract::{
    format_bp_decimal, parse_bp_literal, quad_to_ripple_json, BeliefReclassifySpec,
    CollapseMenuDto, EliminatedCandidateDto, OpenLifecycleStatus, OpenQuotaConfig, OpenSlotRecord,
    ScopedShaclViolationDto,
};
