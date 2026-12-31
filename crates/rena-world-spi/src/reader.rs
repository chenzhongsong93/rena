//! Reader cursor replay, genesis baseline, and scoped-alias SPI contracts (`WP-P2-2c`, `DEC-009`).

use crate::canonize::{IntentKind, IntentQuad, IntentRecord, IntentTerm};
use crate::error::SpiResult;
use crate::model::{
    BranchId, CommittedEvent, FactValue, HeadDigest, PrefixMap, StepReceiptMeta, WorldDelta,
    WorldId,
};
use crate::observability::{GateUpdate, WriteGate, WriteGateMode};
use crate::truth::{CognitionAssertion, Truth4};
use rena_rdf::term::{NamedNode, Quad, Term};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const WORLD_EVENT_REVEAL_CURSOR: &str = "urn:rena:world-vocab:revealCursor";
pub const WORLD_GENESIS_TYPE: &str = "urn:rena:world-vocab:BranchGenesis";
pub const WORLD_GENESIS_JSON: &str = "urn:rena:world-vocab:genesisJson";
pub const WORLD_SCOPED_ALIAS_TYPE: &str = "urn:rena:world-vocab:ScopedAlias";
pub const WORLD_ALIAS_CANONICAL: &str = "urn:rena:world-vocab:aliasCanonical";
pub const WORLD_ALIAS_TEXT: &str = "urn:rena:world-vocab:aliasText";
pub const WORLD_ALIAS_MIN_CURSOR: &str = "urn:rena:world-vocab:aliasMinCursor";
pub const WORLD_ALIAS_EVENT_ID: &str = "urn:rena:world-vocab:aliasEventId";
pub const WORLD_ALIAS_VISIBLE_TO: &str = "urn:rena:world-vocab:aliasVisibleTo";

/// Pure RDF 1.1 alias scope metadata stored in `:aliases` (`WP-P2-2c`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScopedAliasEntry {
    pub canonical_iri: String,
    pub alias_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_reveal_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub visible_to: BTreeSet<String>,
}

/// Serializable write-gate mutation stored inside committed `IntentRecord` effects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordedGateUpdate {
    Set(IntentQuad, String, BTreeSet<String>),
    Union(IntentQuad, BTreeSet<String>),
    Clear(IntentQuad),
}

fn gk(s: &Term, p: &NamedNode, o: &Term) -> IntentQuad {
    IntentQuad {
        g: None,
        s: IntentTerm::from_term(s),
        p: p.0.clone(),
        o: IntentTerm::from_term(o),
    }
}

impl RecordedGateUpdate {
    pub fn from_gate_update(upd: &GateUpdate) -> Self {
        let gkey = |k: &(Term, NamedNode, Term)| gk(&k.0, &k.1, &k.2);
        match upd {
            GateUpdate::Set(g) => {
                let k = gk(&g.subject, &g.predicate, &g.object);
                Self::Set(k, g.mode.code().into(), g.observers.clone())
            }
            GateUpdate::UnionObservers { key, observers } => {
                Self::Union(gkey(key), observers.clone())
            }
            GateUpdate::Clear(key) => Self::Clear(gkey(key)),
        }
    }

    pub fn to_gate_update(&self) -> SpiResult<GateUpdate> {
        let k = |iq: &IntentQuad| {
            let q = iq.to_quad();
            (q.s, q.p, q.o)
        };
        Ok(match self {
            Self::Set(q, m, obs) => {
                let (s, p, o) = k(q);
                let mode = WriteGateMode::from_code(m)?;
                GateUpdate::Set(WriteGate {
                    subject: s,
                    predicate: p,
                    object: o,
                    mode,
                    observers: obs.clone(),
                })
            }
            Self::Union(q, obs) => GateUpdate::UnionObservers {
                key: k(q),
                observers: obs.clone(),
            },
            Self::Clear(q) => GateUpdate::Clear(k(q)),
        })
    }

    pub fn is_set_or_union(&self) -> bool {
        matches!(self, Self::Set(..) | Self::Union(..))
    }
}

/// Net state/cognition/gate/event effects captured per committed `IntentRecord` (`WP-P2-2c`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CommittedStateEffects {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_time_bits: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deletes: Vec<IntentQuad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inserts: Vec<IntentQuad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cognition_adds: Vec<CognitionAssertion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_updates: Vec<RecordedGateUpdate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<CommittedEvent>,
}

impl CommittedStateEffects {
    pub fn from_delta(delta: &WorldDelta) -> Self {
        let strip = |qs: &[Quad]| qs.iter().map(|q| gk(&q.s, &q.p, &q.o)).collect();
        let gu = delta
            .gate_updates
            .iter()
            .map(RecordedGateUpdate::from_gate_update);
        Self {
            new_time_bits: delta.new_time.map(f64::to_bits),
            deletes: strip(&delta.quad_deletes),
            inserts: strip(&delta.quad_inserts),
            cognition_adds: delta.cognition_adds.clone(),
            gate_updates: gu.collect(),
            events: delta.events.clone(),
        }
    }
}

/// Immutable branch genesis snapshot at `reveal_cursor = 0` (`WP-P2-2c`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BranchGenesis {
    pub initial_time_bits: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_triples: Vec<IntentQuad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<CognitionAssertion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<RecordedGateUpdate>,
}

impl BranchGenesis {
    pub fn from_parts<'a>(
        initial_time: f64,
        triples: impl IntoIterator<Item = &'a (Term, NamedNode, Term)>,
        assertions: impl IntoIterator<Item = &'a CognitionAssertion>,
        gates: &[WriteGate],
    ) -> Self {
        let rgu = |w: &WriteGate| RecordedGateUpdate::from_gate_update(&GateUpdate::Set(w.clone()));
        Self {
            initial_time_bits: initial_time.to_bits(),
            state_triples: triples.into_iter().map(|(s, p, o)| gk(s, p, o)).collect(),
            assertions: assertions.into_iter().cloned().collect(),
            gates: gates.iter().map(rgu).collect(),
        }
    }
}

pub fn build_recorded_intents(
    delta: &WorldDelta,
    meta: &StepReceiptMeta,
    intents: &[IntentRecord],
) -> Vec<IntentRecord> {
    let eff = CommittedStateEffects::from_delta(delta);
    let iq = |qs: &[Quad]| qs.iter().map(IntentQuad::from_quad).collect();
    if intents.is_empty() {
        let kind = IntentKind::Mutate {
            deletes: iq(&delta.quad_deletes),
            inserts: iq(&delta.quad_inserts),
            cognition_adds: delta.cognition_adds.clone(),
        };
        let mut rec =
            IntentRecord::new(0, &meta.operation_id, meta.actor.clone(), &meta.cause, kind);
        rec.reveal_cursor = delta.reveal_cursor;
        rec.effects = Some(eff);
        return vec![rec];
    }
    let any_eff = intents.iter().any(|r| r.effects.is_some());
    let last = intents.len() - 1;
    intents
        .iter()
        .enumerate()
        .map(|(idx, orig)| {
            let mut r = orig.clone();
            r.inherited = false;
            r.reveal_cursor = r.reveal_cursor.or(delta.reveal_cursor);
            if r.effects.is_none() {
                let keep = !any_eff && idx == last;
                r.effects = Some(if keep {
                    eff.clone()
                } else {
                    Default::default()
                });
            }
            r
        })
        .collect()
}

/// Full replay log returned by `WorldStore::branch_replay_log` (`genesis` + ordered `IntentRecord`s).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BranchReplayLog {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis: Option<BranchGenesis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<IntentRecord>,
}

/// Non-interfering online `Reader` projection at `(reveal_cursor, revealed_events)` (`DEC-009`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReaderView {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub reveal_cursor: u64,
    pub as_of_time_bits: u64,
    pub view_digest: HeadDigest,
    pub prefixes: PrefixMap,
    pub visible_facts: Vec<(String, String, FactValue)>,
    pub assertions: Vec<CognitionAssertion>,
    pub claim_truths: BTreeMap<String, Truth4>,
    pub visible_events: Vec<CommittedEvent>,
    pub active_gate_count: usize,
}
