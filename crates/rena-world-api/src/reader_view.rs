//! Restricted online `Reader` view projection, scoped aliases & `:quarantine` redaction (`WP-P2-2c`).

use crate::facade::{StoreBackend, WorldEngine};
use crate::p1_context::is_alias_pair_hidden;
use rena_rdf::term::NamedNode;
use rena_world_epistemic::extract_reader_epistemic_surface;
use rena_world_spi::{
    compute_reader_view_digest, CognitionAssertion, CommittedEvent, EventVisibility, FactValue,
    PerspectiveSpec, PrefixMap, ScopedAliasEntry, SpiResult, Truth4, COG_ASSERTION,
    COG_CANNOT_OBSERVE, COG_OBSERVABILITY, COG_OBSERVABLE_BY, COG_VISIBILITY, COG_VISIBLE_TO,
    COG_WORLD_TRUTH, RDF_TYPE, REDACTED_MARKER, SYS_URN_PREFIX,
};
use rena_world_store_rdf::{ensure_online_context_allowed, QuarantineRecord, WorldDiagError};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

/// Request payload for `WorldEngine::project_view_for_perspective` / `POST /branches/{branch}/view`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldViewRequest {
    #[serde(default)]
    pub perspective: PerspectiveSpec,
    #[serde(default)]
    pub include_quarantine: bool,
}

/// Perspective-filtered online state, events & redacted `:quarantine` projection (`DEC-009`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldViewResponse {
    pub world_id: String,
    pub branch_id: String,
    pub perspective: PerspectiveSpec,
    pub view_digest: String,
    pub as_of_time: f64,
    pub visible_facts: Vec<(String, String, FactValue)>,
    pub assertions: Vec<CognitionAssertion>,
    pub claim_truths: BTreeMap<String, Truth4>,
    pub visible_events: Vec<CommittedEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantine: Vec<QuarantineRecord>,
}

fn scrub_text(raw: &str, hidden_tokens: &[&str]) -> String {
    hidden_tokens
        .iter()
        .fold(raw.to_string(), |s, t| s.replace(t, REDACTED_MARKER))
}

fn sorted_hidden_slice(hidden: &BTreeSet<String>) -> Vec<&str> {
    let mut toks: Vec<&str> = hidden
        .iter()
        .map(String::as_str)
        .filter(|t| t.chars().count() >= 2 || (!t.is_empty() && !t.is_ascii()))
        .collect();
    toks.sort_by_key(|t| (Reverse(t.len()), *t));
    toks
}

fn actor_can_see_event(ev: &CommittedEvent, actor_iri: &str, prefixes: &PrefixMap) -> bool {
    match &ev.visibility {
        EventVisibility::PublicByExposure => true,
        EventVisibility::Covert => ev
            .cause_ref
            .as_deref()
            .is_some_and(|c| prefixes.expand(c) == actor_iri),
        EventVisibility::Witnesses(w) => {
            w.iter().any(|x| prefixes.expand(x) == actor_iri)
                || ev
                    .cause_ref
                    .as_deref()
                    .is_some_and(|c| prefixes.expand(c) == actor_iri)
        }
    }
}

impl WorldEngine {
    /// Register cursor/event/actor-scoped entity aliases inside `:aliases` (`WP-P2-2c`).
    pub fn register_scoped_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        entries: &[ScopedAliasEntry],
    ) -> SpiResult<usize> {
        self.rdf_backend()?
            .register_scoped_entity_aliases(world, branch, entries)
    }

    /// Read `:quarantine` filtered and redacted strictly for `perspective` (`DEC-009`, `DEC-012`).
    pub fn read_quarantine_for_perspective(
        &self,
        world: &str,
        branch: &str,
        perspective: &PerspectiveSpec,
    ) -> SpiResult<Vec<QuarantineRecord>> {
        perspective.validate()?;
        let StoreBackend::Rdf(rdf) = &self.backend else {
            return Ok(Vec::new());
        };
        let raw = rdf.read_quarantine(world, branch)?;
        if matches!(perspective, PerspectiveSpec::Omniscient) || raw.is_empty() {
            return Ok(raw);
        }
        let snap = self
            .backend
            .as_world_store()
            .snapshot(&world.to_string(), &branch.to_string())?;
        let prefixes = snap.prefixes();
        let hidden =
            self.collect_hidden_tokens_for_perspective(world, branch, snap.as_ref(), perspective)?;
        let toks = sorted_hidden_slice(&hidden);
        let mut out = Vec::new();
        for rec in raw {
            let subj_hidden =
                is_alias_pair_hidden("", &prefixes.expand(&rec.subject), prefixes, &hidden)
                    || hidden.contains(&rec.subject);
            let pred_hidden =
                is_alias_pair_hidden("", &prefixes.expand(&rec.predicate), prefixes, &hidden)
                    || hidden.contains(&rec.predicate);
            if subj_hidden || pred_hidden {
                continue;
            }
            out.push(QuarantineRecord {
                entry_iri: rec.entry_iri,
                subject: scrub_text(&rec.subject, &toks),
                predicate: scrub_text(&rec.predicate, &toks),
                object: scrub_text(&rec.object, &toks),
                rule_id: rec.rule_id,
                reason: scrub_text(&rec.reason, &toks),
                json_pointer: scrub_text(&rec.json_pointer, &toks),
            });
        }
        Ok(out)
    }

    /// Project a side-channel-free perspective view (`Omniscient` / `Actor` / online `Reader`).
    pub fn project_view_for_perspective(
        &self,
        world: &str,
        branch: &str,
        req: &WorldViewRequest,
    ) -> Result<WorldViewResponse, WorldDiagError> {
        if let Err(diag) = ensure_online_context_allowed(&req.perspective) {
            return Err(WorldDiagError::from_diag(
                400,
                rena_world_spi::SpiError::PolicyError(diag.human_message.clone()),
                diag,
            ));
        }
        let store = self.backend.as_world_store();
        let w = world.to_string();
        let b = branch.to_string();
        let snap = store.snapshot(&w, &b)?;
        let quarantine = if req.include_quarantine {
            self.read_quarantine_for_perspective(world, branch, &req.perspective)?
        } else {
            Vec::new()
        };

        match &req.perspective {
            PerspectiveSpec::Omniscient => {
                let prefixes = snap.prefixes();
                let mut facts = Vec::new();
                for q in snap.state_quads() {
                    let s_str = match &q.s {
                        rena_rdf::term::Term::NamedNode(n) => n.0.clone(),
                        rena_rdf::term::Term::BlankNode(bn) => format!("_:{bn}"),
                        rena_rdf::term::Term::Literal(l) => l.lexical.clone(),
                        rena_rdf::term::Term::Triple(t) => format!("{t:?}"),
                    };
                    if s_str.starts_with(SYS_URN_PREFIX)
                        || q.p.0.starts_with(SYS_URN_PREFIX)
                        || q.p.0 == COG_WORLD_TRUTH
                        || matches!(
                            q.p.0.as_str(),
                            COG_VISIBILITY
                                | COG_VISIBLE_TO
                                | COG_OBSERVABLE_BY
                                | COG_CANNOT_OBSERVE
                                | COG_OBSERVABILITY
                        )
                        || (q.p.0 == RDF_TYPE
                            && matches!(&q.o, rena_rdf::term::Term::NamedNode(n) if n.0 == COG_ASSERTION))
                    {
                        continue;
                    }
                    facts.push((s_str, q.p.0, FactValue::from_term(&q.o)));
                }
                facts.sort();
                facts.dedup();
                let mut assertions: Vec<CognitionAssertion> = Vec::new();
                let mut seen_actors = BTreeSet::new();
                for (s, _, _) in &facts {
                    if seen_actors.insert(s.clone()) {
                        assertions.extend(snap.cognition_for(s));
                    }
                }
                for ev in snap.events() {
                    if let Some(c) = &ev.cause_ref {
                        let c_iri = prefixes.expand(c);
                        if seen_actors.insert(c_iri.clone()) {
                            assertions.extend(snap.cognition_for(&c_iri));
                        }
                    }
                }
                assertions.sort();
                assertions.dedup();
                Ok(WorldViewResponse {
                    world_id: world.to_string(),
                    branch_id: branch.to_string(),
                    perspective: req.perspective.clone(),
                    view_digest: snap.head_digest().clone(),
                    as_of_time: snap.current_time(),
                    visible_facts: facts,
                    assertions: assertions.clone(),
                    claim_truths: rena_world_epistemic::view::aggregate_claim_truths(&assertions),
                    visible_events: snap.events(),
                    quarantine,
                })
            }
            PerspectiveSpec::Actor { actor } => {
                let actor_iri = snap.prefixes().expand(actor);
                let av = self.epistemic.project_view(snap.as_ref(), &actor_iri)?;
                let triples = av
                    .visible_facts
                    .iter()
                    .map(|(s, p, val)| {
                        let s_t = if let Some(b) = s.strip_prefix("_:") {
                            rena_rdf::term::Term::BlankNode(b.to_string())
                        } else {
                            rena_rdf::term::Term::NamedNode(NamedNode::new(s))
                        };
                        (s_t, NamedNode::new(p), val.to_term())
                    })
                    .collect();
                let mut cog_map: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
                for a in &av.assertions {
                    cog_map.entry(a.holder.clone()).or_default().push(a.clone());
                }
                let vis_events: Vec<CommittedEvent> = snap
                    .events()
                    .into_iter()
                    .filter(|ev| actor_can_see_event(ev, &actor_iri, snap.prefixes()))
                    .map(|mut ev| {
                        ev.head_digest.clear();
                        ev
                    })
                    .collect();
                let view_digest = compute_reader_view_digest(
                    world,
                    branch,
                    u64::MAX,
                    f64::from_bits(av.current_time_bits),
                    &triples,
                    &cog_map,
                    &vis_events,
                );
                Ok(WorldViewResponse {
                    world_id: world.to_string(),
                    branch_id: branch.to_string(),
                    perspective: req.perspective.clone(),
                    view_digest,
                    as_of_time: f64::from_bits(av.current_time_bits),
                    visible_facts: av.visible_facts,
                    assertions: av.assertions,
                    claim_truths: av.claim_truths,
                    visible_events: vis_events,
                    quarantine,
                })
            }
            PerspectiveSpec::Reader {
                reveal_cursor,
                revealed_events,
            } => {
                let log = store.branch_replay_log(&w, &b)?;
                let surf = extract_reader_epistemic_surface(
                    self.epistemic.as_ref(),
                    snap.as_ref(),
                    &log,
                    *reveal_cursor,
                    revealed_events,
                    &[],
                )?;
                let rv = surf.reader_view;
                Ok(WorldViewResponse {
                    world_id: world.to_string(),
                    branch_id: branch.to_string(),
                    perspective: req.perspective.clone(),
                    view_digest: rv.view_digest,
                    as_of_time: f64::from_bits(rv.as_of_time_bits),
                    visible_facts: rv.visible_facts,
                    assertions: rv.assertions,
                    claim_truths: rv.claim_truths,
                    visible_events: rv.visible_events,
                    quarantine,
                })
            }
        }
    }
}
