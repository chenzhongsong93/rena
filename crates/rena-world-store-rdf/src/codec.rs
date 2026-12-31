use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    cognition_graph_iri, feed_canonical_head_bytes, CognitionAssertion, CommittedEvent,
    EpistemicKind, EventVisibility, PrefixMap, SpiError, SpiResult, ThresholdState, Truth4,
    WriteGate, COG_ASSERTION, COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_SOURCE, COG_TIMESTAMP,
    COG_TRUTH, HEAD_DIGEST_V2_PREFIX, RDF_TYPE, WORLD_CAUSE_REF, WORLD_EVENT_ID, WORLD_EVENT_KIND,
    WORLD_EVENT_REVEAL_CURSOR, WORLD_EVENT_TIME, WORLD_EVENT_TYPE, WORLD_EVENT_VISIBILITY,
    WORLD_EVENT_WITNESS, WORLD_HEAD_DIGEST, WORLD_NS, WORLD_PREFIX_DECL, WORLD_PREFIX_IRI,
    WORLD_PREFIX_NAME, WORLD_SUMMARY, WORLD_TARGET_ENTITY, WORLD_THRESHOLD_ARMED,
    WORLD_THRESHOLD_LAST, WORLD_THRESHOLD_ORDINAL, XSD_DOUBLE,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

fn push_q(quads: &mut Vec<Quad>, g: &NamedNode, s: &Term, p: &str, o: Term) {
    quads.push(Quad {
        g: Some(g.clone()),
        s: s.clone(),
        p: NamedNode::new(p),
        o,
    });
}

fn push_iri(quads: &mut Vec<Quad>, g: &NamedNode, s: &Term, p: &str, iri: impl Into<String>) {
    push_q(quads, g, s, p, Term::NamedNode(NamedNode::new(iri)));
}

fn push_lit(quads: &mut Vec<Quad>, g: &NamedNode, s: &Term, p: &str, val: impl Into<String>) {
    push_q(quads, g, s, p, Term::Literal(plain_literal(val)));
}

#[derive(Debug, Clone)]
pub struct ParsedRdfWorld {
    pub prefixes: PrefixMap,
    pub state_triples: Vec<(Term, NamedNode, Term)>,
    pub assertions_by_actor: BTreeMap<String, Vec<CognitionAssertion>>,
}

pub fn term_identity(term: &Term) -> String {
    match term {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(t) => format!("{t:?}"),
    }
}

pub fn double_literal(value: f64) -> Literal {
    let lexical = if value == 0.0 {
        "0.0".to_string()
    } else if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    };
    Literal {
        lexical,
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    }
}

pub fn plain_literal(value: impl Into<String>) -> Literal {
    Literal {
        lexical: value.into(),
        datatype: None,
        lang: None,
        dir: None,
    }
}

pub fn branch_meta_subject(world: &str, branch: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:meta"
    )))
}

pub fn threshold_prefix(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:threshold:")
}

pub fn threshold_subject(world: &str, branch: &str, threshold_id: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!(
        "{}{}",
        threshold_prefix(world, branch),
        pct_encode(threshold_id)
    )))
}

pub fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

pub fn pct_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
                    map.insert(prefix, &iri_part[start + 1..start + 1 + rel_end]);
                }
            }
        }
    }
    map
}

pub fn parse_turtle_world(ttl_bytes: &[u8]) -> SpiResult<ParsedRdfWorld> {
    let ttl_str = std::str::from_utf8(ttl_bytes)
        .map_err(|e| SpiError::ParseError(format!("non-utf8 turtle bytes: {e}")))?;
    let prefixes = extract_turtle_prefixes(ttl_str);
    let parser = TurtleParser;
    let mut quads = Vec::new();
    for item in parser.parse(ttl_bytes) {
        quads.push(item.map_err(|e| SpiError::ParseError(format!("turtle parse error: {e}")))?);
    }

    let mut assertion_subjects = BTreeSet::new();
    for q in &quads {
        if q.p.0 == RDF_TYPE && term_identity(&q.o) == COG_ASSERTION {
            assertion_subjects.insert(term_identity(&q.s));
        }
    }

    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut state_triples = Vec::new();
    for q in quads {
        let subj = term_identity(&q.s);
        if assertion_subjects.contains(&subj) {
            grouped
                .entry(subj)
                .or_default()
                .push((q.p.0.clone(), term_identity(&q.o)));
        } else {
            state_triples.push((q.s, q.p, q.o));
        }
    }

    let mut assertions_by_actor: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
    for (subj, props) in grouped {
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
    Ok(ParsedRdfWorld {
        prefixes,
        state_triples,
        assertions_by_actor,
    })
}

pub fn encode_prefix_quads(
    world: &str,
    schema_graph: &NamedNode,
    prefixes: &PrefixMap,
) -> Vec<Quad> {
    let mut out = Vec::with_capacity(prefixes.prefixes.len() * 3);
    for (name, iri) in &prefixes.prefixes {
        let subj = Term::NamedNode(NamedNode::new(format!(
            "urn:rena:world:{world}:prefix:{}",
            pct_encode(name)
        )));
        push_iri(&mut out, schema_graph, &subj, RDF_TYPE, WORLD_PREFIX_DECL);
        push_lit(&mut out, schema_graph, &subj, WORLD_PREFIX_NAME, name);
        push_lit(&mut out, schema_graph, &subj, WORLD_PREFIX_IRI, iri);
    }
    out
}

pub fn encode_assertion_quads(
    world: &str,
    branch: &str,
    assertion: &CognitionAssertion,
) -> Vec<Quad> {
    let gn = NamedNode::new(cognition_graph_iri(world, branch, &assertion.holder));
    let subj = Term::NamedNode(NamedNode::new(assertion.id.clone()));
    let mut quads = Vec::with_capacity(7);
    push_iri(&mut quads, &gn, &subj, RDF_TYPE, COG_ASSERTION);
    push_iri(&mut quads, &gn, &subj, COG_HOLDER, assertion.holder.clone());
    push_lit(&mut quads, &gn, &subj, COG_KIND, assertion.kind.as_str());
    push_iri(
        &mut quads,
        &gn,
        &subj,
        COG_CLAIM_PRED,
        assertion.claim.clone(),
    );
    push_lit(&mut quads, &gn, &subj, COG_TRUTH, assertion.truth.code());
    if let Some(src) = &assertion.source {
        push_iri(&mut quads, &gn, &subj, COG_SOURCE, src.clone());
    }
    if let Some(ts) = &assertion.timestamp_key {
        push_lit(&mut quads, &gn, &subj, COG_TIMESTAMP, ts);
    }
    quads
}

pub fn encode_event_quads(
    world: &str,
    branch: &str,
    events_graph: &NamedNode,
    prefixes: &PrefixMap,
    ev: &CommittedEvent,
    head_digest: &str,
) -> Vec<Quad> {
    let subj = Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:event:{}",
        pct_encode(&ev.event_id)
    )));
    let kind_iri = prefixes.expand(&ev.kind);
    let kind_url = if kind_iri.starts_with("http://")
        || kind_iri.starts_with("https://")
        || kind_iri.starts_with("urn:")
    {
        kind_iri
    } else {
        format!("{WORLD_NS}event/{}", pct_encode(&ev.kind))
    };
    let hd = if ev.head_digest.is_empty() {
        head_digest
    } else {
        &ev.head_digest
    };
    let mut quads = Vec::with_capacity(8);
    push_iri(&mut quads, events_graph, &subj, RDF_TYPE, WORLD_EVENT_TYPE);
    push_lit(
        &mut quads,
        events_graph,
        &subj,
        WORLD_EVENT_ID,
        &ev.event_id,
    );
    push_iri(&mut quads, events_graph, &subj, WORLD_EVENT_KIND, kind_url);
    let time_lit = Term::Literal(double_literal(ev.time));
    push_q(&mut quads, events_graph, &subj, WORLD_EVENT_TIME, time_lit);
    let target_iri = prefixes.expand(&ev.target_entity);
    push_iri(
        &mut quads,
        events_graph,
        &subj,
        WORLD_TARGET_ENTITY,
        target_iri,
    );
    push_lit(&mut quads, events_graph, &subj, WORLD_SUMMARY, &ev.summary);
    push_lit(&mut quads, events_graph, &subj, WORLD_HEAD_DIGEST, hd);
    if let Some(cause) = &ev.cause_ref {
        push_lit(&mut quads, events_graph, &subj, WORLD_CAUSE_REF, cause);
    }
    match &ev.visibility {
        EventVisibility::PublicByExposure => {}
        EventVisibility::Covert => {
            push_lit(
                &mut quads,
                events_graph,
                &subj,
                WORLD_EVENT_VISIBILITY,
                "covert",
            );
        }
        EventVisibility::Witnesses(witnesses) => {
            push_lit(
                &mut quads,
                events_graph,
                &subj,
                WORLD_EVENT_VISIBILITY,
                "witnesses",
            );
            for witness in witnesses {
                push_iri(
                    &mut quads,
                    events_graph,
                    &subj,
                    WORLD_EVENT_WITNESS,
                    prefixes.expand(witness),
                );
            }
        }
    }
    if let Some(rc) = ev.reveal_cursor {
        push_lit(
            &mut quads,
            events_graph,
            &subj,
            WORLD_EVENT_REVEAL_CURSOR,
            rc.to_string(),
        );
    }
    quads
}

pub fn encode_threshold_quads(
    world: &str,
    branch: &str,
    state_graph: &NamedNode,
    tid: &str,
    st: &ThresholdState,
) -> Vec<Quad> {
    let subj = threshold_subject(world, branch, tid);
    let mut quads = Vec::with_capacity(3);
    let armed = if st.armed { "true" } else { "false" };
    push_lit(&mut quads, state_graph, &subj, WORLD_THRESHOLD_ARMED, armed);
    push_lit(
        &mut quads,
        state_graph,
        &subj,
        WORLD_THRESHOLD_ORDINAL,
        st.ordinal.to_string(),
    );
    let last_lit = Term::Literal(double_literal(st.last_value));
    push_q(
        &mut quads,
        state_graph,
        &subj,
        WORLD_THRESHOLD_LAST,
        last_lit,
    );
    quads
}

#[allow(clippy::too_many_arguments)]
pub fn compute_canonical_head(
    world_id: &str,
    branch_id: &str,
    current_time: f64,
    triples: &BTreeSet<(Term, NamedNode, Term)>,
    cognition: &BTreeMap<String, Vec<CognitionAssertion>>,
    events: &[CommittedEvent],
    thresholds: &BTreeMap<String, ThresholdState>,
    schema_digest: Option<[u8; 32]>,
    write_gates: &[WriteGate],
) -> String {
    let mut h = Sha256::new();
    feed_canonical_head_bytes(
        world_id,
        branch_id,
        current_time,
        triples,
        cognition,
        events,
        thresholds,
        schema_digest,
        write_gates,
        |b| h.update(b),
    );
    format!("{HEAD_DIGEST_V2_PREFIX}{:x}", h.finalize())
}

pub fn is_internal_meta_quad(world: &str, branch: &str, s: &Term, p: &NamedNode) -> bool {
    let s_id = term_identity(s);
    s_id == format!("urn:rena:world:{world}:branch:{branch}:meta")
        || s_id.starts_with(&threshold_prefix(world, branch))
        || p.0.starts_with(WORLD_NS)
}
