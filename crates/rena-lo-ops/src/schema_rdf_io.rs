//! Pure zero-storage Living Ontology schema RDF parsing, serialization, digest, and feed cursor helpers.

use crate::open_eliminator::lo_parse_uint;
use crate::ripple_helpers::sha256_hex;
use rena_lo_spi::{
    is_rmeta_iri, lo_bad_req, lo_conflict_err, AuthorityMode, CasTarget, JsonTripleTerm, LoError,
    LoFeedEventDto, LoFeedEventPayload, LoResult, RippleQuadJson, LO_SYS_FEED_CURSOR,
    LO_SYS_FEED_GENERATION, LO_SYS_FEED_PAYLOAD_JSON, LO_SYS_FEED_TS_MS, RMETA_TTL_RAW,
};
use rena_rdf::parser::jsonld::JsonLdParser;
use rena_rdf::parser::trig::TriGStarParser;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::yaml_ld::{ToonParser, YamlLdParser};
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::serializer::turtle_star::TurtleStarSerializer;
use rena_rdf::serializer::{ensure_no_triple_terms_for_format, RdfSerializer, TriGStarSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

pub const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";
pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
pub const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

pub fn cached_rmeta_quads() -> LoResult<&'static Vec<Quad>> {
    static CACHE: OnceLock<Result<Vec<Quad>, String>> = OnceLock::new();
    let res = CACHE.get_or_init(|| {
        TurtleStarParser
            .parse(RMETA_TTL_RAW.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to parse built-in rmeta.ttl: {e}"))
    });
    res.as_ref()
        .map_err(|e| LoError::BootSelfCheckFailed(e.clone()))
}

pub fn parse_payload_quads(payload: &[u8], format: RdfFormat) -> LoResult<Vec<Quad>> {
    let iter: Box<dyn Iterator<Item = Result<Quad, rena_rdf::error::RdfError>> + '_> = match format
    {
        RdfFormat::Turtle => TurtleStarParser.parse(payload),
        RdfFormat::TriG => TriGStarParser.parse(payload),
        RdfFormat::JsonLd => JsonLdParser.parse(payload),
        RdfFormat::YamlLd => YamlLdParser.parse(payload),
        RdfFormat::Toon => ToonParser.parse(payload),
        other => {
            return Err(LoError::NotAcceptable(format!(
                "unsupported schema input format: {other:?}"
            )));
        }
    };
    iter.collect::<Result<Vec<_>, _>>()
        .map_err(|e| LoError::SchemaParse(e.to_string()))
}

pub fn reject_rmeta_subject_writes(quads: &[Quad]) -> LoResult<()> {
    for q in quads {
        if let Term::NamedNode(n) = &q.s {
            if is_rmeta_iri(&n.0) {
                return Err(LoError::RmetaVocabReadOnly(format!(
                    "external schema pack cannot write subject '{}'",
                    n.0
                )));
            }
        }
    }
    Ok(())
}

pub fn parse_u64_control_term(term: &Term, field: &str) -> LoResult<u64> {
    match term {
        Term::Literal(l) => l.lexical.trim().parse::<u64>().map_err(|_| {
            LoError::Storage(format!(
                "corrupted control graph: invalid u64 literal '{}' for {field}",
                l.lexical
            ))
        }),
        other => Err(LoError::Storage(format!(
            "corrupted control graph: expected literal for {field}, got {other:?}"
        ))),
    }
}

pub fn typed_lit(lex: impl Into<String>, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

pub fn non_neg_int_lit(v: u64) -> Term {
    typed_lit(v.to_string(), XSD_NON_NEG_INT)
}

pub fn bool_true_lit() -> Term {
    typed_lit("true", XSD_BOOLEAN)
}

pub fn str_lit_plain(s: &str) -> Term {
    typed_lit(s, XSD_STRING)
}

pub fn compute_quads_digest(quads: &[Quad]) -> String {
    let unique: BTreeSet<String> = quads
        .iter()
        .map(|q| format!("{:?}|{:?}|{:?}", q.s, q.p, q.o))
        .collect();
    let mut buf = Vec::new();
    for l in unique {
        buf.extend_from_slice(l.as_bytes());
        buf.push(b'\n');
    }
    sha256_hex(&buf)
}

pub fn validate_canonical_graphs(graphs: &[String]) -> LoResult<()> {
    for (idx, g) in graphs.iter().enumerate() {
        let trimmed = g.trim();
        let ptr = format!("/canonical_graphs/{idx}");
        if trimmed.is_empty() || trimmed.contains(char::is_whitespace) || !trimmed.contains(':') {
            return Err(lo_bad_req(
                ptr,
                "invalid_canonical_graph",
                format!("invalid named graph IRI '{g}' in canonical_graphs"),
                "valid non-reserved named graph IRI",
            ));
        }
        if trimmed.starts_with("urn:rena:") {
            return Err(lo_bad_req(
                ptr,
                "reserved_system_graph",
                format!("canonical_graphs cannot include reserved graph '{trimmed}'"),
                "non-reserved user named graph IRI (must not start with urn:rena:)",
            ));
        }
    }
    Ok(())
}

pub fn serialize_epoch_quads(quads: Vec<Quad>, format: RdfFormat) -> LoResult<String> {
    let mut buf = Vec::new();
    match format {
        RdfFormat::TriG => TriGStarSerializer
            .serialize(&mut quads.into_iter(), &mut buf)
            .map_err(|e| LoError::Internal(format!("TriG 1.2 serialize failed: {e}")))?,
        RdfFormat::Turtle => TurtleStarSerializer
            .serialize(
                &mut quads.into_iter().map(|q| Quad::triple(q.s, q.p, q.o)),
                &mut buf,
            )
            .map_err(|e| LoError::Internal(format!("Turtle 1.2 serialize failed: {e}")))?,
        RdfFormat::JsonLd | RdfFormat::YamlLd | RdfFormat::Toon => {
            let name = match format {
                RdfFormat::JsonLd => "jsonld",
                RdfFormat::YamlLd => "yamlld",
                _ => "toon",
            };
            ensure_no_triple_terms_for_format(quads.iter(), name)
                .map_err(|e| LoError::NotAcceptable(e.to_string()))?;
            rena_rdf::serializer::jsonld::JsonLdSerializer
                .serialize(&mut quads.into_iter(), &mut buf)
                .map_err(|e| LoError::NotAcceptable(e.to_string()))?;
        }
        other => {
            return Err(LoError::NotAcceptable(format!(
                "unsupported schema export format: {other:?}"
            )));
        }
    }
    String::from_utf8(buf).map_err(|e| LoError::Internal(format!("utf8 error: {e}")))
}

pub fn parse_feed_cursor(raw: &str) -> LoResult<(usize, [u64; 6])> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() != 8 || parts[0] != "v1" {
        return Err(lo_bad_req(
            "/cursor",
            "invalid_feed_cursor",
            format!("malformed feed cursor '{raw}'"),
            "v1 opaque cursor",
        ));
    }
    let bad = |why: &str| {
        lo_bad_req(
            "/cursor",
            "invalid_feed_cursor",
            format!("invalid feed cursor '{raw}': {why}"),
            "v1 opaque cursor",
        )
    };
    let inc = usize::from_str_radix(parts[1], 16).map_err(|_| bad("bad incarnation"))?;
    let mut vals = [0u64; 6];
    for (idx, slot) in vals.iter_mut().enumerate() {
        *slot = parts[idx + 2]
            .parse::<u64>()
            .map_err(|_| bad("bad integer"))?;
    }
    Ok((inc, vals))
}

pub fn feed_event_kind_name(payload: &LoFeedEventPayload) -> &'static str {
    match payload {
        LoFeedEventPayload::CanonicalUpdated { .. } => "canonical_updated",
        LoFeedEventPayload::SlotForced { .. } => "slot_forced",
        LoFeedEventPayload::SchemaGrowthCandidate { .. } => "schema_growth_candidate",
        LoFeedEventPayload::CursorReconciled { .. } => "cursor_reconciled",
        LoFeedEventPayload::EpochSwitched { .. } => "epoch_switched",
        LoFeedEventPayload::AssertionsReclassified { .. } => "assertions_reclassified",
        LoFeedEventPayload::FeedGapCompacted { .. } => "feed_gap_compacted",
    }
}

pub fn decode_persisted_feed_events(quads: impl Iterator<Item = Quad>) -> Vec<LoFeedEventDto> {
    type Parts = (Option<u64>, Option<u64>, Option<u64>, Option<String>);
    let mut by_subj: BTreeMap<Term, Parts> = BTreeMap::new();
    for q in quads {
        let ent = by_subj.entry(q.s).or_insert((None, None, None, None));
        match q.p.0.as_str() {
            LO_SYS_FEED_GENERATION => ent.0 = lo_parse_uint(&q.o),
            LO_SYS_FEED_TS_MS => ent.1 = lo_parse_uint(&q.o),
            LO_SYS_FEED_CURSOR => ent.2 = lo_parse_uint(&q.o),
            LO_SYS_FEED_PAYLOAD_JSON => {
                if let Term::Literal(l) = q.o {
                    ent.3 = Some(l.lexical);
                }
            }
            _ => {}
        }
    }
    by_subj
        .into_values()
        .filter_map(|(gen_opt, ts_opt, cursor, json_opt)| {
            let payload = serde_json::from_str(&json_opt?).ok()?;
            Some(LoFeedEventDto {
                generation: gen_opt?,
                timestamp_ms: ts_opt.unwrap_or(0),
                cursor,
                payload,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct FeedPageResult {
    pub events: Vec<LoFeedEventDto>,
    pub effective_since: u64,
    pub latest_generation: u64,
    pub page_last_generation: u64,
    pub next_since: u64,
    pub has_more: bool,
    pub truncated_by_bytes: bool,
    pub gap_compacted: bool,
    pub resync_required: bool,
    pub resync_reason: Option<String>,
    pub next_cursor: Option<String>,
}

pub struct FeedPageInput {
    pub events: Vec<LoFeedEventDto>,
    pub parsed_cursor: Option<(usize, [u64; 6])>,
    pub incarnation: usize,
    pub effective_since: u64,
    pub last_gen: u64,
    pub last_txid: u64,
    pub active_epoch: u64,
    pub max_txid: u64,
    pub min_retained_opt: Option<u64>,
    pub min_ret: u64,
    pub limit: usize,
    pub max_limit: usize,
    pub max_bytes: usize,
    pub timestamp_ms: u64,
}

fn resync_page(
    eff_since: u64,
    latest_gen: u64,
    gap_compacted: bool,
    reason: &str,
) -> FeedPageResult {
    FeedPageResult {
        effective_since: eff_since,
        latest_generation: latest_gen,
        page_last_generation: eff_since,
        gap_compacted,
        resync_required: true,
        resync_reason: Some(reason.to_string()),
        ..Default::default()
    }
}

pub fn paginate_feed_events(inp: FeedPageInput) -> FeedPageResult {
    let FeedPageInput {
        events,
        parsed_cursor,
        incarnation,
        effective_since,
        last_gen,
        last_txid,
        active_epoch,
        max_txid,
        min_retained_opt,
        min_ret,
        limit,
        max_limit,
        max_bytes,
        timestamp_ms,
    } = inp;
    let latest_gen = events
        .last()
        .map(|e| e.generation)
        .unwrap_or(0)
        .max(last_gen)
        .max(min_retained_opt.unwrap_or(0));

    if let Some((c_inc, tok)) = parsed_cursor {
        if c_inc != incarnation {
            return resync_page(effective_since, latest_gen, true, "incarnation_changed");
        }
        if tok[..5] != [last_gen, last_txid, active_epoch, max_txid, latest_gen] {
            return resync_page(effective_since, latest_gen, false, "snapshot_advanced");
        }
    }
    if effective_since > latest_gen {
        return resync_page(effective_since, latest_gen, true, "cursor_ahead_of_head");
    }

    let mut filtered: Vec<LoFeedEventDto> = events
        .into_iter()
        .filter(|e| e.generation > effective_since)
        .collect();
    let (mut gap_compacted, mut resync_required, mut resync_reason) = (false, false, None);
    if effective_since > 0 && min_ret > 0 && effective_since.saturating_add(1) < min_ret {
        gap_compacted = true;
        resync_required = true;
        resync_reason = Some("feed_gap_compacted".into());
        let gap_payload = LoFeedEventPayload::FeedGapCompacted {
            requested_since: effective_since,
            oldest_retained_generation: min_ret,
        };
        filtered.insert(
            0,
            LoFeedEventDto {
                generation: min_ret.saturating_sub(1),
                timestamp_ms,
                cursor: None,
                payload: gap_payload,
            },
        );
    }

    let total_filtered = filtered.len();
    let mut page = Vec::new();
    let (mut used_bytes, mut truncated_by_bytes) = (2usize, false);
    for ev in filtered.into_iter().take(limit.clamp(1, max_limit)) {
        let approx = serde_json::to_vec(&ev).map(|v| v.len() + 2).unwrap_or(256);
        if !page.is_empty() && used_bytes + approx > max_bytes {
            truncated_by_bytes = true;
            break;
        }
        used_bytes += approx;
        page.push(ev);
    }
    let has_more = page.len() < total_filtered;
    let page_last = page.last().map(|e| e.generation).unwrap_or(effective_since);
    let next_cursor = has_more.then(|| {
        format!("v1:{incarnation:x}:{last_gen}:{last_txid}:{active_epoch}:{max_txid}:{latest_gen}:{page_last}")
    });

    FeedPageResult {
        events: page,
        effective_since,
        latest_generation: latest_gen,
        page_last_generation: page_last,
        next_since: page_last,
        has_more,
        truncated_by_bytes,
        gap_compacted,
        resync_required,
        resync_reason,
        next_cursor,
    }
}

pub fn dedup_quads_canonical(quads: &mut Vec<Quad>) {
    let mut by_key: BTreeMap<String, Quad> = BTreeMap::new();
    for q in quads.drain(..) {
        by_key
            .entry(format!("{:?}|{:?}|{:?}|{:?}", q.g, q.s, q.p, q.o))
            .or_insert(q);
    }
    quads.extend(by_key.into_values());
}

pub fn check_mode_immutable(
    existing: Option<AuthorityMode>,
    requested: Option<AuthorityMode>,
) -> LoResult<()> {
    if let (Some(cur), Some(req)) = (existing, requested) {
        if cur != req {
            return Err(LoError::Structured {
                status: 409,
                code: "authority_mode_immutable".into(),
                message: format!(
                    "authority_mode is permanently locked to {cur:?} and cannot change to {req:?}"
                ),
                details: serde_json::json!({ "pointer": "/authority_mode", "current": cur, "requested": req }),
            });
        }
    }
    Ok(())
}

pub fn triple_to_quad(t: &JsonTripleTerm, ptr: &str) -> LoResult<Quad> {
    RippleQuadJson {
        s: t.s.clone(),
        p: t.p.clone(),
        o: t.o.clone(),
        g: None,
    }
    .to_quad(ptr)
}

pub fn short_quad_hash(q: &Quad) -> String {
    sha256_hex(format!("{:?}|{:?}|{:?}", q.s, q.p, q.o).as_bytes())[..16].to_string()
}

pub fn check_markings_precondition(
    body_exp: Option<u64>,
    cas: &CasTarget,
    req_pre: bool,
) -> LoResult<Option<u64>> {
    let exp = body_exp.or(cas.generation);
    if req_pre && exp.is_none() {
        return Err(LoError::PreconditionRequired(
            "PATCH /lo/admin/markings requires If-Match or expected_generation".into(),
        ));
    }
    Ok(exp)
}

pub fn check_markings_gen_match(exp: Option<u64>, actual: u64) -> LoResult<()> {
    if let Some(e) = exp.filter(|&e| actual != e) {
        return Err(lo_conflict_err(
            "markings_generation_mismatch",
            format!("expected markings:{e}, actual markings:{actual}"),
            "/headers/if-match",
        ));
    }
    Ok(())
}
