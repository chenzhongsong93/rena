//! Deterministic online `Reader` cursor replay & oracle-free surface extraction (`WP-P2-2c`).

use crate::observability::ObservabilityIndex;
use crate::perspective::{
    is_collectable_hidden_term, record_hidden_variants, record_term_variants, term_raw,
};
use crate::view::{
    aggregate_claim_truths_ref, expand_term_cow, is_sensitive_token_ascii, is_sys_quad, local_name,
    term_str, term_str_cow,
};
use rena_rdf::term::Quad;
use rena_world_spi::{
    apply_gate_updates, compute_reader_view_digest, ActorView, BranchId, BranchReplayLog,
    CognitionAssertion, CommittedEvent, EpistemicEngine, FactValue, IntentRecord,
    ObservabilityLevel, PrefixMap, ReaderView, SpiError, SpiResult, Truth4, WorldId, WorldView,
    WriteGate, WriteGateKey, COG_ABOUT, COG_ABOUT_PREDICATE, COG_ASSERTION, COG_CANNOT_OBSERVE,
    COG_OBSERVABILITY, COG_OBSERVABLE_BY, COG_VISIBILITY, COG_VISIBLE_TO, COG_WORLD_TRUTH,
    MAX_READER_REVEALED_EVENTS, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

const READER_VOCAB_IRI: &str = "urn:rena:world-vocab:Reader";

/// Hidden/visible surface inventory for an online `Reader` perspective (`DEC-009`, `DEC-012`).
#[derive(Debug, Clone)]
pub struct ReaderEpistemicSurface {
    pub reader_view: ReaderView,
    pub visible_identifiers: BTreeSet<String>,
    pub hidden_secrets: BTreeSet<String>,
}

/// Fail-closed effective reveal cursor of a committed `IntentRecord`.
pub fn effective_entry_cursor(rec: &IntentRecord) -> Option<u64> {
    if let Some(rc) = rec.reveal_cursor {
        return Some(rc);
    }
    if let Some(eff) = &rec.effects {
        if let Some(min_ev) = eff.events.iter().filter_map(|e| e.reveal_cursor).min() {
            return Some(min_ev);
        }
        let has_hidden_ev = eff
            .events
            .iter()
            .any(|e| !e.visibility.is_public_by_exposure());
        let has_gate_open = eff.gate_updates.iter().any(|g| g.is_set_or_union());
        if has_hidden_ev || has_gate_open {
            return None;
        }
    }
    Some(rec.seq)
}

fn event_effective_cursor(rec: &IntentRecord, ev: &CommittedEvent) -> Option<u64> {
    if let Some(rc) = ev.reveal_cursor.or(rec.reveal_cursor) {
        return Some(rc);
    }
    if !ev.visibility.is_public_by_exposure() {
        return None;
    }
    Some(rec.seq)
}

fn is_entry_eligible(
    rec: &IntentRecord,
    reveal_cursor: u64,
    revealed_events: &BTreeSet<String>,
) -> bool {
    let Some(c) = effective_entry_cursor(rec) else {
        return false;
    };
    if c > reveal_cursor {
        return false;
    }
    if revealed_events.is_empty() {
        return true;
    }
    let Some(eff) = &rec.effects else {
        return false;
    };
    if eff.events.is_empty() {
        return true;
    }
    eff.events.iter().any(|ev| {
        event_effective_cursor(rec, ev).is_some_and(|ec| ec <= reveal_cursor)
            && revealed_events.contains(&ev.event_id)
    })
}

fn entry_has_explicit_reveal(
    rec: &IntentRecord,
    reveal_cursor: u64,
    revealed_events: &BTreeSet<String>,
) -> bool {
    if rec.reveal_cursor.is_some_and(|c| c <= reveal_cursor) {
        return true;
    }
    let Some(eff) = &rec.effects else {
        return false;
    };
    eff.events.iter().any(|ev| {
        ev.reveal_cursor.is_some_and(|c| c <= reveal_cursor)
            && (revealed_events.is_empty() || revealed_events.contains(&ev.event_id))
    })
}

/// Replays immutable `BranchGenesis` + eligible `IntentRecord`s into a `ReaderView`.
pub(crate) fn project_reader_view_impl(
    view: &dyn WorldView,
    log: &BranchReplayLog,
    reveal_cursor: u64,
    revealed_events: &BTreeSet<String>,
) -> SpiResult<ReaderView> {
    if revealed_events.len() > MAX_READER_REVEALED_EVENTS {
        return Err(SpiError::PolicyError(
            "reader revealed_events limit exceeded".into(),
        ));
    }
    let genesis = log.genesis.as_ref().ok_or_else(|| {
        SpiError::PolicyError(
            "DEC-009.REPLAY_LOG_INCOMPLETE: branch lacks BranchGenesis for Reader cursor replay"
                .into(),
        )
    })?;
    let mut triples: BTreeSet<WriteGateKey> = genesis
        .state_triples
        .iter()
        .map(|iq| {
            let q = iq.to_quad();
            (q.s, q.p, q.o)
        })
        .collect();
    let mut assertions: Vec<CognitionAssertion> = genesis.assertions.clone();
    let mut gates: BTreeMap<WriteGateKey, WriteGate> = BTreeMap::new();
    let genesis_updates: Vec<_> = genesis
        .gates
        .iter()
        .map(|g| g.to_gate_update())
        .collect::<SpiResult<_>>()?;
    if !genesis_updates.is_empty() {
        apply_gate_updates(&mut gates, &triples, &triples, &genesis_updates)?;
    }

    let mut as_of_time_bits = genesis.initial_time_bits;
    let mut explicit_reader_triples: BTreeSet<WriteGateKey> = BTreeSet::new();
    let mut visible_events: Vec<CommittedEvent> = Vec::new();
    let mut ordered: Vec<&IntentRecord> = log.entries.iter().collect();
    ordered.sort_by_key(|r| r.seq);

    for rec in ordered {
        if !is_entry_eligible(rec, reveal_cursor, revealed_events) {
            continue;
        }
        let eff = rec.effects.as_ref().ok_or_else(|| {
            SpiError::PolicyError(format!(
                "DEC-009.REPLAY_LOG_INCOMPLETE: IntentRecord seq={} lacks CommittedStateEffects",
                rec.seq
            ))
        })?;
        let pre_triples = triples.clone();
        let explicit_reveal = entry_has_explicit_reveal(rec, reveal_cursor, revealed_events);
        for iq in &eff.deletes {
            let q = iq.to_quad();
            let key = (q.s, q.p, q.o);
            triples.remove(&key);
            explicit_reader_triples.remove(&key);
        }
        for iq in &eff.inserts {
            let q = iq.to_quad();
            let key = (q.s, q.p, q.o);
            triples.insert(key.clone());
            if explicit_reveal {
                explicit_reader_triples.insert(key);
            }
        }
        if !eff.gate_updates.is_empty() {
            let updates: Vec<_> = eff
                .gate_updates
                .iter()
                .map(|g| g.to_gate_update())
                .collect::<SpiResult<_>>()?;
            apply_gate_updates(&mut gates, &pre_triples, &triples, &updates)?;
        }
        gates.retain(|k, _| triples.contains(k));
        assertions.extend(eff.cognition_adds.iter().cloned());
        if let Some(tb) = eff.new_time_bits {
            if f64::from_bits(tb) >= f64::from_bits(as_of_time_bits) {
                as_of_time_bits = tb;
            }
        }
        for ev in &eff.events {
            let ev_ok = event_effective_cursor(rec, ev).is_some_and(|c| c <= reveal_cursor)
                && (revealed_events.is_empty() || revealed_events.contains(&ev.event_id));
            if ev_ok {
                let mut clean_ev = ev.clone();
                clean_ev.head_digest.clear();
                visible_events.push(clean_ev);
            }
        }
    }

    assertions.sort();
    assertions.dedup();
    visible_events.sort_by(|a, b| {
        a.time
            .total_cmp(&b.time)
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    visible_events.dedup_by(|a, b| a.event_id == b.event_id);

    let prefixes = view.prefixes().clone();
    let obs_index = ObservabilityIndex::from_view(view);
    let claim_truths = aggregate_claim_truths_ref(&assertions);
    build_reader_view_output(
        view.world_id(),
        view.branch_id(),
        reveal_cursor,
        as_of_time_bits,
        prefixes,
        &obs_index,
        &triples,
        &gates,
        &explicit_reader_triples,
        assertions,
        claim_truths,
        visible_events,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_reader_view_output(
    world_id: &WorldId,
    branch_id: &BranchId,
    reveal_cursor: u64,
    as_of_time_bits: u64,
    prefixes: PrefixMap,
    obs_index: &ObservabilityIndex,
    triples: &BTreeSet<WriteGateKey>,
    gates: &BTreeMap<WriteGateKey, WriteGate>,
    explicit_reader_triples: &BTreeSet<WriteGateKey>,
    assertions: Vec<CognitionAssertion>,
    claim_truths: BTreeMap<String, Truth4>,
    visible_events: Vec<CommittedEvent>,
) -> SpiResult<ReaderView> {
    let mut sensitive_type_subjects = BTreeSet::new();
    let mut subject_types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut subject_visibility: BTreeMap<String, String> = BTreeMap::new();
    let mut subject_visible_to: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut claim_abouts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut claim_about_preds: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (s, p, o) in triples {
        let q = Quad::triple(s.clone(), p.clone(), o.clone());
        if is_sys_quad(&q) || q.p.0 == COG_WORLD_TRUTH {
            continue;
        }
        let s_str = term_str_cow(&q.s);
        if q.p.0 == RDF_TYPE {
            let o_exp = expand_term_cow(&prefixes, &q.o);
            if o_exp.as_ref() == COG_ASSERTION {
                continue;
            }
            subject_types
                .entry(s_str.as_ref().to_owned())
                .or_default()
                .insert(o_exp.as_ref().to_owned());
            if is_sensitive_token_ascii(local_name(o_exp.as_ref())) {
                sensitive_type_subjects.insert(s_str.into_owned());
            }
        } else if q.p.0 == COG_VISIBILITY {
            let o_exp = expand_term_cow(&prefixes, &q.o);
            subject_visibility.insert(
                s_str.into_owned(),
                local_name(o_exp.as_ref()).to_ascii_lowercase(),
            );
        } else if q.p.0 == COG_VISIBLE_TO {
            let o_exp = expand_term_cow(&prefixes, &q.o);
            subject_visible_to
                .entry(s_str.into_owned())
                .or_default()
                .insert(o_exp.into_owned());
        } else if q.p.0 == COG_ABOUT {
            let o_exp = expand_term_cow(&prefixes, &q.o);
            claim_abouts
                .entry(s_str.into_owned())
                .or_default()
                .push(o_exp.into_owned());
        } else if q.p.0 == COG_ABOUT_PREDICATE {
            let o_exp = expand_term_cow(&prefixes, &q.o);
            claim_about_preds
                .entry(s_str.into_owned())
                .or_default()
                .push(o_exp.into_owned());
        }
    }

    let mut unlocked_subjects = BTreeSet::new();
    let mut unlocked_subject_preds = BTreeSet::new();
    for (claim_iri, truth) in &claim_truths {
        if !matches!(truth, Truth4::True | Truth4::Conflict) {
            continue;
        }
        let claim_exp = prefixes.expand(claim_iri);
        unlocked_subjects.insert(claim_exp.clone());
        if let Some(targets) = claim_abouts.get(&claim_exp) {
            let preds = claim_about_preds.get(&claim_exp);
            for tgt in targets {
                match preds {
                    Some(ps) if !ps.is_empty() => {
                        for pr in ps {
                            unlocked_subject_preds.insert((tgt.clone(), pr.clone()));
                        }
                    }
                    _ => {
                        unlocked_subjects.insert(tgt.clone());
                    }
                }
            }
        }
    }

    let mut visible_triples = BTreeSet::new();
    let mut visible_facts = Vec::with_capacity(triples.len());
    for (s, p, o) in triples {
        let q = Quad::triple(s.clone(), p.clone(), o.clone());
        if is_sys_quad(&q)
            || q.p.0 == COG_WORLD_TRUTH
            || matches!(
                q.p.0.as_str(),
                COG_VISIBILITY
                    | COG_VISIBLE_TO
                    | COG_OBSERVABLE_BY
                    | COG_CANNOT_OBSERVE
                    | COG_OBSERVABILITY
            )
            || (q.p.0 == RDF_TYPE && term_str_cow(&q.o).as_ref() == COG_ASSERTION)
        {
            continue;
        }
        let s_str = term_str_cow(&q.s);
        let s_ref = s_str.as_ref();
        let reader_permitted = subject_visible_to.get(s_ref).is_some_and(|set| {
            set.contains(READER_VOCAB_IRI) || set.iter().any(|v| v.eq_ignore_ascii_case("reader"))
        });
        let unlocked = unlocked_subjects.contains(s_ref)
            || unlocked_subject_preds.contains(&(s_ref.to_owned(), q.p.0.clone()));
        let key = (q.s.clone(), q.p.clone(), q.o.clone());
        if gates.contains_key(&key)
            && !(explicit_reader_triples.contains(&key) || unlocked || reader_permitted)
        {
            continue;
        }
        if obs_index.level_for(subject_types.get(s_ref), &q.p.0)
            == Some(ObservabilityLevel::Private)
            && !unlocked
            && !reader_permitted
        {
            continue;
        }
        let subj_restricted = sensitive_type_subjects.contains(s_ref)
            || subject_visibility
                .get(s_ref)
                .is_some_and(|v| matches!(v.as_str(), "private" | "secret" | "covert" | "hidden"));
        if subj_restricted && !unlocked && !reader_permitted {
            continue;
        }
        visible_facts.push((s_ref.to_owned(), q.p.0.clone(), FactValue::from_term(&q.o)));
        visible_triples.insert(key);
    }
    visible_facts.sort();
    visible_facts.dedup();

    let mut cog_by_holder: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
    for a in &assertions {
        cog_by_holder
            .entry(a.holder.clone())
            .or_default()
            .push(a.clone());
    }
    let view_digest = compute_reader_view_digest(
        world_id,
        branch_id,
        reveal_cursor,
        f64::from_bits(as_of_time_bits),
        &visible_triples,
        &cog_by_holder,
        &visible_events,
    );
    let active_gate_count = gates
        .keys()
        .filter(|k| visible_triples.contains(*k))
        .count();

    Ok(ReaderView {
        world_id: world_id.clone(),
        branch_id: branch_id.clone(),
        reveal_cursor,
        as_of_time_bits,
        view_digest,
        prefixes,
        visible_facts,
        assertions,
        claim_truths,
        visible_events,
        active_gate_count,
    })
}

/// Shared omniscient physical projection used internally by epistemic truth resolution.
pub(crate) fn build_omniscient_physical_view(
    view: &dyn WorldView,
    actor_view: &ActorView,
) -> (ActorView, BTreeMap<String, BTreeSet<String>>) {
    let prefixes = view.prefixes();
    let mut visible_facts = Vec::new();
    let mut subject_types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in view.state_quads() {
        if is_sys_quad(&q)
            || q.p.0 == COG_WORLD_TRUTH
            || matches!(
                q.p.0.as_str(),
                COG_VISIBILITY
                    | COG_VISIBLE_TO
                    | COG_OBSERVABLE_BY
                    | COG_CANNOT_OBSERVE
                    | COG_OBSERVABILITY
            )
            || (q.p.0 == RDF_TYPE && term_str_cow(&q.o).as_ref() == COG_ASSERTION)
        {
            continue;
        }
        let s_str = term_str(&q.s);
        if q.p.0 == RDF_TYPE {
            subject_types
                .entry(s_str.clone())
                .or_default()
                .insert(expand_term_cow(prefixes, &q.o).into_owned());
        }
        visible_facts.push((s_str, q.p.0, FactValue::from_term(&q.o)));
    }
    visible_facts.sort();
    visible_facts.dedup();
    (
        ActorView {
            world_id: actor_view.world_id.clone(),
            branch_id: actor_view.branch_id.clone(),
            actor: actor_view.actor.clone(),
            current_time_bits: actor_view.current_time_bits,
            prefixes: prefixes.clone(),
            visible_facts,
            assertions: actor_view.assertions.clone(),
            claim_truths: actor_view.claim_truths.clone(),
        },
        subject_types,
    )
}

/// Extracts visible and hidden tokens for `Reader` diagnostics and `:quarantine` sanitization.
pub fn extract_reader_epistemic_surface(
    engine: &dyn EpistemicEngine,
    view: &dyn WorldView,
    log: &BranchReplayLog,
    reveal_cursor: u64,
    revealed_events: &BTreeSet<String>,
    extra_hidden_cognition: &[CognitionAssertion],
) -> SpiResult<ReaderEpistemicSurface> {
    let reader_view = engine.project_reader_view(view, log, reveal_cursor, revealed_events)?;
    let prefixes = view.prefixes();
    let mut visible = BTreeSet::new();
    for (s, p, val) in &reader_view.visible_facts {
        record_term_variants(&mut visible, prefixes, s);
        record_term_variants(&mut visible, prefixes, p);
        record_term_variants(&mut visible, prefixes, val.as_str());
    }
    for a in &reader_view.assertions {
        record_term_variants(&mut visible, prefixes, &a.id);
        record_term_variants(&mut visible, prefixes, &a.claim);
        record_term_variants(&mut visible, prefixes, &a.holder);
        if let Some(src) = &a.source {
            record_term_variants(&mut visible, prefixes, src);
        }
    }
    for (claim, truth) in &reader_view.claim_truths {
        if *truth != Truth4::Unknown {
            record_term_variants(&mut visible, prefixes, claim);
        }
    }
    for ev in &reader_view.visible_events {
        record_term_variants(&mut visible, prefixes, &ev.event_id);
        record_term_variants(&mut visible, prefixes, &ev.target_entity);
        if let Some(c) = &ev.cause_ref {
            record_term_variants(&mut visible, prefixes, c);
        }
    }

    let mut hidden = BTreeSet::new();
    for q in view.state_quads() {
        let s_str = term_raw(&q.s);
        let o_str = term_raw(&q.o);
        if is_collectable_hidden_term(&q.s, &s_str) {
            record_hidden_variants(&mut hidden, prefixes, &s_str);
        }
        record_hidden_variants(&mut hidden, prefixes, &q.p.0);
        if q.p.0 != RDF_TYPE && is_collectable_hidden_term(&q.o, &o_str) {
            record_hidden_variants(&mut hidden, prefixes, &o_str);
        }
    }
    for ev in view.events() {
        record_hidden_variants(&mut hidden, prefixes, &ev.event_id);
        record_hidden_variants(&mut hidden, prefixes, &ev.target_entity);
        if let Some(c) = &ev.cause_ref {
            record_hidden_variants(&mut hidden, prefixes, c);
        }
        if !ev.summary.is_empty() {
            hidden.insert(ev.summary.clone());
        }
    }
    let revealed_ev_ids: BTreeSet<&str> = reader_view
        .visible_events
        .iter()
        .map(|e| e.event_id.as_str())
        .collect();
    for ev in view.events() {
        if revealed_ev_ids.contains(ev.event_id.as_str()) && !ev.summary.is_empty() {
            hidden.remove(&ev.summary);
        }
    }
    let visible_assertions: BTreeSet<&CognitionAssertion> = reader_view.assertions.iter().collect();
    for a in extra_hidden_cognition {
        if !visible_assertions.contains(a) {
            record_hidden_variants(&mut hidden, prefixes, &a.id);
            record_hidden_variants(&mut hidden, prefixes, &a.holder);
            record_hidden_variants(&mut hidden, prefixes, &a.claim);
            if let Some(src) = &a.source {
                record_hidden_variants(&mut hidden, prefixes, src);
            }
        }
    }
    for v in &visible {
        hidden.remove(v);
    }
    Ok(ReaderEpistemicSurface {
        reader_view,
        visible_identifiers: visible,
        hidden_secrets: hidden,
    })
}
