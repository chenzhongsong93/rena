use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_spi::{
    CognitionAssertion, EpistemicKind, PrefixMap, SpiError, SpiResult, Truth4, COG_ASSERTION,
    COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_SOURCE, COG_TIMESTAMP, COG_TRUTH, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet};

/// Result of parsing a Turtle snapshot into world facts and per-actor epistemic partitions.
#[derive(Debug, Clone)]
pub struct ParsedTurtleWorld {
    pub prefixes: PrefixMap,
    pub state_triples: Vec<(Term, NamedNode, Term)>,
    pub assertions_by_actor: BTreeMap<String, Vec<CognitionAssertion>>,
}

pub fn extract_turtle_prefixes(ttl: &str) -> PrefixMap {
    let mut map = PrefixMap::with_standard_defaults();
    for raw_line in ttl.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let rest = if let Some(s) = line.strip_prefix("@prefix") {
            s.trim()
        } else if line.len() > 6
            && line.as_bytes()[..6].eq_ignore_ascii_case(b"prefix")
            && (line.as_bytes()[6].is_ascii_whitespace() || line.as_bytes()[6] == b':')
        {
            line[6..].trim()
        } else {
            continue;
        };
        if let Some((prefix_part, iri_part)) = rest.split_once(':') {
            let prefix = prefix_part.trim();
            if let Some(start) = iri_part.find('<') {
                if let Some(rel_end) = iri_part[start + 1..].find('>') {
                    let ns = &iri_part[start + 1..start + 1 + rel_end];
                    map.insert(prefix, ns);
                }
            }
        }
    }
    map
}

pub fn term_identity(term: &Term) -> String {
    match term {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(t) => format!("{t:?}"),
    }
}

pub fn term_from_str_preserving_iri(prefixes: &PrefixMap, raw: &str) -> Term {
    let expanded = prefixes.expand(raw);
    if expanded.starts_with("http://")
        || expanded.starts_with("https://")
        || expanded.starts_with("urn:")
    {
        Term::NamedNode(NamedNode::new(expanded))
    } else if let Some(bnode) = expanded.strip_prefix("_:") {
        Term::BlankNode(bnode.to_string())
    } else {
        Term::NamedNode(NamedNode::new(expanded))
    }
}

pub fn parse_turtle_world(ttl_bytes: &[u8]) -> SpiResult<ParsedTurtleWorld> {
    let ttl_str = std::str::from_utf8(ttl_bytes)
        .map_err(|e| SpiError::ParseError(format!("non-utf8 turtle bytes: {e}")))?;
    let prefixes = extract_turtle_prefixes(ttl_str);
    let parser = TurtleParser;
    let mut quads: Vec<Quad> = Vec::new();
    for item in parser.parse(ttl_bytes) {
        let q = item.map_err(|e| SpiError::ParseError(format!("turtle parse error: {e}")))?;
        quads.push(q);
    }

    let mut assertion_subjects = BTreeSet::new();
    for q in &quads {
        if q.p.0 == RDF_TYPE && term_identity(&q.o) == COG_ASSERTION {
            assertion_subjects.insert(term_identity(&q.s));
        }
    }

    let mut grouped_props: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut state_triples = Vec::new();
    for q in quads {
        let subj = term_identity(&q.s);
        if assertion_subjects.contains(&subj) {
            grouped_props
                .entry(subj)
                .or_default()
                .push((q.p.0.clone(), term_identity(&q.o)));
        } else {
            state_triples.push((q.s, q.p, q.o));
        }
    }

    let mut assertions_by_actor: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
    for (subj, props) in grouped_props {
        let mut holder = None;
        let mut kind = None;
        let mut claim = None;
        let mut truth = None;
        let mut source = None;
        let mut timestamp_key = None;
        for (p, o) in props {
            if p == COG_HOLDER {
                holder = Some(o);
            } else if p == COG_KIND {
                kind = Some(EpistemicKind::parse_kind(&o)?);
            } else if p == COG_CLAIM_PRED {
                claim = Some(o);
            } else if p == COG_TRUTH {
                truth = Some(Truth4::from_code(&o)?);
            } else if p == COG_SOURCE {
                source = Some(o);
            } else if p == COG_TIMESTAMP {
                timestamp_key = Some(o);
            }
        }
        let holder_iri = holder.ok_or_else(|| {
            SpiError::ParseError(format!("epistemic assertion {subj} missing cog:holder"))
        })?;
        let assertion = CognitionAssertion {
            id: subj,
            holder: holder_iri.clone(),
            kind: kind.unwrap_or(EpistemicKind::Belief),
            claim: claim.ok_or_else(|| {
                SpiError::ParseError("epistemic assertion missing cog:claim".into())
            })?,
            truth: truth.ok_or_else(|| {
                SpiError::ParseError("epistemic assertion missing cog:truth".into())
            })?,
            source,
            timestamp_key,
        };
        assertions_by_actor
            .entry(holder_iri)
            .or_default()
            .push(assertion);
    }

    for list in assertions_by_actor.values_mut() {
        list.sort();
    }

    Ok(ParsedTurtleWorld {
        prefixes,
        state_triples,
        assertions_by_actor,
    })
}
