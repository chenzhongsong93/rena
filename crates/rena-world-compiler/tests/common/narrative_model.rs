use rena_world_compiler::{DraftAssertion, DraftDimensions, DraftStockSpec};
use rena_world_spi::{
    ActionSchema, AnchorSpec, ClockSpec, CognitionAssertion, FlowTemplate, GraphEffect,
    MechanismPatch, ThresholdRule,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const NARRATIVE_WORLD_CONTRACT_V1: &str = "rena-narrative-world/1";
pub const NARRATIVE_MUTATION_CONTRACT_V1: &str = "rena-narrative-mutation/1";

fn default_true() -> bool {
    true
}

fn default_rate() -> f64 {
    1.0
}

fn default_clue_kind() -> String {
    "Clue".into()
}

fn default_assertion_kind() -> String {
    "Report".into()
}

fn default_mutation_contract() -> String {
    NARRATIVE_MUTATION_CONTRACT_V1.into()
}

/// Actor specification inside `rena-narrative-world/1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeActorSpec {
    pub id: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub faction: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
}

/// Location/room node specification inside `rena-narrative-world/1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeLocationSpec {
    pub id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
}

/// Directed or bidirectional door/passage linking two locations with optional locks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeDoorSpec {
    pub id: String,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub bidirectional: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub key_item: Option<String>,
    #[serde(default)]
    pub required_claim: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
}

/// Collectible or combinable physical item inside `rena-narrative-world/1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeItemSpec {
    pub id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub unlocks_door: Option<String>,
    #[serde(default)]
    pub combines_with: Option<String>,
    #[serde(default)]
    pub combines_into: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
}

/// Epistemic claim, clue, secret, testimony, or alibi inside `rena-narrative-world/1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrativeClueSpec {
    pub id: String,
    #[serde(default = "default_clue_kind")]
    pub kind: String,
    pub world_truth: String,
    #[serde(default)]
    pub about: Vec<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub discoverable_truth: Option<String>,
    #[serde(default)]
    pub assertions: Vec<DraftAssertion>,
}

/// Dynamic countdown/numeric timer compiled into per-timer ODE flow + threshold trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeTimerSpec {
    pub id: String,
    #[serde(default)]
    pub property: Option<String>,
    pub initial: f64,
    pub unit: String,
    #[serde(default = "default_rate")]
    pub rate: f64,
    #[serde(default)]
    pub rate_expression: Option<String>,
    #[serde(default)]
    pub active_when: Option<String>,
    #[serde(default)]
    pub armed: Option<bool>,
    #[serde(default)]
    pub trigger_at: Option<f64>,
    #[serde(default)]
    pub direction: Option<String>,
    pub emit_event: String,
    #[serde(default)]
    pub on_trigger: Vec<GraphEffect>,
    #[serde(default)]
    pub location: Option<String>,
}

/// Relational/psychological link between entities carrying continuous stocks (e.g. trust/suspicion).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeRelationshipSpec {
    pub id: String,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
}

/// Generic declarative narrative world draft (`rena-narrative-world/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NarrativeWorldDraft {
    pub contract: String,
    #[serde(alias = "benchmark_id")]
    pub world_id: String,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub dimensions: DraftDimensions,
    #[serde(default)]
    pub clock: Option<ClockSpec>,
    #[serde(default)]
    pub actors: Vec<NarrativeActorSpec>,
    #[serde(default)]
    pub locations: Vec<NarrativeLocationSpec>,
    #[serde(default)]
    pub doors: Vec<NarrativeDoorSpec>,
    #[serde(default)]
    pub items: Vec<NarrativeItemSpec>,
    #[serde(default)]
    pub clues: Vec<NarrativeClueSpec>,
    #[serde(default)]
    pub timers: Vec<NarrativeTimerSpec>,
    #[serde(default)]
    pub relationships: Vec<NarrativeRelationshipSpec>,
    #[serde(default)]
    pub anchors: Vec<AnchorSpec>,
    #[serde(default)]
    pub stocks: BTreeMap<String, DraftStockSpec>,
    #[serde(default)]
    pub flows: Vec<FlowTemplate>,
    #[serde(default)]
    pub triggers: Vec<ThresholdRule>,
    #[serde(default)]
    pub actions: Vec<ActionSchema>,
    #[serde(default = "default_true")]
    pub include_standard_actions: bool,
    #[serde(default)]
    pub standard_action_sets: Vec<String>,
}

/// Runtime assertion insertion referencing an existing or newly added claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrativeAssertionSpec {
    pub claim: String,
    pub holder: String,
    #[serde(default = "default_assertion_kind")]
    pub kind: String,
    pub truth: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// Declarative triple update `{ subject, predicate, value }` on an active branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrativePropertyUpdate {
    pub subject: String,
    pub predicate: String,
    pub value: String,
}

/// Runtime incremental narrative evolution payload (`rena-narrative-mutation/1`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NarrativeWorldMutation {
    #[serde(default = "default_mutation_contract")]
    pub contract: String,
    #[serde(default)]
    pub add_actors: Vec<NarrativeActorSpec>,
    #[serde(default)]
    pub add_locations: Vec<NarrativeLocationSpec>,
    #[serde(default)]
    pub add_doors: Vec<NarrativeDoorSpec>,
    #[serde(default)]
    pub add_items: Vec<NarrativeItemSpec>,
    #[serde(default)]
    pub add_clues: Vec<NarrativeClueSpec>,
    #[serde(default)]
    pub add_assertions: Vec<NarrativeAssertionSpec>,
    #[serde(default)]
    pub add_timers: Vec<NarrativeTimerSpec>,
    #[serde(default)]
    pub add_relationships: Vec<NarrativeRelationshipSpec>,
    #[serde(default)]
    pub add_anchors: Vec<AnchorSpec>,
    #[serde(default)]
    pub set_stocks: BTreeMap<String, DraftStockSpec>,
    #[serde(default)]
    pub set_properties: Vec<NarrativePropertyUpdate>,
    #[serde(default)]
    pub mechanism_patch: Option<MechanismPatch>,
}

/// Compiled runtime mutation delta ready for atomic CAS commit + Tier-2 patch promotion.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledNarrativeMutation {
    pub turtle_inserts: String,
    pub double_updates: Vec<(String, String, f64)>,
    pub property_updates: Vec<(String, String, String)>,
    pub cognition_adds: Vec<CognitionAssertion>,
    pub mechanism_patch: Option<MechanismPatch>,
}
