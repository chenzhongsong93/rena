//! Pure contract & intermediate-representation crate (L5a) for Rena ON-HDS.

pub use rena_plugin_spi as plugin;
pub use rena_plugin_spi::{
    CallerPrincipalKind, McpProfile, PluginCaller, PluginHealth, PluginKind, PluginManifest,
    PluginRegistry, PluginResult, RenaPlugin, PLUGIN_CONTRACT_V1,
};

pub mod canonize;
pub mod diag;
pub mod dimension;
pub mod dynamics;
pub mod error;
pub mod fact_value;
pub mod head;
pub mod mech_vocab;
pub mod mechanism;
pub mod model;
pub mod observability;
pub mod proposal;
pub mod quota;
pub mod reader;
pub mod traits;
pub mod truth;

pub use canonize::*;
pub use diag::*;
pub use head::*;
pub use mech_vocab::*;
pub use observability::*;
pub use proposal::{
    branch_proposals_graph_iri, format_rfc3339_utc_secs, parse_rfc3339_utc_secs,
    proposal_subject_iri, sha256_hex, validate_proposal_id, ProposalDecideAction,
    ProposalDecideRequest, ProposalPayload, ProposalQueryFilter, ProposalRecord, ProposalStatus,
    ProposalSubmitRequest, ProposalWorkAction, ProposalWorkRequest, DEFAULT_PROPOSAL_ANCHORED_AT,
    DEFAULT_PROPOSAL_TTL_SECONDS, MAX_PROPOSAL_TTL_SECONDS,
};
pub use quota::{
    BranchGcReport, BranchGcRequest, BranchQuotaPolicy, DEFAULT_MAX_ACTIVE_PROPOSALS_PER_BRANCH,
    DEFAULT_MAX_BRANCHES_PER_DATASET, DEFAULT_MAX_CAUSAL_PAYLOAD_BYTES,
};
pub use reader::*;

pub use dimension::{DimensionRegistry, DimensionVector, Quantity, UnitConversion};
pub use dynamics::{
    is_sys_delay_entity, validate_dynamics_specs, validate_equation_spec, AuxFormula, BoundaryKind,
    BoundedStockSpec, CalibrationSource, CompiledAuxInstance, CompiledDelayChain,
    CompiledStockBoundary, DelayMagnitude, DelaySpec, EquationSpec, IntegratorKind, LookupTable,
    Polarity, QualitativeDriver, MAX_AUX_FORMULAS, MAX_DELAY_CHAINS, MAX_DELAY_ORDER,
    MAX_LOOKUP_POINTS, SYS_DELAY_LEVEL_PROP, SYS_DELAY_PREFIX,
};
pub use error::{format_cas_conflict, SpiError, SpiResult};
pub use mechanism::{
    ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema, ClockSpec, CrossingDirection,
    DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate, GraphEffect, GroundedAction,
    InvariantCheck, MechanismAnchorEnvelope, MechanismBundle, MechanismPatch, NumericDomainSpec,
    PatchTrajectoryDiff, PatchValidationReport, ThresholdRule,
};
pub use model::{
    branch_adds_graph_iri, branch_deletes_graph_iri, branch_ec_graph_iri, branch_meta_graph_iri,
    branch_schema_graph_iri, branch_schema_inferred_graph_iri, cognition_graph_iri,
    events_graph_iri, is_legacy_v1_head_digest, schema_graph_iri, state_graph_iri,
    ActionConsequencePreview, ActiveFlowInstance, ActiveThresholdInstance, ActorId, ActorView,
    BottleneckCore, BranchId, BranchMetadata, CommitReceipt, CommittedEvent, CompiledDynamics,
    ConditionExpr, ContinuousSnapshot, EventKey, FactTripleTerm, FactValue, GoalSpec, HeadDigest,
    IntegrationBudget, IntegrationSegment, PlanSearchResult, PolicyDecision, PrefixMap,
    SearchBudget, StepContext, StepReceiptMeta, StockKey, ThresholdState, TippingPoint,
    TriggeredThreshold, WorldDelta, WorldId, COG_ABOUT, COG_ASSERTION, COG_CANNOT_OBSERVE,
    COG_CLAIM, COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_NS, COG_OBSERVABLE_BY, COG_SOURCE,
    COG_TIMESTAMP, COG_TRUTH, COG_VISIBILITY, COG_VISIBLE_TO, COG_WORLD_TRUTH,
    HEAD_DIGEST_V2_PREFIX, MAX_FACT_TERM_DEPTH, MECHANISM_ANCHOR_FORMAT_V1, PROV_ACTIVITY,
    PROV_ENTITY, PROV_NS, PROV_USED, PROV_WAS_DERIVED_FROM, PROV_WAS_GENERATED_BY,
    PROV_WAS_REVISION_OF, RDFS_SUBCLASS_OF, RDF_REIFIES, RDF_TYPE, ST_NS, SYS_URN_PREFIX,
    WORLD_ACTIVITY_KIND, WORLD_BASE_NS, WORLD_BASE_STATE_GRAPH, WORLD_BRANCH_META_TYPE,
    WORLD_BRANCH_TYPE, WORLD_CAUSE_REF, WORLD_CURRENT_TIME, WORLD_DEFAULT_PREFIX, WORLD_EVENT_ID,
    WORLD_EVENT_KIND, WORLD_EVENT_TIME, WORLD_EVENT_TYPE, WORLD_EVENT_VISIBILITY,
    WORLD_EVENT_WITNESS, WORLD_FORK_BASE_HEAD, WORLD_FORK_BASE_SNAPSHOT, WORLD_HEAD_DIGEST,
    WORLD_HEAD_SNAPSHOT, WORLD_INHERITS_DEFAULT_GRAPH, WORLD_INTENT_JSON,
    WORLD_INTENT_KERNEL_VERSION, WORLD_INTENT_KIND, WORLD_INTENT_SEQ, WORLD_INTENT_TYPE,
    WORLD_MECHANISMS_DIGEST, WORLD_MECHANISMS_JSON, WORLD_NS, WORLD_OP_ID, WORLD_PARENT_BRANCH,
    WORLD_PREFIX_DECL, WORLD_PREFIX_IRI, WORLD_PREFIX_NAME, WORLD_SCHEMA_DIGEST,
    WORLD_STATE_FROZEN, WORLD_SUMMARY, WORLD_TARGET_ENTITY, WORLD_THRESHOLD_ARMED,
    WORLD_THRESHOLD_LAST, WORLD_THRESHOLD_ORDINAL, XSD_BOOLEAN, XSD_DECIMAL, XSD_DOUBLE,
    XSD_INTEGER,
};
pub use traits::{
    ActionGrounder, AdmissionHook, DecisionPolicy, DynamicsKernel, EpistemicEngine, HybridPlanner,
    ScratchWorld, WorldStore, WorldView,
};
pub use truth::*;
