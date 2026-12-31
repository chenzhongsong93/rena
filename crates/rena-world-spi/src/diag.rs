//! Perspective contracts and oracle-free diagnostics (DEC-009, DEC-012).

use crate::error::{SpiError, SpiResult};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::BTreeSet};

pub const MAX_READER_REVEALED_EVENTS: usize = 4096;
pub const MAX_WORLD_CONTEXT_NODES: usize = 200;
pub const REDACTED_MARKER: &str = "[已脱敏]";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PerspectiveSpec {
    #[default]
    Omniscient,
    Actor {
        actor: String,
    },
    Reader {
        #[serde(default)]
        reveal_cursor: u64,
        #[serde(default)]
        revealed_events: BTreeSet<String>,
    },
}

impl PerspectiveSpec {
    pub fn is_online_context_allowed(&self) -> bool {
        self.validate().is_ok()
    }

    pub fn is_online_write_allowed(&self) -> bool {
        !matches!(self, Self::Reader { .. }) && self.validate().is_ok()
    }

    pub fn validate(&self) -> SpiResult<()> {
        match self {
            Self::Actor { actor } if actor.trim().is_empty() => {
                Err(SpiError::PolicyError("actor id required".into()))
            }
            Self::Reader {
                revealed_events, ..
            } if revealed_events.len() > MAX_READER_REVEALED_EVENTS => Err(SpiError::PolicyError(
                "reader revealed_events limit exceeded".into(),
            )),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub code: String,
    pub json_pointer: String,
    pub rule_id: String,
    pub human_message: String,
    pub repair_hint: String,
}

impl DiagnosticItem {
    pub fn new(
        c: impl Into<String>,
        p: impl Into<String>,
        r: impl Into<String>,
        m: impl Into<String>,
        h: impl Into<String>,
    ) -> Self {
        Self {
            code: c.into(),
            json_pointer: p.into(),
            rule_id: r.into(),
            human_message: m.into(),
            repair_hint: h.into(),
        }
    }
}

pub fn sanitize_diagnostics_for_perspective(
    perspective: &PerspectiveSpec,
    items: &[DiagnosticItem],
    hidden_tokens: &BTreeSet<String>,
) -> Vec<DiagnosticItem> {
    if matches!(perspective, PerspectiveSpec::Omniscient) {
        return items.to_vec();
    }
    let mut toks: Vec<&str> = hidden_tokens
        .iter()
        .map(String::as_str)
        .filter(|t| t.chars().count() >= 2 || (!t.is_empty() && !t.is_ascii()))
        .collect();
    toks.sort_by_key(|t| (Reverse(t.len()), *t));
    let scrub = |raw: &str| {
        toks.iter()
            .fold(raw.to_string(), |s, t| s.replace(t, REDACTED_MARKER))
    };
    let mut unique = BTreeSet::new();
    for d in items {
        unique.insert(DiagnosticItem {
            code: d.code.clone(),
            json_pointer: scrub(&d.json_pointer),
            rule_id: d.rule_id.clone(),
            human_message: scrub(&d.human_message),
            repair_hint: scrub(&d.repair_hint),
        });
    }
    unique.into_iter().collect()
}
