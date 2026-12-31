use crate::dimension::{DimensionRegistry, DimensionVector};
use crate::error::{SpiError, SpiResult};
use crate::mechanism::{FlowTemplate, GraphEffect, ThresholdRule};
use crate::observability::GateUpdate;
use crate::truth::{CognitionAssertion, EventVisibility, Truth4};
use rena_rdf::term::Quad;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";

pub const COG_NS: &str = "urn:rena:cognition:";
pub const COG_CLAIM: &str = "urn:rena:cognition:Claim";
pub const COG_ASSERTION: &str = "urn:rena:cognition:Assertion";
pub const COG_ABOUT: &str = "urn:rena:cognition:about";
pub const COG_WORLD_TRUTH: &str = "urn:rena:cognition:worldTruth";
pub const COG_HOLDER: &str = "urn:rena:cognition:holder";
pub const COG_KIND: &str = "urn:rena:cognition:kind";
pub const COG_CLAIM_PRED: &str = "urn:rena:cognition:claim";
pub const COG_TRUTH: &str = "urn:rena:cognition:truth";
pub const COG_SOURCE: &str = "urn:rena:cognition:source";
pub const COG_TIMESTAMP: &str = "urn:rena:cognition:timestamp";
pub const COG_VISIBILITY: &str = "urn:rena:cognition:visibility";
pub const COG_VISIBLE_TO: &str = "urn:rena:cognition:visibleTo";
pub const COG_OBSERVABLE_BY: &str = "urn:rena:cognition:observableBy";
pub const COG_CANNOT_OBSERVE: &str = "urn:rena:cognition:cannotObserve";

pub const WORLD_NS: &str = "urn:rena:world-vocab:";
pub const WORLD_BRANCH_META_TYPE: &str = "urn:rena:world-vocab:BranchMeta";
pub const WORLD_CURRENT_TIME: &str = "urn:rena:world-vocab:currentTime";
pub const WORLD_HEAD_DIGEST: &str = "urn:rena:world-vocab:headDigest";
pub const WORLD_THRESHOLD_ARMED: &str = "urn:rena:world-vocab:thresholdArmed";
pub const WORLD_THRESHOLD_ORDINAL: &str = "urn:rena:world-vocab:thresholdOrdinal";
pub const WORLD_THRESHOLD_LAST: &str = "urn:rena:world-vocab:thresholdLastValue";
pub const WORLD_EVENT_TYPE: &str = "urn:rena:world-vocab:CommittedEvent";
pub const WORLD_EVENT_ID: &str = "urn:rena:world-vocab:eventId";
pub const WORLD_EVENT_KIND: &str = "urn:rena:world-vocab:eventKind";
pub const WORLD_EVENT_TIME: &str = "urn:rena:world-vocab:eventTime";
pub const WORLD_TARGET_ENTITY: &str = "urn:rena:world-vocab:targetEntity";
pub const WORLD_CAUSE_REF: &str = "urn:rena:world-vocab:causeRef";
pub const WORLD_SUMMARY: &str = "urn:rena:world-vocab:summary";
pub const WORLD_OP_ID: &str = "urn:rena:world-vocab:operationId";
pub const WORLD_EVENT_VISIBILITY: &str = "urn:rena:world-vocab:eventVisibility";
pub const WORLD_EVENT_WITNESS: &str = "urn:rena:world-vocab:eventWitness";
pub const SYS_URN_PREFIX: &str = "urn:rena:sys:";
pub const WORLD_PREFIX_DECL: &str = "urn:rena:world-vocab:prefixDecl";
pub const WORLD_PREFIX_NAME: &str = "urn:rena:world-vocab:prefixName";
pub const WORLD_PREFIX_IRI: &str = "urn:rena:world-vocab:prefixIri";
pub const WORLD_MECHANISMS_JSON: &str = "urn:rena:world-vocab:mechanismsJson";
pub const WORLD_MECHANISMS_DIGEST: &str = "urn:rena:world-vocab:mechanismsDigest";
pub const WORLD_SCHEMA_DIGEST: &str = "urn:rena:world-vocab:schemaDigest";
pub const MECHANISM_ANCHOR_FORMAT_V1: &str = "rena-mechanism-bundle/1";
pub const HEAD_DIGEST_V2_PREFIX: &str = "v2:";

pub const PROV_NS: &str = "http://www.w3.org/ns/prov#";
pub const PROV_ENTITY: &str = "http://www.w3.org/ns/prov#Entity";
pub const PROV_ACTIVITY: &str = "http://www.w3.org/ns/prov#Activity";
pub const PROV_WAS_DERIVED_FROM: &str = "http://www.w3.org/ns/prov#wasDerivedFrom";
pub const PROV_WAS_REVISION_OF: &str = "http://www.w3.org/ns/prov#wasRevisionOf";
pub const PROV_WAS_GENERATED_BY: &str = "http://www.w3.org/ns/prov#wasGeneratedBy";
pub const PROV_USED: &str = "http://www.w3.org/ns/prov#used";
pub const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
pub const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
pub const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub const ST_NS: &str = "https://rena.dev/st#";

/// Returns `true` when `head` matches the legacy unprefixed 64-hex `v1` digest format.
pub fn is_legacy_v1_head_digest(head: &str) -> bool {
    head.len() == 64 && head.bytes().all(|b| b.is_ascii_hexdigit())
}

pub const WORLD_BRANCH_TYPE: &str = "urn:rena:world-vocab:Branch";
pub const WORLD_BASE_STATE_GRAPH: &str = "urn:rena:world-vocab:baseStateGraph";
pub const WORLD_STATE_FROZEN: &str = "urn:rena:world-vocab:stateFrozen";
pub const WORLD_INHERITS_DEFAULT_GRAPH: &str = "urn:rena:world-vocab:inheritsDefaultGraph";
pub const WORLD_BASE_NS: &str = "urn:rena:world-vocab:baseNs";
pub const WORLD_DEFAULT_PREFIX: &str = "urn:rena:world-vocab:defaultPrefix";
pub const WORLD_PARENT_BRANCH: &str = "urn:rena:world-vocab:parentBranch";
pub const WORLD_HEAD_SNAPSHOT: &str = "urn:rena:world-vocab:headSnapshot";
pub const WORLD_ACTIVITY_KIND: &str = "urn:rena:world-vocab:activityKind";
pub const WORLD_FORK_BASE_HEAD: &str = "urn:rena:world-vocab:forkBaseHead";
pub const WORLD_FORK_BASE_SNAPSHOT: &str = "urn:rena:world-vocab:forkBaseSnapshot";
pub const WORLD_INTENT_TYPE: &str = "urn:rena:world-vocab:IntentRecord";
pub const WORLD_INTENT_SEQ: &str = "urn:rena:world-vocab:intentSeq";
pub const WORLD_INTENT_KIND: &str = "urn:rena:world-vocab:intentKind";
pub const WORLD_INTENT_KERNEL_VERSION: &str = "urn:rena:world-vocab:intentKernelVersion";
pub const WORLD_INTENT_JSON: &str = "urn:rena:world-vocab:intentJson";

pub type WorldId = String;
pub type BranchId = String;
pub type ActorId = String;
pub type HeadDigest = String;

/// Named graph IRI helpers aligned with `docs/02-design/rena-world-engine.md` Section 4.
pub fn schema_graph_iri(world: &str) -> String {
    format!("urn:rena:world:{world}:schema")
}

pub fn branch_schema_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:schema")
}

pub fn state_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:state")
}

pub fn cognition_graph_iri(world: &str, branch: &str, actor: &str) -> String {
    let encoded_actor = pct_encode_segment(actor);
    format!("urn:rena:world:{world}:branch:{branch}:cognition:{encoded_actor}")
}

pub fn events_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:events")
}

pub fn branch_meta_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:meta")
}

pub fn branch_adds_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:adds")
}

pub fn branch_deletes_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:deletes")
}

pub fn branch_ec_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:ec")
}

pub fn branch_schema_inferred_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:schema_inferred")
}

fn pct_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// Prefix table allowing compact CURIEs (`gd:Open`) and full IRIs to resolve uniformly.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrefixMap {
    pub prefixes: BTreeMap<String, String>,
}

impl PrefixMap {
    pub fn with_standard_defaults() -> Self {
        let mut prefixes = BTreeMap::new();
        prefixes.insert(
            "rdf".into(),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#".into(),
        );
        prefixes.insert(
            "rdfs".into(),
            "http://www.w3.org/2000/01/rdf-schema#".into(),
        );
        prefixes.insert("xsd".into(), "http://www.w3.org/2001/XMLSchema#".into());
        prefixes.insert("cog".into(), COG_NS.into());
        Self { prefixes }
    }

    pub fn insert(&mut self, prefix: impl Into<String>, namespace: impl Into<String>) {
        self.prefixes.insert(prefix.into(), namespace.into());
    }

    pub fn expand(&self, term: &str) -> String {
        if term.starts_with("http://") || term.starts_with("https://") || term.starts_with("urn:") {
            return term.to_string();
        }
        if let Some((prefix, local)) = term.split_once(':') {
            if let Some(ns) = self.prefixes.get(prefix) {
                return format!("{ns}{local}");
            }
        }
        term.to_string()
    }

    pub fn compact(&self, iri: &str) -> String {
        for (prefix, ns) in &self.prefixes {
            if let Some(local) = iri.strip_prefix(ns.as_str()) {
                return format!("{prefix}:{local}");
            }
        }
        iri.to_string()
    }

    pub fn remap_iris(&self, map: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut expanded = BTreeMap::new();
        for (k, v) in map {
            expanded.insert(self.expand(k), self.expand(v));
        }
        expanded
    }
}

/// Unique key addressing a continuous scalar stock on a specific RDF entity and predicate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StockKey {
    pub entity: String,
    pub property: String,
}

/// Snapshot of continuous stock values at simulation time `time`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ContinuousSnapshot {
    pub time: f64,
    pub stocks: BTreeMap<StockKey, f64>,
    #[serde(default)]
    pub threshold_states: BTreeMap<String, ThresholdState>,
}

/// Discrete threshold crossing detector state extracted from `crates/rena-causal-volume/src/solver.rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdState {
    pub armed: bool,
    pub ordinal: u64,
    pub last_value: f64,
}

impl Default for ThresholdState {
    fn default() -> Self {
        Self {
            armed: true,
            ordinal: 0,
            last_value: 0.0,
        }
    }
}

/// Lossless tuple key identifying a discrete threshold crossing occurrence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EventKey {
    pub boundary_id: String,
    pub threshold_id: String,
    pub crossing_ordinal: u64,
}

impl EventKey {
    pub fn index(&self) -> SpiResult<String> {
        serde_json::to_string(&(&self.boundary_id, &self.threshold_id, self.crossing_ordinal))
            .map_err(|e| SpiError::ParseError(format!("failed to serialize EventKey: {e}")))
    }
}

fn is_default_integrator(kind: &crate::dynamics::IntegratorKind) -> bool {
    *kind == crate::dynamics::IntegratorKind::Rk4
}

/// Integration budget controlling ODE horizon steps, solver selection, and zero-crossing tolerance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationBudget {
    pub dt: f64,
    pub max_substeps: usize,
    pub root_tol: f64,
    pub boundary_id: String,
    #[serde(default, skip_serializing_if = "is_default_integrator")]
    pub integrator: crate::dynamics::IntegratorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtol: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atol: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_dt: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dt: Option<f64>,
}

impl Default for IntegrationBudget {
    fn default() -> Self {
        Self {
            dt: 0.1,
            max_substeps: 10_000,
            root_tol: 1e-7,
            boundary_id: "default".into(),
            integrator: crate::dynamics::IntegratorKind::Rk4,
            rtol: None,
            atol: None,
            min_dt: None,
            max_dt: None,
        }
    }
}

/// Concrete bound flow equation compiled from a `FlowTemplate` matching current topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveFlowInstance {
    pub template_id: String,
    pub matched_entity: String,
    pub env_entities: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_multi_entities: BTreeMap<String, Vec<String>>,
    pub rate_expression: String,
    pub rate_unit: DimensionVector,
    pub outflow: Option<StockKey>,
    pub inflow: Option<StockKey>,
}

/// Concrete bound threshold monitor compiled from a `ThresholdRule` over current topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveThresholdInstance {
    pub threshold_id: String,
    pub rule_id: String,
    pub matched_entity: String,
    pub rule: ThresholdRule,
}

/// Compiled hybrid dynamical system valid while discrete graph topology remains unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledDynamics {
    pub world_head: HeadDigest,
    pub compiled_at: f64,
    pub prefixes: PrefixMap,
    pub registry: DimensionRegistry,
    pub entity_scalars: BTreeMap<String, BTreeMap<String, f64>>,
    pub entity_strings: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub entity_multi_strings: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    pub stock_keys: Vec<StockKey>,
    pub flows: Vec<ActiveFlowInstance>,
    pub thresholds: Vec<ActiveThresholdInstance>,
    pub templates: Vec<FlowTemplate>,
    #[serde(default)]
    pub aux_instances: Vec<crate::dynamics::CompiledAuxInstance>,
    #[serde(default)]
    pub lookup_tables: BTreeMap<String, crate::dynamics::LookupTable>,
    #[serde(default)]
    pub delay_chains: Vec<crate::dynamics::CompiledDelayChain>,
    #[serde(default)]
    pub stock_boundaries: BTreeMap<StockKey, crate::dynamics::CompiledStockBoundary>,
    #[serde(default)]
    pub calibration_sources: BTreeMap<String, crate::dynamics::CalibrationSource>,
}

/// Triggered hybrid event emitted during continuous ODE integration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggeredThreshold {
    pub key: EventKey,
    pub rule_id: String,
    pub target_entity: String,
    pub emit_event: String,
    pub crossing_time: f64,
    pub margin_before: f64,
    pub margin_after: f64,
    pub effects: Vec<GraphEffect>,
}

/// Output segment of integrating a `CompiledDynamics` system up to horizon or first event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationSegment {
    pub start_time: f64,
    pub end_time: f64,
    pub stopped_at_event: bool,
    pub stocks: BTreeMap<StockKey, f64>,
    pub threshold_states: BTreeMap<String, ThresholdState>,
    pub triggered: Vec<TriggeredThreshold>,
    pub substeps_taken: usize,
}

/// Immutable domain event recorded in `events` graph upon CAS commit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommittedEvent {
    pub event_id: String,
    pub kind: String,
    pub time: f64,
    pub target_entity: String,
    #[serde(default)]
    pub cause_ref: Option<String>,
    pub summary: String,
    pub head_digest: String,
    #[serde(
        default,
        skip_serializing_if = "EventVisibility::is_public_by_exposure"
    )]
    pub visibility: EventVisibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal_cursor: Option<u64>,
}

/// Pure RDF/epistemic/numeric state delta submitted to `WorldStore::commit_cas`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorldDelta {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub new_time: Option<f64>,
    pub quad_deletes: Vec<Quad>,
    pub quad_inserts: Vec<Quad>,
    pub cognition_adds: Vec<CognitionAssertion>,
    pub threshold_updates: BTreeMap<String, ThresholdState>,
    pub events: Vec<CommittedEvent>,
    pub updated_mechanisms: Option<crate::mechanism::MechanismBundle>,
    pub schema_inferred_quads: Option<Vec<Quad>>,
    pub gate_updates: Vec<GateUpdate>,
    pub reveal_cursor: Option<u64>,
}

/// Idempotency and causality metadata accompanying each step commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReceiptMeta {
    pub operation_id: String,
    pub actor: Option<String>,
    pub cause: String,
}

/// Immutable commit confirmation returned by `WorldStore::commit_cas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitReceipt {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub previous_head: HeadDigest,
    pub new_head: HeadDigest,
    pub committed_time: f64,
    pub events_committed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
}

pub use crate::fact_value::{FactTripleTerm, FactValue, MAX_FACT_TERM_DEPTH};

/// Strictly non-interfering epistemic projection visible to a single actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorView {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub actor: ActorId,
    pub current_time_bits: u64,
    pub prefixes: PrefixMap,
    /// Deterministic sorted RDF fact quads with `cog:worldTruth` completely stripped.
    pub visible_facts: Vec<(String, String, FactValue)>,
    /// Assertions belonging solely to `actor`.
    pub assertions: Vec<CognitionAssertion>,
    /// Aggregated Belnap Truth4 verdict per claim IRI derived solely from `assertions`.
    pub claim_truths: BTreeMap<String, Truth4>,
}

/// Symbolic condition expression evaluated under four-valued epistemic semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionExpr {
    ClaimHolds { claim: String },
    And(Vec<ConditionExpr>),
    Or(Vec<ConditionExpr>),
    Not(Box<ConditionExpr>),
}

/// Goal specification for Phase M2 `HybridPlanner`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoalSpec {
    pub target_expression: String,
    pub horizon: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_actors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_schemas: Vec<String>,
}

/// Search budget bounds for Phase M2 `HybridPlanner`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchBudget {
    pub max_depth: usize,
    pub beam_width: usize,
    pub max_expansions: usize,
}

/// Minimal structural bottleneck core explaining unreachability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckCore {
    pub reason: String,
    pub blocked_rules: Vec<String>,
}

/// Witness search outcome for Phase M2 `HybridPlanner`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlanSearchResult {
    FeasibleWitnesses(Vec<Vec<String>>),
    Unreachable(BottleneckCore),
    BudgetExhausted,
}

/// Sensitivity tipping point discovered by perturbation scanning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TippingPoint {
    pub intervention_summary: String,
    pub critical_time: f64,
    pub sensitivity_score: f64,
}

/// Forward consequence preview supplied to `DecisionPolicy`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionConsequencePreview {
    pub action_index: usize,
    pub predicted_deltas: BTreeMap<String, f64>,
    pub triggered_events: Vec<String>,
}

/// Selected discrete action returned by `DecisionPolicy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub chosen_index: usize,
    pub rationale: String,
}

/// Contextual envelope inspected by `AdmissionHook` before/after each step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepContext {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub expected_head: HeadDigest,
    pub actor: Option<ActorId>,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<rena_plugin_spi::PluginCaller>,
}

/// Persistent branch metadata stored in `urn:rena:world:{w}:branch:{b}:meta` (DEC-021).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchMetadata {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub base_ns: String,
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_branch: Option<BranchId>,
    pub base_state_graph: String,
    pub state_frozen: bool,
    pub inherits_default_graph: bool,
    pub current_time: f64,
    pub head_digest: HeadDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_snapshot_iri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_digest: Option<String>,
    pub has_mechanisms: bool,
}
