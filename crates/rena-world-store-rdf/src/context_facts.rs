//! Perspective-safe entity literal & link fact projection for `world_context` (`include_facts`).

use crate::rag_bridge::WorldContextNode;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::exec::ppr::ppr_core_masked;
use rena_world_spi::{CognitionAssertion, FactValue, PrefixMap, COG_WORLD_TRUTH};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicBool;

const MAX_FACTS_PER_SUBJECT: usize = 24;
const MAX_TOTAL_CONTEXT_FACTS: usize = 500;
const SYS_IRI_PREFIX: &str = "urn:rena:sys:";

/// Compact, perspective-filtered RDF fact attached to a returned `WorldContextNode`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorldContextFact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub is_literal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datatype: Option<String>,
}

/// Snapshot buffer retaining perspective-filtered triples only when `include_facts` is requested.
pub(crate) enum ContextFactSource {
    Quads(Vec<Quad>),
    VisibleFacts(Vec<(String, String, FactValue)>),
}

pub(crate) fn collect_allowed_from_visible(
    initial_actor: Option<&str>,
    visible_facts: &[(String, String, FactValue)],
    assertions: &[CognitionAssertion],
    prefixes: &PrefixMap,
    probe: &HashSet<String>,
) -> HashSet<String> {
    if probe.is_empty() {
        return HashSet::new();
    }
    let mut allowed = HashSet::new();
    let mut note = |raw: &str| {
        if probe.contains(raw) {
            allowed.insert(raw.to_string());
        }
    };
    if let Some(actor) = initial_actor {
        note(actor);
    }
    for (s_str, _, val) in visible_facts {
        note(s_str);
        note_fact_value(val, &mut note);
    }
    for a in assertions {
        for r in [&a.claim, &a.holder].into_iter().chain(a.source.iter()) {
            note(&prefixes.expand(r));
        }
    }
    allowed
}

pub(crate) fn run_ppr<I: IntoIterator<Item = Quad>>(
    quads: I,
    seeds: &[Term],
    damping: f64,
    preds: Option<&HashSet<NamedNode>>,
    cancel: Option<&AtomicBool>,
) -> Vec<(Term, f64)> {
    ppr_core_masked(quads, seeds, damping, preds, None, None, true, cancel)
}

fn make_ppr_quad(
    s: Cow<'_, str>,
    p: NamedNode,
    o: Term,
    pf: Option<&HashSet<NamedNode>>,
) -> Option<Quad> {
    if pf.is_some_and(|set| !set.contains(&p)) {
        return None;
    }
    let subj = match s.strip_prefix("_:") {
        Some(b) => Term::BlankNode(b.to_string()),
        None => Term::NamedNode(NamedNode(s.into_owned())),
    };
    Some(Quad::triple(subj, p, o))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_visible_ppr(
    visible_facts: Vec<(String, String, FactValue)>,
    seeds: &[Term],
    damping: f64,
    pf: Option<&HashSet<NamedNode>>,
    include_facts: bool,
    cancel: Option<&AtomicBool>,
) -> (Vec<(Term, f64)>, Option<ContextFactSource>) {
    if include_facts {
        let ranked = run_ppr(
            visible_facts.iter().filter_map(|(s, p, val)| {
                let o = match val {
                    FactValue::Iri(o) => Term::NamedNode(NamedNode(o.clone())),
                    FactValue::Bnode(b) => Term::BlankNode(b.clone()),
                    FactValue::Triple { .. } => val.to_term(),
                    FactValue::Literal { .. } => return None,
                };
                make_ppr_quad(Cow::Borrowed(s), NamedNode(p.clone()), o, pf)
            }),
            seeds,
            damping,
            None,
            cancel,
        );
        return (ranked, Some(ContextFactSource::VisibleFacts(visible_facts)));
    }
    let ranked = run_ppr(
        visible_facts.into_iter().filter_map(|(s, p, val)| {
            let o = match val {
                FactValue::Iri(o) => Term::NamedNode(NamedNode(o)),
                FactValue::Bnode(b) => Term::BlankNode(b),
                FactValue::Triple { .. } => val.to_term(),
                FactValue::Literal { .. } => return None,
            };
            make_ppr_quad(Cow::Owned(s), NamedNode(p), o, pf)
        }),
        seeds,
        damping,
        None,
        cancel,
    );
    (ranked, None)
}

pub(crate) fn collect_context_entity_facts(
    source: ContextFactSource,
    nodes: &[WorldContextNode],
    pred_filter: Option<&HashSet<NamedNode>>,
    prefixes: &PrefixMap,
) -> Vec<WorldContextFact> {
    if nodes.is_empty() {
        return Vec::new();
    }
    let allowed_subjects: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let mut facts = match source {
        ContextFactSource::Quads(quads) => {
            facts_from_quads(&quads, &allowed_subjects, pred_filter, prefixes)
        }
        ContextFactSource::VisibleFacts(vfacts) => {
            facts_from_visible(&vfacts, &allowed_subjects, pred_filter, prefixes)
        }
    };
    finalize_facts(&mut facts);
    facts
}

fn is_hidden_system_triple(subj: &str, pred: &str) -> bool {
    subj.starts_with(SYS_IRI_PREFIX) || pred.starts_with(SYS_IRI_PREFIX) || pred == COG_WORLD_TRUTH
}

fn push_fact(
    out: &mut Vec<WorldContextFact>,
    subj: &str,
    pred: &str,
    object: String,
    is_literal: bool,
    datatype: Option<String>,
    prefixes: &PrefixMap,
) {
    out.push(WorldContextFact {
        subject: prefixes.compact(subj),
        predicate: prefixes.compact(pred),
        object,
        is_literal,
        datatype,
    });
}

fn facts_from_quads(
    quads: &[Quad],
    allowed_subjects: &HashSet<&str>,
    pred_filter: Option<&HashSet<NamedNode>>,
    prefixes: &PrefixMap,
) -> Vec<WorldContextFact> {
    let mut out = Vec::new();
    for q in quads {
        let Term::NamedNode(sn) = &q.s else { continue };
        let subj = sn.0.as_str();
        if !allowed_subjects.contains(subj)
            || is_hidden_system_triple(subj, &q.p.0)
            || pred_filter.is_some_and(|set| !set.contains(&q.p))
        {
            continue;
        }
        let (object, is_literal, dt) = match &q.o {
            Term::NamedNode(n) if !n.0.starts_with(SYS_IRI_PREFIX) => {
                (prefixes.compact(&n.0), false, None)
            }
            Term::BlankNode(b) => (format!("_:{b}"), false, None),
            Term::Literal(l) => (
                l.lexical.clone(),
                true,
                l.datatype.as_ref().map(|d| prefixes.compact(&d.0)),
            ),
            Term::Triple(_) => (
                format_fact_value(&FactValue::from_term(&q.o), prefixes),
                false,
                None,
            ),
            _ => continue,
        };
        push_fact(&mut out, subj, &q.p.0, object, is_literal, dt, prefixes);
    }
    out
}

fn facts_from_visible(
    vfacts: &[(String, String, FactValue)],
    allowed_subjects: &HashSet<&str>,
    pred_filter: Option<&HashSet<NamedNode>>,
    prefixes: &PrefixMap,
) -> Vec<WorldContextFact> {
    let mut out = Vec::new();
    for (subj, pred, val) in vfacts {
        if !allowed_subjects.contains(subj.as_str())
            || is_hidden_system_triple(subj, pred)
            || pred_filter.is_some_and(|set| !set.contains(&NamedNode(pred.clone())))
        {
            continue;
        }
        let (object, is_literal, dt) = match val {
            FactValue::Iri(o) if !o.starts_with(SYS_IRI_PREFIX) => {
                (prefixes.compact(o), false, None)
            }
            FactValue::Bnode(b) => (format!("_:{b}"), false, None),
            FactValue::Literal {
                lexical, datatype, ..
            } => (
                lexical.clone(),
                true,
                datatype.as_deref().map(|d| prefixes.compact(d)),
            ),
            FactValue::Triple { .. } => (format_fact_value(val, prefixes), false, None),
            _ => continue,
        };
        push_fact(&mut out, subj, pred, object, is_literal, dt, prefixes);
    }
    out
}

fn finalize_facts(facts: &mut Vec<WorldContextFact>) {
    facts.sort();
    facts.dedup();
    let mut per_subject: BTreeMap<String, usize> = BTreeMap::new();
    let mut capped = Vec::with_capacity(facts.len().min(MAX_TOTAL_CONTEXT_FACTS));
    for f in facts.drain(..) {
        if capped.len() >= MAX_TOTAL_CONTEXT_FACTS {
            break;
        }
        let count = per_subject.entry(f.subject.clone()).or_insert(0);
        if *count >= MAX_FACTS_PER_SUBJECT {
            continue;
        }
        *count += 1;
        capped.push(f);
    }
    *facts = capped;
}

fn note_fact_value(val: &FactValue, note: &mut impl FnMut(&str)) {
    match val {
        FactValue::Iri(o) => note(o),
        FactValue::Bnode(b) => note(&format!("_:{b}")),
        FactValue::Literal { .. } => {}
        FactValue::Triple { triple_term } => {
            note_fact_value(&triple_term.s, note);
            note_fact_value(&triple_term.o, note);
        }
    }
}

fn format_fact_value(val: &FactValue, prefixes: &PrefixMap) -> String {
    match val {
        FactValue::Iri(i) => prefixes.compact(i),
        FactValue::Bnode(b) => format!("_:{b}"),
        FactValue::Literal {
            lexical, lang, dir, ..
        } => match (lang, dir) {
            (Some(l), Some(d)) => format!("\"{lexical}\"@{l}--{d}"),
            (Some(l), None) => format!("\"{lexical}\"@{l}"),
            _ => format!("\"{lexical}\""),
        },
        FactValue::Triple { triple_term } => format!(
            "<<({} {} {})>>",
            format_fact_value(&triple_term.s, prefixes),
            prefixes.compact(&triple_term.p),
            format_fact_value(&triple_term.o, prefixes)
        ),
    }
}
