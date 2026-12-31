//! Property-level static `observability v1` & dynamic `:gates` SPI contracts (`WP-P2-2a` / `#124`).

use crate::error::{SpiError, SpiResult};
use rena_rdf::term::{NamedNode, Term};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const COG_OBSERVABILITY: &str = "urn:rena:cognition:observability";
pub const COG_ABOUT_PREDICATE: &str = "urn:rena:cognition:aboutPredicate";
pub const WORLD_GATE_MODE: &str = "urn:rena:world-vocab:gateMode";
pub const WORLD_GATE_OBSERVER: &str = "urn:rena:world-vocab:observer";
const XSD_STRING_IRI: &str = "http://www.w3.org/2001/XMLSchema#string";

pub type WriteGateKey = (Term, NamedNode, Term);

pub fn branch_gates_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:gates")
}

/// Static property/class observability tier under most-restrictive-wins semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservabilityLevel {
    Public,
    Located,
    Private,
}

impl ObservabilityLevel {
    pub fn from_token(raw: &str) -> Option<Self> {
        let t = raw.trim();
        let local = t.rfind([':', '#', '/']).map_or(t, |i| &t[i + 1..]);
        match local.to_ascii_lowercase().as_str() {
            "public" => Some(Self::Public),
            "located" | "colocated" => Some(Self::Located),
            "private" | "secret" => Some(Self::Private),
            _ => None,
        }
    }
}

/// Declarative observability rule inside `MechanismBundle::observability`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObservabilityRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_class: Option<String>,
    pub predicate: String,
    pub level: ObservabilityLevel,
}

/// Dynamic write-provenance gate mode recorded in `:gates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteGateMode {
    Covert,
    Witnesses,
}

impl WriteGateMode {
    pub fn code(self) -> &'static str {
        match self {
            Self::Covert => "covert",
            Self::Witnesses => "witnesses",
        }
    }

    pub fn from_code(raw: &str) -> SpiResult<Self> {
        match raw.trim() {
            "covert" => Ok(Self::Covert),
            "witnesses" => Ok(Self::Witnesses),
            other => Err(SpiError::ParseError(format!("invalid gate mode '{other}'"))),
        }
    }
}

/// Dynamic write-provenance gate attached to a physical `:state` triple `(subject, predicate, object)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WriteGate {
    pub subject: Term,
    pub predicate: NamedNode,
    pub object: Term,
    pub mode: WriteGateMode,
    pub observers: BTreeSet<String>,
}

/// Delta instruction mutating `:gates` within a branch CAS transaction (`RecordingTx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateUpdate {
    Set(WriteGate),
    UnionObservers {
        key: WriteGateKey,
        observers: BTreeSet<String>,
    },
    Clear(WriteGateKey),
}

/// Lossless length-prefixed RDF term key (`kind|lexical|datatype|lang|dir`), fail-closed on `Term::Triple`.
pub fn canonical_term_key(term: &Term) -> SpiResult<String> {
    if matches!(term, Term::Triple(_)) {
        return Err(SpiError::PolicyError(
            "RDF 1.2 Term::Triple is forbidden in write gate keys".into(),
        ));
    }
    Ok(canonical_term_key_lossless(term))
}

/// Lossless length-prefixed key encoding for canonical head hashing.
pub fn canonical_term_key_lossless(term: &Term) -> String {
    match term {
        Term::NamedNode(n) => format!("I:{}:{}", n.0.len(), n.0),
        Term::BlankNode(b) => format!("B:{}:{}", b.len(), b),
        Term::Literal(l) => {
            let dt = l.datatype.as_ref().map_or("", |d| d.0.as_str());
            let dt = if dt == XSD_STRING_IRI { "" } else { dt };
            let lang = l.lang.as_deref().unwrap_or("");
            let dir = l.dir.map_or("", |d| d.as_str());
            let (ll, ld, lg, lr) = (l.lexical.len(), dt.len(), lang.len(), dir.len());
            format!("L:{ll}:{}|{ld}:{dt}|{lg}:{lang}|{lr}:{dir}", l.lexical)
        }
        Term::Triple(t) => {
            let dbg = format!("{t:?}");
            format!("T:{}:{dbg}", dbg.len())
        }
    }
}

/// Applies `GateUpdate` batch onto `gates` using pre/post `:state` triple sets (`2a`/`2b`/delete invariants).
pub fn apply_gate_updates(
    gates: &mut BTreeMap<WriteGateKey, WriteGate>,
    pre_triples: &BTreeSet<WriteGateKey>,
    post_triples: &BTreeSet<WriteGateKey>,
    updates: &[GateUpdate],
) -> SpiResult<()> {
    for upd in updates {
        let key = match upd {
            GateUpdate::Set(g) => (g.subject.clone(), g.predicate.clone(), g.object.clone()),
            GateUpdate::UnionObservers { key, .. } | GateUpdate::Clear(key) => key.clone(),
        };
        canonical_term_key(&key.0)?;
        canonical_term_key(&key.2)?;
        match upd {
            GateUpdate::Clear(_) => {
                gates.remove(&key);
            }
            GateUpdate::UnionObservers { observers, .. } if post_triples.contains(&key) => {
                if let Some(ex) = gates.get_mut(&key) {
                    ex.observers.extend(observers.iter().cloned());
                }
            }
            GateUpdate::Set(g) if post_triples.contains(&key) => {
                if let Some(ex) = gates.get_mut(&key) {
                    if pre_triples.contains(&key) {
                        ex.observers.extend(g.observers.iter().cloned());
                    } else {
                        *ex = g.clone();
                    }
                } else if !pre_triples.contains(&key) {
                    gates.insert(key, g.clone());
                }
            }
            _ => {}
        }
    }
    gates.retain(|k, _| post_triples.contains(k));
    Ok(())
}
