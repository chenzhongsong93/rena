use crate::codec::{encode_assertion_quads, encode_event_quads, term_identity};
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    cognition_graph_iri, CognitionAssertion, CommittedEvent, EpistemicKind, EventVisibility,
    PrefixMap, SpiError, SpiResult, Truth4, COG_CLAIM_PRED, COG_HOLDER, COG_KIND, COG_SOURCE,
    COG_TIMESTAMP, COG_TRUTH, WORLD_CAUSE_REF, WORLD_EVENT_ID, WORLD_EVENT_KIND,
    WORLD_EVENT_REVEAL_CURSOR, WORLD_EVENT_TIME, WORLD_EVENT_VISIBILITY, WORLD_EVENT_WITNESS,
    WORLD_HEAD_DIGEST, WORLD_PREFIX_IRI, WORLD_PREFIX_NAME, WORLD_SUMMARY, WORLD_TARGET_ENTITY,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn decode_prefixes(g: &impl Graph, schema_gn: &NamedNode) -> PrefixMap {
    let mut map = PrefixMap::with_standard_defaults();
    let mut by_subj: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    for q in g.quads_in_graph(schema_gn, None, None, None) {
        let entry = by_subj.entry(term_identity(&q.s)).or_insert((None, None));
        match (q.p.0.as_str(), q.o) {
            (WORLD_PREFIX_NAME, Term::Literal(l)) => entry.0 = Some(l.lexical),
            (WORLD_PREFIX_IRI, Term::Literal(l)) => entry.1 = Some(l.lexical),
            _ => {}
        }
    }
    for (k, v) in by_subj.into_values() {
        if let (Some(prefix), Some(iri)) = (k, v) {
            map.insert(prefix, iri);
        }
    }
    map
}

pub(crate) fn decode_cognition(
    g: &impl Graph,
    world: &str,
    branch: &str,
) -> SpiResult<BTreeMap<String, Vec<CognitionAssertion>>> {
    let cog_prefix = format!("urn:rena:world:{world}:branch:{branch}:cognition:");
    let mut out: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
    for ng in g.named_graphs() {
        if !ng.0.starts_with(&cog_prefix) {
            continue;
        }
        let mut by_subj: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for q in g.quads_in_graph(&ng, None, None, None) {
            by_subj
                .entry(term_identity(&q.s))
                .or_default()
                .push((q.p.0, term_identity(&q.o)));
        }
        for (subj, props) in by_subj {
            let mut holder = None;
            let mut kind = None;
            let mut claim = None;
            let mut truth = None;
            let mut source = None;
            let mut ts = None;
            for (p, o) in props {
                match p.as_str() {
                    COG_HOLDER => holder = Some(o),
                    COG_KIND => kind = Some(EpistemicKind::parse_kind(&o)?),
                    COG_CLAIM_PRED => claim = Some(o),
                    COG_TRUTH => truth = Some(Truth4::from_code(&o)?),
                    COG_SOURCE => source = Some(o),
                    COG_TIMESTAMP => ts = Some(o),
                    _ => {}
                }
            }
            if let (Some(h), Some(c), Some(t)) = (holder, claim, truth) {
                out.entry(h.clone()).or_default().push(CognitionAssertion {
                    id: subj,
                    holder: h,
                    kind: kind.unwrap_or(EpistemicKind::Belief),
                    claim: c,
                    truth: t,
                    source,
                    timestamp_key: ts,
                });
            }
        }
    }
    for v in out.values_mut() {
        v.sort();
    }
    Ok(out)
}

pub(crate) fn decode_events(g: &impl Graph, events_gn: &NamedNode) -> Vec<CommittedEvent> {
    let mut by_subj: BTreeMap<String, Vec<(String, Term)>> = BTreeMap::new();
    for q in g.quads_in_graph(events_gn, None, None, None) {
        by_subj
            .entry(term_identity(&q.s))
            .or_default()
            .push((q.p.0, q.o));
    }
    let mut out = Vec::new();
    for (_subj, props) in by_subj {
        let mut ev = CommittedEvent {
            event_id: String::new(),
            kind: String::new(),
            time: 0.0,
            target_entity: String::new(),
            cause_ref: None,
            summary: String::new(),
            head_digest: String::new(),
            visibility: EventVisibility::PublicByExposure,
            reveal_cursor: None,
        };
        let mut visibility_kind: Option<String> = None;
        let mut witnesses = BTreeSet::new();
        for (p, o) in props {
            match p.as_str() {
                WORLD_EVENT_ID => ev.event_id = term_identity(&o),
                WORLD_EVENT_KIND => ev.kind = term_identity(&o),
                WORLD_EVENT_TIME => ev.time = term_identity(&o).parse::<f64>().unwrap_or(0.0),
                WORLD_TARGET_ENTITY => ev.target_entity = term_identity(&o),
                WORLD_CAUSE_REF => ev.cause_ref = Some(term_identity(&o)),
                WORLD_SUMMARY => ev.summary = term_identity(&o),
                WORLD_HEAD_DIGEST => ev.head_digest = term_identity(&o),
                WORLD_EVENT_VISIBILITY => {
                    visibility_kind = Some(term_identity(&o).to_ascii_lowercase())
                }
                WORLD_EVENT_WITNESS => {
                    witnesses.insert(term_identity(&o));
                }
                WORLD_EVENT_REVEAL_CURSOR => {
                    ev.reveal_cursor = term_identity(&o).parse::<u64>().ok()
                }
                _ => {}
            }
        }
        ev.visibility = match visibility_kind.as_deref() {
            Some("covert") => EventVisibility::Covert,
            Some("witnesses") => EventVisibility::Witnesses(witnesses),
            _ if !witnesses.is_empty() => EventVisibility::Witnesses(witnesses),
            _ => EventVisibility::PublicByExposure,
        };
        if !ev.event_id.is_empty() {
            out.push(ev);
        }
    }
    out.sort_by(|a, b| {
        a.time
            .total_cmp(&b.time)
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    out
}

fn insert_quads(
    tx: &mut dyn WriteTx,
    quads: impl IntoIterator<Item = rena_rdf::term::Quad>,
) -> SpiResult<()> {
    for q in quads {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn write_cognition_assertions<'a>(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    assertions: impl IntoIterator<Item = &'a CognitionAssertion>,
) -> SpiResult<()> {
    for a in assertions {
        let _ = tx.create_graph(&NamedNode::new(cognition_graph_iri(
            world, branch, &a.holder,
        )));
        insert_quads(tx, encode_assertion_quads(world, branch, a))?;
    }
    Ok(())
}

pub(crate) fn write_events(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    events_gn: &NamedNode,
    prefixes: &PrefixMap,
    events: &[CommittedEvent],
    head_override: Option<&str>,
) -> SpiResult<()> {
    for ev in events {
        let hd = head_override.unwrap_or(&ev.head_digest);
        insert_quads(
            tx,
            encode_event_quads(world, branch, events_gn, prefixes, ev, hd),
        )?;
    }
    Ok(())
}
