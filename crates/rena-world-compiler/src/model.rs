use rena_world_spi::{
    ActionSchema, ClockSpec, FlowEndpoint, FlowMatch, GraphEffect, MechanismBundle,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Progressive formalization stage tracked during L0 -> L1 -> L2 world compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProgressiveLevel {
    L0TextDraft,
    L1StructuredOntology,
    L2ExecutableBundle,
}

/// Dimension metadata declared inside an isomorphic counterfactual draft.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DraftDimensions {
    #[serde(default)]
    pub base: Vec<String>,
    #[serde(default)]
    pub conversions: Vec<serde_json::Value>,
}

/// Scalar stock seed declared on `<Entity>.<property>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftStockSpec {
    pub value: f64,
    pub unit: String,
}

/// Continuous flow definition in an isomorphic benchmark draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftFlowSpec {
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "match")]
    pub match_spec: Option<FlowMatch>,
    #[serde(default)]
    pub active_when: Option<String>,
    pub rate_expression: String,
    pub rate_unit: String,
    #[serde(default)]
    pub outflow: Option<FlowEndpoint>,
    #[serde(default)]
    pub inflow: Option<FlowEndpoint>,
}

/// Threshold zero-crossing rule in an isomorphic benchmark draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftThresholdSpec {
    pub id: String,
    #[serde(default)]
    pub match_type: Option<String>,
    pub condition: String,
    pub direction: String,
    pub emit_event: String,
    #[serde(default)]
    pub graph_effects: Vec<GraphEffect>,
}

/// Initial holder epistemic stance on a claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftAssertion {
    pub holder: String,
    pub kind: String,
    pub truth: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// Objective claim truth paired with per-actor assertions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftEpistemicEntry {
    pub claim: String,
    pub world_truth: String,
    #[serde(default)]
    pub assertions: Vec<DraftAssertion>,
}

/// Discrete event inside a named counterfactual perturbation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftPerturbationEvent {
    pub day: f64,
    #[serde(rename = "type")]
    pub event_type: String,
    pub actor: String,
    pub target: String,
    #[serde(default)]
    pub delta: Option<f64>,
    #[serde(default)]
    pub claim: Option<String>,
    #[serde(default)]
    pub truth: Option<String>,
}

/// Counterfactual test scenario appended to an isomorphic benchmark draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftPerturbation {
    pub id: String,
    #[serde(default)]
    pub events: Vec<DraftPerturbationEvent>,
    #[serde(default)]
    pub expected_causal_consequences: Vec<String>,
}

/// Complete domain-neutral isomorphic benchmark draft (`rena-world-isomorphic-benchmark/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IsomorphicBenchmarkDraft {
    pub contract: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub clock: Option<ClockSpec>,
    #[serde(default)]
    pub dimensions: DraftDimensions,
    #[serde(default)]
    pub actors: Vec<String>,
    #[serde(default)]
    pub entity_types: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub default_scalars: BTreeMap<String, BTreeMap<String, f64>>,
    #[serde(default)]
    pub initial_stocks: BTreeMap<String, DraftStockSpec>,
    #[serde(default)]
    pub flow_templates: Vec<DraftFlowSpec>,
    #[serde(default)]
    pub threshold_rules: Vec<DraftThresholdSpec>,
    #[serde(default)]
    pub action_schemas: Vec<ActionSchema>,
    #[serde(default)]
    pub initial_epistemic_ledger: Vec<DraftEpistemicEntry>,
    #[serde(default)]
    pub counterfactual_perturbations: Vec<DraftPerturbation>,
}

/// Executable L1+L2 artifact emitted by progressive or narrative compilers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledWorldPackage {
    pub level: ProgressiveLevel,
    pub benchmark_id: String,
    pub base_ns: String,
    pub prefix: String,
    pub turtle: String,
    pub mechanism_bundle: MechanismBundle,
    #[serde(default)]
    pub entities_by_type: BTreeMap<String, Vec<String>>,
    pub host_entities: Vec<String>,
    pub sanctuary_entities: Vec<String>,
}

/// Private chapter entry in `rena-private-corpus-mount/1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateChapterRef {
    pub id: String,
    pub title: String,
    pub relative_txt_path: String,
    pub sha256: String,
}

/// Expected epistemic stance checked when probing private mount extractions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedClaimSpec {
    pub id: String,
    pub holder: String,
    pub kind: String,
    pub truth: String,
}

/// Private benchmark corpus mount contract (`rena-private-corpus-mount/1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateCorpusMount {
    pub contract: String,
    pub work_id: String,
    pub mount_env_var: String,
    pub chapters: Vec<PrivateChapterRef>,
    #[serde(default)]
    pub expected_entities: Vec<String>,
    #[serde(default)]
    pub expected_claims: Vec<ExpectedClaimSpec>,
}

/// Verified chapter text and digest returned by `load_and_verify_private_mount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedChapterText {
    pub id: String,
    pub title: String,
    pub sha256: String,
    pub byte_len: usize,
    pub text: String,
}

/// Verified private corpus mount holding only cryptographically checked chapter slices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPrivateMount {
    pub work_id: String,
    pub expected_entities: Vec<String>,
    pub expected_claims: Vec<ExpectedClaimSpec>,
    pub chapters: Vec<VerifiedChapterText>,
}

/// Deterministic L0 mention summary extracted without copying source prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L0ExtractionSummary {
    pub level: ProgressiveLevel,
    pub work_id: String,
    pub chapter_count: usize,
    pub total_bytes: usize,
    pub entity_mentions: BTreeMap<String, usize>,
    pub covered_entities: Vec<String>,
    pub missing_entities: Vec<String>,
    pub registered_claims: usize,
}
