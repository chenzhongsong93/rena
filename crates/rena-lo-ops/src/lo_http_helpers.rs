//! Pure zero-storage Living Ontology HTTP/MCP request parsing and RDF literal/ref helpers.

use crate::schema_rdf_io::non_neg_int_lit;
use rena_lo_spi::{lo_bad_req, AuthorityMode, LoRef, LoResult, RefKindTag, RippleQuadJson};
use rena_rdf::parser::trig::TriGStarParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use serde_json::Value;

const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

pub fn valid_ref_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed != "canonical"
        && !trimmed.starts_with("urn:rena:")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

pub fn format_ref_compact(r: &LoRef) -> String {
    match r {
        LoRef::Canonical { .. } => "canonical".to_string(),
        LoRef::Branch { name, .. } => format!("branch:{name}"),
        LoRef::Overlay { id } => format!("overlay:{id}"),
    }
}

pub fn bool_lit(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: if v { "true" } else { "false" }.to_string(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

pub fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

pub fn int_lit(v: u64) -> Term {
    non_neg_int_lit(v)
}

pub fn parse_u64_term(t: &Term) -> Option<u64> {
    match t {
        Term::Literal(l) => l.lexical.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub fn parse_bool_term(t: &Term) -> Option<bool> {
    match t {
        Term::Literal(l) => match l.lexical.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_str_term(t: &Term) -> Option<String> {
    match t {
        Term::Literal(l) => Some(l.lexical.clone()),
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}

pub fn parse_quad_inputs(
    json_quads: &[RippleQuadJson],
    rdf_text: Option<&str>,
    ptr: &str,
) -> LoResult<Vec<Quad>> {
    let mut out = Vec::with_capacity(json_quads.len());
    for (i, jq) in json_quads.iter().enumerate() {
        out.push(jq.to_quad(&format!("{ptr}/{i}"))?);
    }
    if let Some(raw) = rdf_text.filter(|s| !s.trim().is_empty()) {
        for q in TriGStarParser.parse(raw.as_bytes()) {
            out.push(q.map_err(|e| {
                lo_bad_req(
                    ptr,
                    "invalid_rdf_payload",
                    format!("RDF parse error: {e}"),
                    "valid Turtle*/TriG*",
                )
            })?);
        }
    }
    Ok(out)
}

pub fn parse_delta_from_body(body: &Value) -> LoResult<(Vec<Quad>, Vec<Quad>)> {
    let container = body.get("delta").unwrap_or(body);
    let adds_json: Vec<RippleQuadJson> = match container.get("adds") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            lo_bad_req(
                "/delta/adds",
                "invalid_delta",
                format!("invalid adds array: {e}"),
                "array of RippleQuadJson",
            )
        })?,
        None => Vec::new(),
    };
    let deletes_json: Vec<RippleQuadJson> = match container.get("deletes") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            lo_bad_req(
                "/delta/deletes",
                "invalid_delta",
                format!("invalid deletes array: {e}"),
                "array of RippleQuadJson",
            )
        })?,
        None => Vec::new(),
    };
    let adds_rdf = container.get("adds_rdf").and_then(Value::as_str);
    let deletes_rdf = container.get("deletes_rdf").and_then(Value::as_str);
    let adds = parse_quad_inputs(&adds_json, adds_rdf, "/delta/adds")?;
    let deletes = parse_quad_inputs(&deletes_json, deletes_rdf, "/delta/deletes")?;
    Ok((adds, deletes))
}

pub struct ParsedForkBody {
    pub kind: RefKindTag,
    pub name: Option<String>,
    pub ttl_ms: Option<u64>,
    pub persistent: bool,
    pub adds: Vec<Quad>,
    pub deletes: Vec<Quad>,
}

pub fn parse_fork_body_params(body: &Value) -> LoResult<ParsedForkBody> {
    let kind = match body.get("kind").and_then(Value::as_str) {
        None | Some("overlay") => RefKindTag::Overlay,
        Some("branch") => RefKindTag::Branch,
        Some("canonical") => RefKindTag::Canonical,
        Some(other) => {
            return Err(lo_bad_req(
                "/kind",
                "invalid_ref_kind",
                format!("unsupported ref kind '{other}'"),
                "overlay or branch",
            ));
        }
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let ttl_ms = body.get("ttl_ms").and_then(Value::as_u64).or_else(|| {
        body.get("ttl_secs")
            .and_then(Value::as_u64)
            .map(|s| s.saturating_mul(1000))
    });
    let persistent = body
        .get("persistent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (adds, deletes) = parse_delta_from_body(body)?;
    Ok(ParsedForkBody {
        kind,
        name,
        ttl_ms,
        persistent,
        adds,
        deletes,
    })
}

pub fn extract_authority_mode_from(
    query_val: Option<&str>,
    body: &Value,
) -> Result<Option<AuthorityMode>, String> {
    let raw = query_val.or_else(|| body.get("authority_mode").and_then(Value::as_str));
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None => Ok(None),
        Some("upstream") | Some("mode_u") => Ok(Some(AuthorityMode::Upstream)),
        Some("rena") | Some("mode_r") => Ok(Some(AuthorityMode::Rena)),
        Some(other) => Err(format!(
            "invalid authority_mode '{other}', expected 'upstream' or 'rena'"
        )),
    }
}

pub fn extract_canonical_graphs_from(
    query_val: Option<&str>,
    body: &Value,
) -> Result<Option<Vec<String>>, String> {
    if let Some(arr) = body.get("canonical_graphs").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let s = v
                .as_str()
                .ok_or_else(|| "canonical_graphs entries must be strings".to_string())?;
            out.push(s.to_string());
        }
        return Ok(Some(out));
    }
    if let Some(raw) = query_val {
        let out: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        return Ok(Some(out));
    }
    Ok(None)
}

pub fn extract_schema_payload_from(
    query_format: Option<&str>,
    body: &Value,
) -> Result<(Vec<u8>, RdfFormat, Option<u64>), String> {
    let q_fmt = query_format.map(parse_format_token_raw).transpose()?;
    if let Some(raw) = body.get("raw").and_then(Value::as_str) {
        let ct = body
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let fmt = q_fmt
            .or_else(|| format_from_content_type(ct))
            .unwrap_or(RdfFormat::Turtle);
        return Ok((raw.as_bytes().to_vec(), fmt, None));
    }
    if let Some(payload_str) = body.get("payload").and_then(Value::as_str) {
        let expected_epoch = body.get("expected_epoch").and_then(Value::as_u64);
        let body_fmt = body
            .get("format")
            .and_then(Value::as_str)
            .map(parse_format_token_raw)
            .transpose()?;
        let fmt = q_fmt.or(body_fmt).unwrap_or(RdfFormat::Turtle);
        return Ok((payload_str.as_bytes().to_vec(), fmt, expected_epoch));
    }
    if body.is_object() || body.is_array() {
        let serialized =
            serde_json::to_vec(body).map_err(|e| format!("serialize JSON-LD body failed: {e}"))?;
        let fmt = q_fmt.unwrap_or(RdfFormat::JsonLd);
        return Ok((serialized, fmt, None));
    }
    Err("empty or unsupported schema payload body".into())
}

pub fn format_from_content_type(ct: &str) -> Option<RdfFormat> {
    let lower = ct.to_ascii_lowercase();
    if lower.contains("trig") {
        Some(RdfFormat::TriG)
    } else if lower.contains("turtle") || lower.contains("ttl") {
        Some(RdfFormat::Turtle)
    } else if lower.contains("yaml") || lower.contains("yml") {
        Some(RdfFormat::YamlLd)
    } else if lower.contains("toon") {
        Some(RdfFormat::Toon)
    } else if lower.contains("json") {
        Some(RdfFormat::JsonLd)
    } else {
        None
    }
}

pub fn parse_accept_format_raw(accept: &str) -> Result<Option<RdfFormat>, String> {
    let mut saw_explicit_unsupported = false;
    for item in accept.split(',') {
        let media = item
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media.is_empty() || media == "*/*" {
            continue;
        }
        if let Some(fmt) = format_from_content_type(&media) {
            return Ok(Some(fmt));
        }
        saw_explicit_unsupported = true;
    }
    if saw_explicit_unsupported {
        return Err(format!("unsupported Accept media type '{accept}'"));
    }
    Ok(None)
}

pub fn parse_format_token_raw(raw: &str) -> Result<RdfFormat, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trig" | "application/trig" => Ok(RdfFormat::TriG),
        "turtle" | "ttl" | "text/turtle" => Ok(RdfFormat::Turtle),
        "yamlld" | "yaml-ld" | "yaml" | "application/ld+yaml" => Ok(RdfFormat::YamlLd),
        "jsonld" | "json-ld" | "application/ld+json" => Ok(RdfFormat::JsonLd),
        "toon" | "text/toon" => Ok(RdfFormat::Toon),
        other => Err(format!(
            "unsupported Living Ontology schema format '{other}'"
        )),
    }
}

pub fn format_canonical_name(fmt: RdfFormat) -> &'static str {
    match fmt {
        RdfFormat::TriG => "trig",
        RdfFormat::Turtle => "turtle",
        RdfFormat::YamlLd => "yamlld",
        RdfFormat::JsonLd => "jsonld",
        RdfFormat::Toon => "toon",
        _ => "unknown",
    }
}
