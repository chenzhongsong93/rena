//! Single-source canonical `v2:` world head byte feeder shared across RDF and Memory stores.

use crate::error::{SpiError, SpiResult};
use crate::model::{CommittedEvent, ThresholdState, WorldDelta};
use crate::observability::{canonical_term_key_lossless, WriteGate};
use crate::truth::{CognitionAssertion, EventVisibility};
use rena_rdf::term::{NamedNode, Term};
use std::collections::{BTreeMap, BTreeSet};

fn clean_f64_bits(v: f64) -> [u8; 8] {
    (if v == 0.0 { 0.0 } else { v }).to_bits().to_le_bytes()
}

fn term_id_legacy(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(x) => format!("{x:?}"),
    }
}

/// Feeds exact `rena-head-v2` canonical bytes into caller's SHA-256 hasher sink.
///
/// Appends `[4u8]` + sorted `write_gates` only when non-empty (`WP-P2-1` golden parity).
#[allow(clippy::too_many_arguments)]
pub fn feed_canonical_head_bytes<F: FnMut(&[u8])>(
    world_id: &str,
    branch_id: &str,
    current_time: f64,
    triples: &BTreeSet<(Term, NamedNode, Term)>,
    cognition: &BTreeMap<String, Vec<CognitionAssertion>>,
    events: &[CommittedEvent],
    thresholds: &BTreeMap<String, ThresholdState>,
    schema_digest: Option<[u8; 32]>,
    write_gates: &[WriteGate],
    mut sink: F,
) {
    sink(b"rena-head-v2\0");
    for part in [world_id, branch_id] {
        sink(part.as_bytes());
        sink(&[0u8]);
    }
    sink(&clean_f64_bits(current_time));
    for (s, p, o) in triples {
        sink(term_id_legacy(s).as_bytes());
        sink(&[1u8]);
        sink(p.0.as_bytes());
        sink(&[1u8]);
        sink(format!("{o:?}").as_bytes());
        sink(&[0u8]);
    }
    for (actor, assertions) in cognition {
        sink(actor.as_bytes());
        sink(&[2u8]);
        let mut sorted = assertions.clone();
        sorted.sort();
        for a in sorted {
            sink(a.id.as_bytes());
            sink(a.claim.as_bytes());
            sink(a.truth.code().as_bytes());
        }
    }
    let mut evs = events.to_vec();
    evs.sort_by(|a, b| {
        a.time
            .total_cmp(&b.time)
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    for ev in &evs {
        sink(ev.event_id.as_bytes());
        sink(&clean_f64_bits(ev.time));
        match &ev.visibility {
            EventVisibility::PublicByExposure => {}
            EventVisibility::Covert => sink(b"cov\0"),
            EventVisibility::Witnesses(w) => {
                sink(b"wit\0");
                for x in w {
                    sink(x.as_bytes());
                    sink(&[0u8]);
                }
            }
        }
        if let Some(rc) = ev.reveal_cursor {
            sink(&[5u8]);
            sink(&rc.to_le_bytes());
        }
    }
    for (tid, st) in thresholds {
        sink(tid.as_bytes());
        sink(&[u8::from(st.armed)]);
        sink(&st.ordinal.to_le_bytes());
        sink(&clean_f64_bits(st.last_value));
    }
    if let Some(d) = schema_digest {
        sink(&[3u8]);
        sink(&d);
    }
    if !write_gates.is_empty() {
        sink(&[4u8]);
        let mut gs: Vec<_> = write_gates
            .iter()
            .map(|g| {
                (
                    canonical_term_key_lossless(&g.subject),
                    canonical_term_key_lossless(&g.object),
                    g,
                )
            })
            .collect();
        gs.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.2.predicate.0.cmp(&b.2.predicate.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        for (sk, ok, g) in gs {
            for part in [sk.as_str(), &g.predicate.0, ok.as_str(), g.mode.code()]
                .into_iter()
                .chain(g.observers.iter().map(String::as_str))
            {
                sink(part.as_bytes());
                sink(&[1u8]);
            }
            sink(&[0u8]);
        }
    }
}

/// Deterministic `v2-view:` digest computed solely over projected `Reader` surface (`WP-P2-2c`).
pub fn compute_reader_view_digest(
    world_id: &str,
    branch_id: &str,
    reveal_cursor: u64,
    as_of_time: f64,
    state_triples: &BTreeSet<(Term, NamedNode, Term)>,
    cognition: &BTreeMap<String, Vec<CognitionAssertion>>,
    events: &[CommittedEvent],
) -> String {
    let mut buf = reveal_cursor.to_le_bytes().to_vec();
    buf.push(0u8);
    feed_canonical_head_bytes(
        world_id,
        branch_id,
        as_of_time,
        state_triples,
        cognition,
        events,
        &BTreeMap::new(),
        None,
        &[],
        |b| buf.extend_from_slice(b),
    );
    format!("v2-view:{}", crate::proposal::sha256_hex(&buf))
}

/// Allocates a unique `event_id` (`base_id` first, then `.s000002`+ on collision).
pub fn allocate_unique_event_id(base_id: &str, existing_ids: &BTreeSet<String>) -> String {
    if !existing_ids.contains(base_id) {
        return base_id.to_string();
    }
    (2u64..)
        .map(|seq| format!("{base_id}.s{seq:06}"))
        .find(|c| !existing_ids.contains(c))
        .unwrap()
}

/// Disambiguates `delta.events` against `existing_events` and intra-delta duplicates.
pub fn disambiguate_delta_events(existing_events: &[CommittedEvent], delta: &mut WorldDelta) {
    if delta.events.is_empty() {
        return;
    }
    let mut seen: BTreeSet<String> = existing_events.iter().map(|e| e.event_id.clone()).collect();
    for ev in &mut delta.events {
        if !ev.event_id.trim().is_empty() {
            ev.event_id = allocate_unique_event_id(&ev.event_id, &seen);
            seen.insert(ev.event_id.clone());
        }
    }
}

/// Fail-closed check ensuring incoming `CommittedEvent`s have non-empty, unique `event_id`s.
pub fn validate_delta_event_ids<'a>(
    existing: impl IntoIterator<Item = &'a CommittedEvent>,
    incoming: &[CommittedEvent],
    branch_id: &str,
) -> SpiResult<()> {
    let mut seen: BTreeSet<&str> = existing.into_iter().map(|e| e.event_id.as_str()).collect();
    for ev in incoming {
        let id = ev.event_id.as_str();
        let err = if id.trim().is_empty() {
            format!("committed event_id must be non-empty on branch '{branch_id}'")
        } else if !seen.insert(id) {
            format!("duplicate committed event_id '{id}' on branch '{branch_id}'")
        } else {
            continue;
        };
        return Err(SpiError::PolicyError(err));
    }
    Ok(())
}
