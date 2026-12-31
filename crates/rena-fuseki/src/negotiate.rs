//! HTTP Content-Type / Accept 头协商（批 AF ADR-AF1 + W3C 2026-11 `; version=` 协商）
//!
//! SELECT/ASK 出口四类型（sparql-results+json 默认 / srx / CSV / TSV）、
//! RDF 出口六格式（Turtle 默认 / N-Triples / RDF-XML / JSON-LD / TriG / N-Quads）。
//! 协商规则：q 值降序优先，同 q 取特异性（具体类型 > `type/*` > `*/*`），
//! 平局取支持面靠前者（缺省形态胜出——与既有「无 Accept = 缺省」行为连续）；
//! 校验 `; version=1.1|1.2|1.2-basic`（大小写不敏感、剥离双引号），不兼容项/版本
//! 在候选中顺延匹配或返回 `406 Not Acceptable`；Accept 缺失/空 → 缺省。
//! 媒体类型比较大小写不敏感（RFC 2045 §5.1）。

use axum::http::{header, HeaderMap, StatusCode};
use rena_rdf::term::{Quad, Term};
use rena_sparql::exec::Bindings;
use rena_sparql::parser::SparqlVersionProfile;

/// 合并请求中全部同名 ASCII HTTP 头（RFC 9110 §5.3 多行同名头等价逗号拼接）
pub(crate) fn combined_header(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for val in headers.get_all(name) {
        if let Ok(s) = val.to_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

/// RFC 9110 Content-Encoding 协商结果（同权偏好 `zstd > gzip > identity`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Identity,
    Gzip,
    Zstd,
}

impl ContentEncoding {
    pub(crate) fn as_header_value(self) -> Option<&'static str> {
        match self {
            ContentEncoding::Identity => None,
            ContentEncoding::Gzip => Some("gzip"),
            ContentEncoding::Zstd => Some("zstd"),
        }
    }
}

/// 编码协商决策：同时记录 `identity` 是否可接受，供 `< 1024 B` 短响应判断是否允许跳过压缩
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncodingDecision {
    pub(crate) preferred: ContentEncoding,
    pub(crate) identity_acceptable: bool,
}

impl Default for EncodingDecision {
    fn default() -> Self {
        Self {
            preferred: ContentEncoding::Identity,
            identity_acceptable: true,
        }
    }
}

/// 解析合并后的 `Accept-Encoding` 头（RFC 9110 §12.5.3）
///
/// - 缺头或全空 → `Identity` 且 `identity_acceptable = true`（零破坏旧客户端）；
/// - 显式 coding 优先于 `*`（同 coding 重复出现取最高合法 `q`，`x-gzip` 归一为 `gzip`）；
/// - 未显式指定 `identity` 且无 `*` 排除时，`identity` 有效 `q = 1.0`；
/// - 同最高正 `q` 值下偏好 `zstd > gzip > identity`；
/// - 若 `zstd`、`gzip`、`identity` 三者有效 `q` 均为 `0`，返回 `406 Not Acceptable`。
pub(crate) fn negotiate_encoding(
    accept_encoding: Option<&str>,
) -> Result<EncodingDecision, (StatusCode, String)> {
    let Some(raw) = accept_encoding.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(EncodingDecision::default());
    };
    let mut q_zstd: Option<f32> = None;
    let mut q_gzip: Option<f32> = None;
    let mut q_identity: Option<f32> = None;
    let mut q_star: Option<f32> = None;

    for part in raw.split(',') {
        let mut segs = part.split(';');
        let coding = segs.next().unwrap_or("").trim().to_ascii_lowercase();
        if coding.is_empty() {
            continue;
        }
        let mut q = 1.0f32;
        let mut invalid_q = false;
        for param in segs {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f32>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => {
                            q = parsed;
                        }
                        _ => {
                            invalid_q = true;
                        }
                    }
                }
            }
        }
        if invalid_q {
            continue;
        }
        let slot = match coding.as_str() {
            "zstd" => Some(&mut q_zstd),
            "gzip" | "x-gzip" => Some(&mut q_gzip),
            "identity" => Some(&mut q_identity),
            "*" => Some(&mut q_star),
            _ => None,
        };
        if let Some(target) = slot {
            *target = Some(match *target {
                Some(prev) => prev.max(q),
                None => q,
            });
        }
    }

    let eff_zstd = q_zstd.or(q_star).unwrap_or(0.0);
    let eff_gzip = q_gzip.or(q_star).unwrap_or(0.0);
    let (identity_explicit, eff_identity) = match q_identity.or(q_star) {
        Some(q) => (true, q),
        None => (false, 1.0),
    };

    // 显式匹配到的编码（含 `*`）优先于未提及的隐式兜底 `identity`（RFC 9110 §12.5.3），
    // 例如 `zstd;q=0.5, gzip;q=0.9` 应选 `gzip`，而 `gzip;q=0.5, identity;q=0.9` 应选 `identity`。
    let candidates = [
        (true, eff_zstd, 2u8, ContentEncoding::Zstd),
        (true, eff_gzip, 1u8, ContentEncoding::Gzip),
        (
            identity_explicit,
            eff_identity,
            0u8,
            ContentEncoding::Identity,
        ),
    ];
    let best = candidates
        .into_iter()
        .filter(|(_, q, _, _)| *q > 0.0)
        .max_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

    match best {
        Some((_, _, _, preferred)) => Ok(EncodingDecision {
            preferred,
            identity_acceptable: eff_identity > 0.0,
        }),
        None => Err((
            StatusCode::NOT_ACCEPTABLE,
            "406 Not Acceptable：Accept-Encoding 排除了全部支持的内容编码（支持 zstd, gzip, identity）"
                .to_string(),
        )),
    }
}

/// SELECT/ASK 响应出口（批 AF 四出口 + #153 三项显式 opt-in 扩展；Json = 既有缺省）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultOut {
    Json,
    JsonCompact,
    Xml,
    Csv,
    Tsv,
    JsonCompactVnd,
    Binary,
}

/// RDF 序列化出口（批 AF 六格式；Turtle = 既有缺省）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RdfOut {
    Turtle,
    NTriples,
    RdfXml,
    JsonLd,
    TriG,
    NQuads,
}

/// 待输出 RDF/结果项中包含的 RDF 1.2 特性，用于协商与版本能力门控
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TermCapabilities {
    pub(crate) has_triple_term: bool,
    pub(crate) has_dir_literal: bool,
}

impl TermCapabilities {
    fn inspect_term(&mut self, term: &Term) {
        let mut stack = vec![term];
        while let Some(cur) = stack.pop() {
            match cur {
                Term::Triple(tt) => {
                    self.has_triple_term = true;
                    stack.push(tt.s());
                    stack.push(tt.o());
                }
                Term::Literal(lit) => {
                    if lit.dir.is_some() {
                        self.has_dir_literal = true;
                    }
                }
                Term::NamedNode(_) | Term::BlankNode(_) => {}
            }
            if self.has_triple_term && self.has_dir_literal {
                break;
            }
        }
    }

    pub(crate) fn from_quads(quads: &[Quad]) -> Self {
        let mut caps = Self::default();
        for q in quads {
            caps.inspect_term(&q.s);
            caps.inspect_term(&q.o);
            if caps.has_triple_term && caps.has_dir_literal {
                break;
            }
        }
        caps
    }

    pub(crate) fn from_bindings(rows: &[Bindings]) -> Self {
        let mut caps = Self::default();
        for row in rows {
            for term in row.values() {
                caps.inspect_term(term);
                if caps.has_triple_term && caps.has_dir_literal {
                    return caps;
                }
            }
        }
        caps
    }

    pub(crate) fn supports_version(self, version: SparqlVersionProfile) -> bool {
        match version {
            SparqlVersionProfile::V1_1 => !self.has_triple_term && !self.has_dir_literal,
            SparqlVersionProfile::V1_2Basic => !self.has_triple_term,
            SparqlVersionProfile::V1_2 => true,
        }
    }
}

/// 解析后的 `Content-Type` 头（媒体类型本质 + 可选 `; version=`）
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedContentType {
    pub(crate) essence: String,
    pub(crate) version: Option<SparqlVersionProfile>,
}

/// 协商后的 RDF 输出格式与生效协议版本
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NegotiatedRdf {
    pub(crate) out: RdfOut,
    pub(crate) version: SparqlVersionProfile,
}

struct ResultRepSpec {
    out: ResultOut,
    media: &'static str,
    exact_only: bool,
    requires_format_compact: bool,
}

/// SELECT/ASK 支持面（序 = 平局偏好，首项 = 缺省 W3C Pretty JSON；
/// `JsonCompact` 须显式 `; format=compact`；`vnd.rena.*` 仅精确匹配，永不被 `*/*` / `application/*` 抢占）
const RESULT_REPS: [ResultRepSpec; 7] = [
    ResultRepSpec {
        out: ResultOut::Json,
        media: "application/sparql-results+json",
        exact_only: false,
        requires_format_compact: false,
    },
    ResultRepSpec {
        out: ResultOut::JsonCompact,
        media: "application/sparql-results+json",
        exact_only: true,
        requires_format_compact: true,
    },
    ResultRepSpec {
        out: ResultOut::Xml,
        media: "application/sparql-results+xml",
        exact_only: false,
        requires_format_compact: false,
    },
    ResultRepSpec {
        out: ResultOut::Csv,
        media: "text/csv",
        exact_only: false,
        requires_format_compact: false,
    },
    ResultRepSpec {
        out: ResultOut::Tsv,
        media: "text/tab-separated-values",
        exact_only: false,
        requires_format_compact: false,
    },
    ResultRepSpec {
        out: ResultOut::JsonCompactVnd,
        media: "application/vnd.rena.sparql-results+json",
        exact_only: true,
        requires_format_compact: false,
    },
    ResultRepSpec {
        out: ResultOut::Binary,
        media: "application/vnd.rena.sparql-results+bin",
        exact_only: true,
        requires_format_compact: false,
    },
];

const RESULT_TYPES_DOC: [&str; 6] = [
    "application/sparql-results+json",
    "application/sparql-results+xml",
    "text/csv",
    "text/tab-separated-values",
    "application/vnd.rena.sparql-results+json",
    "application/vnd.rena.sparql-results+bin",
];

/// RDF 支持面（序 = 平局偏好，首项 = 缺省）
const RDF_TYPES: [&str; 6] = [
    "text/turtle",
    "application/n-triples",
    "application/rdf+xml",
    "application/ld+json",
    "application/trig",
    "application/n-quads",
];

fn rdf_out_from_idx(idx: usize) -> RdfOut {
    match idx {
        1 => RdfOut::NTriples,
        2 => RdfOut::RdfXml,
        3 => RdfOut::JsonLd,
        4 => RdfOut::TriG,
        5 => RdfOut::NQuads,
        _ => RdfOut::Turtle,
    }
}

fn rdf_supports(out: RdfOut, version: SparqlVersionProfile, caps: TermCapabilities) -> bool {
    if !caps.supports_version(version) {
        return false;
    }
    if matches!(out, RdfOut::JsonLd) && caps.has_triple_term {
        return false;
    }
    true
}

/// 在引号之外按分隔符切分字符串片段
fn split_outside_quotes(input: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == delim {
            parts.push(&input[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&input[start..]);
    parts
}

/// 剥离可选 HTTP quoted-string 外层双引号并反转义内部转义序列
fn unquote_param_value(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let Some(inner) = after_open.strip_suffix('"') else {
            return Err("媒体类型参数引号未闭合".to_string());
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let next = chars
                    .next()
                    .ok_or_else(|| "媒体类型参数引号转义不完整".to_string())?;
                out.push(next);
            } else if ch == '"' {
                return Err("媒体类型参数包含未转义双引号".to_string());
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else {
        Ok(trimmed.to_string())
    }
}

/// 解析媒体类型 `; version=` 参数值（`1.1` / `1.2` / `1.2-basic`，大小写不敏感、剥离双引号）
pub(crate) fn parse_protocol_version(raw: &str) -> Result<SparqlVersionProfile, String> {
    let unquoted = unquote_param_value(raw)?;
    let val = unquoted.trim();
    if val.eq_ignore_ascii_case("1.1") {
        Ok(SparqlVersionProfile::V1_1)
    } else if val.eq_ignore_ascii_case("1.2") {
        Ok(SparqlVersionProfile::V1_2)
    } else if val.eq_ignore_ascii_case("1.2-basic") {
        Ok(SparqlVersionProfile::V1_2Basic)
    } else {
        Err(format!(
            "不支持的媒体类型 version 参数 {val:?}（仅支持 1.1 / 1.2 / 1.2-basic）"
        ))
    }
}

/// 解析 `Content-Type` 头的媒体类型本质与可选 `; version=` 参数；非法 `; version=` 返回 400
pub(crate) fn parse_content_type(raw: &str) -> Result<ParsedContentType, (StatusCode, String)> {
    let mut segs = split_outside_quotes(raw, ';').into_iter();
    let essence = segs.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut version: Option<SparqlVersionProfile> = None;
    for param in segs {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("version") {
            let parsed = parse_protocol_version(v).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            if let Some(prev) = version {
                if prev != parsed {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "Content-Type 包含互相冲突的多个 version 参数".to_string(),
                    ));
                }
            }
            version = Some(parsed);
        }
    }
    Ok(ParsedContentType { essence, version })
}

/// SELECT/ASK 出口协商（406 = Accept 存在但无任何可接受类型）
pub(crate) fn negotiate_result(accept: Option<&str>) -> Result<ResultOut, (StatusCode, String)> {
    negotiate_result_for_caps(accept, TermCapabilities::default()).map(|(out, _)| out)
}

/// 带项能力校验的 SELECT/ASK 出口协商（按 Accept 候选降级或返 406）
pub(crate) fn negotiate_result_for_caps(
    accept: Option<&str>,
    caps: TermCapabilities,
) -> Result<(ResultOut, SparqlVersionProfile), (StatusCode, String)> {
    let candidates = build_result_candidates(accept);
    for cand in candidates {
        let version = cand.version.unwrap_or(SparqlVersionProfile::V1_2);
        if caps.supports_version(version) {
            return Ok((RESULT_REPS[cand.rep_idx].out, version));
        }
    }
    Err((
        StatusCode::NOT_ACCEPTABLE,
        format!(
            "406 Not Acceptable：结果内容或 Accept 版本与支持格式不兼容（支持 {}）",
            RESULT_TYPES_DOC.join(", ")
        ),
    ))
}

/// RDF 出口协商（不校验具体图项，默认允许全部 RDF 1.2 项）
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn negotiate_rdf(accept: Option<&str>) -> Result<RdfOut, (StatusCode, String)> {
    negotiate_rdf_for_caps(accept, TermCapabilities::default()).map(|n| n.out)
}

/// 带项能力门控的 RDF 1.2 六格式出口协商：
/// `1.1` 禁 `Term::Triple` 与 `Literal::dir`；`1.2-basic` 禁 `Term::Triple`；
/// `JsonLd` 禁 `Term::Triple`。若候选不兼容则顺延匹配后续候选，全不兼容返回 406。
pub(crate) fn negotiate_rdf_for_caps(
    accept: Option<&str>,
    caps: TermCapabilities,
) -> Result<NegotiatedRdf, (StatusCode, String)> {
    let candidates = build_candidates(accept, &RDF_TYPES);
    for cand in candidates {
        let out = rdf_out_from_idx(cand.format_idx);
        let version = cand.version.unwrap_or(SparqlVersionProfile::V1_2);
        if rdf_supports(out, version, caps) {
            return Ok(NegotiatedRdf { out, version });
        }
    }
    Err((
        StatusCode::NOT_ACCEPTABLE,
        format!(
            "406 Not Acceptable：数据集项或版本限制与 Accept 候选不兼容（支持 {}）",
            RDF_TYPES.join(", ")
        ),
    ))
}

/// 通用 MIME 列表 q 值协商（供 SHACL、SPARQL-RL 等端点复用）
pub(crate) fn negotiate_media(
    accept: Option<&str>,
    supported: &[&'static str],
) -> Result<usize, (StatusCode, String)> {
    let candidates = build_candidates(accept, supported);
    candidates.first().map(|c| c.format_idx).ok_or_else(|| {
        (
            StatusCode::NOT_ACCEPTABLE,
            format!("406 Not Acceptable：支持 {}", supported.join(", ")),
        )
    })
}

/// 提取 `Accept` 隐含的查询语法版本上限：
/// 若 Accept 存在且所有活跃候选均显式要求特定 `; version=`（无无版本或通配兜底），
/// 返回所有活跃候选中的最高兼容版本；否则返回 `None`（按默认 1.2 解析，由响应门控执行 406）。
pub(crate) fn accept_query_version(accept: Option<&str>) -> Option<SparqlVersionProfile> {
    let header = accept.map(str::trim).filter(|h| !h.is_empty())?;
    let active: Vec<AcceptEntry> = parse_accept(header)
        .into_iter()
        .filter(|e| !e.invalid_version && !e.invalid_format && e.q > 0.0)
        .collect();
    if active.is_empty() || active.iter().any(|e| e.version.is_none()) {
        return None;
    }
    active
        .into_iter()
        .filter_map(|e| e.version)
        .max_by_key(|v| match v {
            SparqlVersionProfile::V1_1 => 0u8,
            SparqlVersionProfile::V1_2Basic => 1,
            SparqlVersionProfile::V1_2 => 2,
        })
}

/// Single-format export: a specific exclusion cannot be defeated by a wildcard.
pub(crate) fn negotiate_json(accept: Option<&str>) -> Result<(), (StatusCode, String)> {
    let Some(header) = accept.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(());
    };
    let selected = parse_accept(header)
        .into_iter()
        .filter(|entry| !entry.invalid_version)
        .filter_map(|entry| {
            let specificity = match (entry.t.as_str(), entry.s.as_str()) {
                ("application", "json") => 2,
                ("application", "*") => 1,
                ("*", "*") => 0,
                _ => return None,
            };
            Some((specificity, entry.q))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    if selected.is_some_and(|(_, q)| q > 0.0) {
        Ok(())
    } else {
        Err((
            StatusCode::NOT_ACCEPTABLE,
            "physical export requires application/json".into(),
        ))
    }
}

#[derive(Debug, Clone, Copy)]
struct ResultCandidate {
    rep_idx: usize,
    entry_idx: usize,
    q: f32,
    media_spec: u8,
    format_spec: u8,
    version: Option<SparqlVersionProfile>,
}

fn build_result_candidates(accept: Option<&str>) -> Vec<ResultCandidate> {
    let Some(header) = accept.map(str::trim).filter(|h| !h.is_empty()) else {
        return vec![ResultCandidate {
            rep_idx: 0,
            entry_idx: 0,
            q: 1.0,
            media_spec: 2,
            format_spec: 0,
            version: None,
        }];
    };
    struct MatchedEntry {
        spec: (u8, u8),
        version: Option<SparqlVersionProfile>,
        q: f32,
        entry_idx: usize,
    }
    let entries = parse_accept(header);
    let mut out = Vec::new();
    for (rep_idx, rep) in RESULT_REPS.iter().enumerate() {
        let Some((sup_t, sup_s)) = rep.media.split_once('/') else {
            continue;
        };
        let mut matched: Vec<MatchedEntry> = Vec::new();
        for (entry_idx, e) in entries.iter().enumerate() {
            if e.invalid_version || e.invalid_format {
                continue;
            }
            let media_spec = if e.t == sup_t && e.s == sup_s {
                2
            } else if e.t == sup_t && e.s == "*" {
                1
            } else if e.t == "*" && e.s == "*" {
                0
            } else {
                continue;
            };
            if rep.requires_format_compact {
                // `application/sparql-results+json; format=compact` 仅由显式精确媒体 + format=compact 命中
                if media_spec < 2 || e.format.as_deref() != Some("compact") {
                    continue;
                }
                matched.push(MatchedEntry {
                    spec: (2, 1),
                    version: e.version,
                    q: e.q,
                    entry_idx,
                });
            } else {
                // 带 format=compact 的条目只针对 JsonCompact，不匹配也不排除 Pretty 或其它格式
                if e.format.is_some() {
                    continue;
                }
                if rep.exact_only && media_spec < 2 {
                    continue;
                }
                matched.push(MatchedEntry {
                    spec: (media_spec, 0),
                    version: e.version,
                    q: e.q,
                    entry_idx,
                });
            }
        }
        if matched.is_empty() {
            continue;
        }
        let max_spec = matched.iter().map(|m| m.spec).max().unwrap_or((0, 0));
        let top: Vec<_> = matched.into_iter().filter(|m| m.spec == max_spec).collect();
        let mut unversioned_q: Option<(f32, usize)> = None;
        let mut version_buckets: Vec<(SparqlVersionProfile, f32, usize)> = Vec::new();
        for m in top {
            match m.version {
                None => match unversioned_q {
                    Some((prev_q, _)) if prev_q >= m.q => {}
                    _ => unversioned_q = Some((m.q, m.entry_idx)),
                },
                Some(v) => {
                    if let Some(slot) = version_buckets.iter_mut().find(|b| b.0 == v) {
                        if m.q > slot.1 {
                            slot.1 = m.q;
                            slot.2 = m.entry_idx;
                        }
                    } else {
                        version_buckets.push((v, m.q, m.entry_idx));
                    }
                }
            }
        }
        if let Some((q, entry_idx)) = unversioned_q {
            if q > 0.0 {
                out.push(ResultCandidate {
                    rep_idx,
                    entry_idx,
                    q,
                    media_spec: max_spec.0,
                    format_spec: max_spec.1,
                    version: None,
                });
            }
        }
        for (v, q, entry_idx) in version_buckets {
            if q > 0.0 {
                out.push(ResultCandidate {
                    rep_idx,
                    entry_idx,
                    q,
                    media_spec: max_spec.0,
                    format_spec: max_spec.1,
                    version: Some(v),
                });
            }
        }
    }
    out.sort_by(|a, b| {
        b.q.total_cmp(&a.q)
            .then_with(|| b.media_spec.cmp(&a.media_spec))
            .then_with(|| b.format_spec.cmp(&a.format_spec))
            .then_with(|| a.rep_idx.cmp(&b.rep_idx))
            .then_with(|| a.entry_idx.cmp(&b.entry_idx))
    });
    let mut deduped: Vec<ResultCandidate> = Vec::with_capacity(out.len());
    for cand in out {
        if !deduped
            .iter()
            .any(|seen| seen.rep_idx == cand.rep_idx && seen.version == cand.version)
        {
            deduped.push(cand);
        }
    }
    deduped
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    format_idx: usize,
    entry_idx: usize,
    q: f32,
    specificity: u8,
    version: Option<SparqlVersionProfile>,
}

fn build_candidates(accept: Option<&str>, supported: &[&'static str]) -> Vec<Candidate> {
    let Some(header) = accept.map(str::trim).filter(|h| !h.is_empty()) else {
        return if supported.is_empty() {
            Vec::new()
        } else {
            vec![Candidate {
                format_idx: 0,
                entry_idx: 0,
                q: 1.0,
                specificity: 2,
                version: None,
            }]
        };
    };
    let entries = parse_accept(header);
    let mut out = Vec::new();
    for (format_idx, sup) in supported.iter().enumerate() {
        let Some((sup_t, sup_s)) = sup.split_once('/') else {
            continue;
        };
        // RFC 9110 §12.5.1：对每种具体表示按最高媒体特异性匹配，避免精确低 q 被宽通配高 q 覆盖；
        // 同时按显式 version 分桶保留 1.1 / 1.2-basic / 1.2 降级候选。
        let mut matched: Vec<(u8, Option<SparqlVersionProfile>, f32, usize)> = Vec::new();
        for (entry_idx, e) in entries.iter().enumerate() {
            if e.invalid_version || e.invalid_format {
                continue;
            }
            // 带 format=compact 的条目仅针对紧凑 JSON 变体，不匹配也不排除普通 Pretty 表示
            if e.format.as_deref() == Some("compact") {
                continue;
            }
            let spec = if e.t == sup_t && e.s == sup_s {
                2
            } else if e.t == sup_t && e.s == "*" {
                1
            } else if e.t == "*" && e.s == "*" {
                0
            } else {
                continue;
            };
            matched.push((spec, e.version, e.q, entry_idx));
        }
        if matched.is_empty() {
            continue;
        }
        let max_spec = matched.iter().map(|m| m.0).max().unwrap_or(0);
        let top: Vec<_> = matched.into_iter().filter(|m| m.0 == max_spec).collect();
        // 对无版本通配与各显式版本分别求有效 q；无版本 q=0 排除该特异度下该格式全部未另行显式给正 q 的版本
        let mut unversioned_q: Option<(f32, usize)> = None;
        let mut version_buckets: Vec<(SparqlVersionProfile, f32, usize)> = Vec::new();
        for (_, ver, q, entry_idx) in top {
            match ver {
                None => match unversioned_q {
                    Some((prev_q, _)) if prev_q >= q => {}
                    _ => unversioned_q = Some((q, entry_idx)),
                },
                Some(v) => {
                    if let Some(slot) = version_buckets.iter_mut().find(|b| b.0 == v) {
                        if q > slot.1 {
                            slot.1 = q;
                            slot.2 = entry_idx;
                        }
                    } else {
                        version_buckets.push((v, q, entry_idx));
                    }
                }
            }
        }
        if let Some((q, entry_idx)) = unversioned_q {
            if q > 0.0 {
                out.push(Candidate {
                    format_idx,
                    entry_idx,
                    q,
                    specificity: max_spec,
                    version: None,
                });
            }
        }
        for (v, q, entry_idx) in version_buckets {
            if q > 0.0 {
                out.push(Candidate {
                    format_idx,
                    entry_idx,
                    q,
                    specificity: max_spec,
                    version: Some(v),
                });
            }
        }
    }
    out.sort_by(|a, b| {
        b.q.total_cmp(&a.q)
            .then_with(|| b.specificity.cmp(&a.specificity))
            .then_with(|| a.format_idx.cmp(&b.format_idx))
            .then_with(|| a.entry_idx.cmp(&b.entry_idx))
    });
    // 同一 (format_idx, version) 仅保留最优候选
    let mut deduped: Vec<Candidate> = Vec::with_capacity(out.len());
    for cand in out {
        if !deduped
            .iter()
            .any(|seen| seen.format_idx == cand.format_idx && seen.version == cand.version)
        {
            deduped.push(cand);
        }
    }
    deduped
}

/// Accept 头条目（媒体类型小写归一；保留 `; version=` 与可选 `; format=`）
#[derive(Debug, Clone)]
pub(crate) struct AcceptEntry {
    pub(crate) t: String,
    pub(crate) s: String,
    pub(crate) q: f32,
    pub(crate) version: Option<SparqlVersionProfile>,
    pub(crate) invalid_version: bool,
    pub(crate) format: Option<String>,
    pub(crate) invalid_format: bool,
}

/// 解析逗号分隔的 media-range 列表（`type/subtype;version=...;format=...;charset=...;q=x`）
pub(crate) fn parse_accept(header: &str) -> Vec<AcceptEntry> {
    split_outside_quotes(header, ',')
        .into_iter()
        .filter_map(|part| {
            let mut segs = split_outside_quotes(part, ';').into_iter();
            let mt = segs.next()?.trim().to_ascii_lowercase();
            if mt.is_empty() {
                return None;
            }
            let (t, s) = match mt.split_once('/') {
                Some((t, s)) => {
                    let t = t.trim();
                    let s = s.trim();
                    if t.is_empty() || s.is_empty() {
                        return None;
                    }
                    (t.to_string(), s.to_string())
                }
                // 裸 `*` 宽进为 `*/*`；其余无斜杠形态跳过
                None => {
                    if mt == "*" {
                        ("*".into(), "*".into())
                    } else {
                        return None;
                    }
                }
            };
            let mut q = 1.0f32;
            let mut version: Option<SparqlVersionProfile> = None;
            let mut invalid_version = false;
            let mut format: Option<String> = None;
            let mut invalid_format = false;
            for p in segs {
                let p = p.trim();
                if p.is_empty() {
                    continue;
                }
                let Some((k, v)) = p.split_once('=') else {
                    continue;
                };
                let key = k.trim();
                if key.eq_ignore_ascii_case("q") {
                    if let Ok(parsed) = v.trim().parse::<f32>() {
                        if parsed.is_finite() && (0.0..=1.0).contains(&parsed) {
                            q = parsed;
                        }
                    }
                } else if key.eq_ignore_ascii_case("version") {
                    match parse_protocol_version(v) {
                        Ok(prof) => {
                            if let Some(prev) = version {
                                if prev != prof {
                                    invalid_version = true;
                                }
                            }
                            version = Some(prof);
                        }
                        Err(_) => {
                            invalid_version = true;
                        }
                    }
                } else if key.eq_ignore_ascii_case("format") {
                    match unquote_param_value(v) {
                        Ok(val) => {
                            let norm = val.trim().to_ascii_lowercase();
                            if let Some(prev) = &format {
                                if prev != &norm {
                                    invalid_format = true;
                                }
                            } else if !norm.is_empty() {
                                format = Some(norm);
                            }
                        }
                        Err(_) => {
                            invalid_format = true;
                        }
                    }
                }
            }
            Some(AcceptEntry {
                t,
                s,
                q,
                version,
                invalid_version,
                format,
                invalid_format,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::term::{BaseDir, Literal, NamedNode};
    use rena_rdf::triple_term::TripleTerm;
    use std::sync::Arc;

    // 覆盖:批 AF（ADR-AF1）——协商语义矩阵：缺省/q 排序/特异性/通配/q=0/406
    #[test]
    fn af_negotiate_matrix() {
        // 缺省族
        assert!(matches!(negotiate_result(None), Ok(ResultOut::Json)));
        assert!(matches!(negotiate_result(Some("")), Ok(ResultOut::Json)));
        assert!(matches!(negotiate_result(Some("*/*")), Ok(ResultOut::Json)));
        // 浏览器串：text/html 不可用，*/* 兜底 → 缺省 JSON
        assert!(matches!(
            negotiate_result(Some(
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
            )),
            Ok(ResultOut::Json)
        ));
        // 具体类型直选
        assert!(matches!(
            negotiate_result(Some("text/csv")),
            Ok(ResultOut::Csv)
        ));
        assert!(matches!(
            negotiate_result(Some("APPLICATION/SPARQL-RESULTS+XML")),
            Ok(ResultOut::Xml)
        ));
        // q 排序：csv 0.9 > xml 0.5
        assert!(matches!(
            negotiate_result(Some("application/sparql-results+xml;q=0.5, text/csv;q=0.9")),
            Ok(ResultOut::Csv)
        ));
        // 特异性：具体类型胜通配（json 具体 =1.0 > */* =1.0）
        assert!(matches!(
            negotiate_result(Some("*/*, application/sparql-results+json")),
            Ok(ResultOut::Json)
        ));
        // 带参数：charset 不干扰，q 参与
        assert!(matches!(
            negotiate_result(Some("text/csv; charset=utf-8; q=0.1, */*; q=0.05")),
            Ok(ResultOut::Csv)
        ));
        // q=0 排除：csv 显式拒绝 + 无其他可匹配 → 406
        assert!(negotiate_result(Some("text/csv;q=0")).is_err());
        // 不可接受 → 406
        assert!(negotiate_result(Some("text/plain")).is_err());
        assert!(negotiate_rdf(Some("text/plain")).is_err());
        // RDF 面：缺省 Turtle、六格式直选、平局取支持面靠前
        assert!(matches!(negotiate_rdf(None), Ok(RdfOut::Turtle)));
        assert!(matches!(
            negotiate_rdf(Some("application/ld+json")),
            Ok(RdfOut::JsonLd)
        ));
        assert!(matches!(
            negotiate_rdf(Some("application/rdf+xml")),
            Ok(RdfOut::RdfXml)
        ));
        assert!(matches!(
            negotiate_rdf(Some("application/trig")),
            Ok(RdfOut::TriG)
        ));
        assert!(matches!(
            negotiate_rdf(Some("application/n-quads")),
            Ok(RdfOut::NQuads)
        ));
        // 既有行为回归锚：单发 n-triples → NT（http.rs 既有断言形态）
        assert!(matches!(
            negotiate_rdf(Some("application/n-triples")),
            Ok(RdfOut::NTriples)
        ));
        // 应用子类型通配 application/* 命中 RDF 面具体类型
        assert!(matches!(
            negotiate_rdf(Some("application/*")),
            Ok(RdfOut::NTriples)
        ));
    }

    #[test]
    fn version_param_and_capability_negotiation() {
        let ct =
            parse_content_type("Application/SPARQL-Query; charset=utf-8; VERSION=\"1.2-BASIC\"")
                .unwrap();
        assert_eq!(ct.essence, "application/sparql-query");
        assert_eq!(ct.version, Some(SparqlVersionProfile::V1_2Basic));
        assert!(parse_content_type("application/sparql-query; version=\"9.9\"").is_err());

        let parsed =
            parse_accept("text/turtle; VERSION=\"1.2\"; charset=utf-8; q=0.8, application/n-triples; version=1.1");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].version, Some(SparqlVersionProfile::V1_2));
        assert!((parsed[0].q - 0.8).abs() < 1e-6);
        assert_eq!(parsed[1].version, Some(SparqlVersionProfile::V1_1));

        // 未知 Accept version 返 406
        assert_eq!(
            negotiate_rdf_for_caps(
                Some("text/turtle; version=9.9"),
                TermCapabilities::default()
            )
            .unwrap_err()
            .0,
            StatusCode::NOT_ACCEPTABLE
        );

        let tt_quad = Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new("http://ex/s")),
            p: NamedNode::new("http://ex/p"),
            o: Term::Triple(Arc::new(TripleTerm::new(
                Term::NamedNode(NamedNode::new("http://ex/a")),
                NamedNode::new("http://ex/b"),
                Term::NamedNode(NamedNode::new("http://ex/c")),
            ))),
        };
        let dir_quad = Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new("http://ex/s")),
            p: NamedNode::new("http://ex/p"),
            o: Term::Literal(Literal {
                lexical: "hi".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: Some(BaseDir::Ltr),
            }),
        };
        let tt_caps = TermCapabilities::from_quads(&[tt_quad]);
        let dir_caps = TermCapabilities::from_quads(&[dir_quad]);

        // JSON-LD 禁 TripleTerm；高优 JSON-LD 被跳过，顺延匹配 Turtle
        let picked =
            negotiate_rdf_for_caps(Some("application/ld+json, text/turtle;q=0.5"), tt_caps)
                .unwrap();
        assert_eq!(picked.out, RdfOut::Turtle);
        assert_eq!(picked.version, SparqlVersionProfile::V1_2);

        // 仅 JSON-LD + TripleTerm → 406
        assert_eq!(
            negotiate_rdf_for_caps(Some("application/ld+json"), tt_caps)
                .unwrap_err()
                .0,
            StatusCode::NOT_ACCEPTABLE
        );

        // 1.1 禁 TripleTerm 与 dir；1.2-basic 禁 TripleTerm 但允 dir
        assert_eq!(
            negotiate_rdf_for_caps(Some("text/turtle; version=1.1"), dir_caps)
                .unwrap_err()
                .0,
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            negotiate_rdf_for_caps(Some("text/turtle; version=1.2-basic"), dir_caps)
                .unwrap()
                .version,
            SparqlVersionProfile::V1_2Basic
        );
        assert_eq!(
            negotiate_rdf_for_caps(Some("text/turtle; version=1.2-basic"), tt_caps)
                .unwrap_err()
                .0,
            StatusCode::NOT_ACCEPTABLE
        );
        // 1.1 不兼容后顺延匹配同一格式的 1.2 候选
        let fallback = negotiate_rdf_for_caps(
            Some("text/turtle; version=1.1, text/turtle; version=1.2; q=0.5"),
            tt_caps,
        )
        .unwrap();
        assert_eq!(fallback.out, RdfOut::Turtle);
        assert_eq!(fallback.version, SparqlVersionProfile::V1_2);
    }

    #[test]
    fn issue153_rfc9110_encoding_and_specific_q_matrix() {
        // 缺头 / 空头 → identity
        assert_eq!(
            negotiate_encoding(None).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Identity,
                identity_acceptable: true
            }
        );
        assert_eq!(
            negotiate_encoding(Some("   ")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Identity,
                identity_acceptable: true
            }
        );
        // 同权偏好 zstd > gzip > identity
        assert_eq!(
            negotiate_encoding(Some("gzip, zstd")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Zstd,
                identity_acceptable: true
            }
        );
        assert_eq!(
            negotiate_encoding(Some("x-gzip")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Gzip,
                identity_acceptable: true
            }
        );
        // 显式权重覆盖默认偏好
        assert_eq!(
            negotiate_encoding(Some("zstd;q=0.5, gzip;q=0.9")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Gzip,
                identity_acceptable: true
            }
        );
        // 显式高权 identity 胜过低权 gzip
        assert_eq!(
            negotiate_encoding(Some("gzip;q=0.5, identity;q=0.9")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Identity,
                identity_acceptable: true
            }
        );
        // 仅未知编码时默认兜底 identity
        assert_eq!(
            negotiate_encoding(Some("br")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Identity,
                identity_acceptable: true
            }
        );
        // 显式排除不被 * 复活：gzip;q=0, *;q=1 → 选 zstd
        assert_eq!(
            negotiate_encoding(Some("gzip;q=0, *;q=1")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Zstd,
                identity_acceptable: true
            }
        );
        // 短响应排除 identity 但允许 gzip → preferred=Gzip, identity_acceptable=false
        assert_eq!(
            negotiate_encoding(Some("gzip, identity;q=0")).unwrap(),
            EncodingDecision {
                preferred: ContentEncoding::Gzip,
                identity_acceptable: false
            }
        );
        // 全部排除 → 406
        assert_eq!(
            negotiate_encoding(Some("br, *;q=0")).unwrap_err().0,
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            negotiate_encoding(Some("identity;q=0")).unwrap_err().0,
            StatusCode::NOT_ACCEPTABLE
        );
        // 精确低 q 不被 */* 高 q 覆盖（RFC 9110 §12.5.1）
        assert_eq!(
            negotiate_result(Some("application/sparql-results+json;q=0.1, */*;q=0.9")).unwrap(),
            ResultOut::Xml
        );
        // format=compact;q=0 不排除普通 Pretty JSON
        assert_eq!(
            negotiate_result(Some(
                "application/sparql-results+json;format=compact;q=0, application/sparql-results+json"
            ))
            .unwrap(),
            ResultOut::Json
        );
    }
}
