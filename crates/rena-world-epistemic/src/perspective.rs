//! Perspective surface projection, hidden-token extraction, and reveal claim checks (DEC-009, DEC-012).

use rena_rdf::term::Term;
use rena_world_spi::{
    ActorView, CognitionAssertion, EpistemicEngine, PrefixMap, SpiResult, Truth4, WorldView,
    COG_NS, PROV_NS, RDF_TYPE,
};
use std::collections::BTreeSet;

const GENERIC_SEGMENTS: &[&str] = &[
    "rdf", "rdfs", "xsd", "cog", "world", "prov", "type", "main", "state", "true", "false",
    "unknown", "both", "claim", "actor", "event",
];

/// Non-interfering visible surface and hidden secret token inventory for a single actor.
#[derive(Debug, Clone)]
pub struct EpistemicSurface {
    pub actor_view: ActorView,
    pub visible_identifiers: BTreeSet<String>,
    pub hidden_secrets: BTreeSet<String>,
}

/// Normalize a term string using the world's `PrefixMap`, preserving full IRIs and blank nodes.
pub fn normalize_perspective_term(prefixes: &PrefixMap, raw: &str) -> String {
    prefixes.expand(raw)
}

/// Project an actor's visible surface and extract hidden secret identifiers absent from that surface.
pub fn extract_epistemic_surface(
    engine: &dyn EpistemicEngine,
    view: &dyn WorldView,
    actor: &str,
    extra_hidden_cognition: &[CognitionAssertion],
) -> SpiResult<EpistemicSurface> {
    let prefixes = view.prefixes();
    let actor_iri = prefixes.expand(actor);
    let actor_view = engine.project_view(view, &actor_iri)?;
    let mut visible = BTreeSet::new();
    record_term_variants(&mut visible, prefixes, actor);
    record_term_variants(&mut visible, prefixes, &actor_view.actor);
    for (s, p, val) in &actor_view.visible_facts {
        record_term_variants(&mut visible, prefixes, s);
        record_term_variants(&mut visible, prefixes, p);
        record_term_variants(&mut visible, prefixes, val.as_str());
    }
    for a in &actor_view.assertions {
        record_term_variants(&mut visible, prefixes, &a.id);
        record_term_variants(&mut visible, prefixes, &a.claim);
        record_term_variants(&mut visible, prefixes, &a.holder);
        if let Some(src) = &a.source {
            record_term_variants(&mut visible, prefixes, src);
        }
    }
    for (claim, truth) in &actor_view.claim_truths {
        if *truth != Truth4::Unknown {
            record_term_variants(&mut visible, prefixes, claim);
        }
    }

    let mut hidden = BTreeSet::new();
    for q in view.state_quads() {
        let s_str = term_raw(&q.s);
        let o_str = term_raw(&q.o);
        if is_collectable_hidden_term(&q.s, &s_str) {
            record_hidden_variants(&mut hidden, prefixes, &s_str);
        }
        if q.p.0 != RDF_TYPE && is_collectable_hidden_term(&q.o, &o_str) {
            record_hidden_variants(&mut hidden, prefixes, &o_str);
        }
    }
    for a in extra_hidden_cognition {
        let holder_iri = prefixes.expand(&a.holder);
        let actor_knows = actor_view
            .claim_truths
            .get(&a.claim)
            .or_else(|| actor_view.claim_truths.get(&prefixes.expand(&a.claim)))
            .copied()
            .unwrap_or(Truth4::Unknown)
            != Truth4::Unknown;
        if holder_iri != actor_iri || !actor_knows {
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
    Ok(EpistemicSurface {
        actor_view,
        visible_identifiers: visible,
        hidden_secrets: hidden,
    })
}

pub(crate) fn term_raw(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(x) => format!("{x:?}"),
    }
}

pub(crate) fn is_collectable_hidden_term(t: &Term, raw: &str) -> bool {
    if raw.is_empty() || is_vocab_iri(raw) {
        return false;
    }
    match t {
        Term::NamedNode(_) | Term::BlankNode(_) => true,
        Term::Literal(l) => l.lexical.chars().count() >= 2 && !is_generic(&l.lexical),
        Term::Triple(_) => false,
    }
}

fn is_vocab_iri(s: &str) -> bool {
    s.starts_with("http://www.w3.org/1999/02/22-rdf-syntax-ns#")
        || s.starts_with("http://www.w3.org/2000/01/rdf-schema#")
        || s.starts_with("http://www.w3.org/2001/XMLSchema#")
        || s.starts_with(COG_NS)
        || s.starts_with(PROV_NS)
}

pub(crate) fn record_term_variants(out: &mut BTreeSet<String>, prefixes: &PrefixMap, raw: &str) {
    if raw.is_empty() {
        return;
    }
    out.insert(raw.to_string());
    let exp = prefixes.expand(raw);
    let cmp = prefixes.compact(&exp);
    out.insert(exp.clone());
    out.insert(cmp);
    if let Some(local) = extract_local_fragment(&exp) {
        if local.chars().count() >= 3 && !is_generic(local) {
            out.insert(local.to_string());
        }
    }
}

pub(crate) fn record_hidden_variants(out: &mut BTreeSet<String>, prefixes: &PrefixMap, raw: &str) {
    if raw.is_empty() || is_vocab_iri(raw) || is_generic(raw) {
        return;
    }
    let exp = prefixes.expand(raw);
    if is_vocab_iri(&exp) {
        return;
    }
    out.insert(raw.to_string());
    out.insert(exp.clone());
    let cmp = prefixes.compact(&exp);
    if !cmp.is_empty() && !is_generic(&cmp) {
        out.insert(cmp);
    }
    if let Some(local) = extract_local_fragment(&exp) {
        if local.chars().count() >= 3 && !is_generic(local) {
            out.insert(local.to_string());
        }
    }
}

fn extract_local_fragment(iri: &str) -> Option<&str> {
    iri.rsplit_once('#')
        .or_else(|| iri.rsplit_once('/'))
        .or_else(|| iri.rsplit_once(':'))
        .map(|(_, local)| local)
}

fn is_generic(token: &str) -> bool {
    GENERIC_SEGMENTS
        .iter()
        .any(|g| g.eq_ignore_ascii_case(token))
}
