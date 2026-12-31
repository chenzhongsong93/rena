//! OBO 1.4 flat 格式 → OBO-in-OWL 映射子集（批 CE / ADR-CE1 P3 #10）
//!
//! 映射表（OBO-in-OWL 惯例，裁决留档见批 CE 报告）：
//! - `[Term]` → `owl:Class`；`[Typedef]` → `owl:ObjectProperty`；
//!   `[Instance]` → `owl:NamedIndividual`（+ `instance_of:` → `rdf:type`）
//! - id → IRI：`http://purl.obolibrary.org/obo/{id 冒号转下划线}` 惯例；
//!   已含 `http://`/`https://` scheme 的 id 原样使用
//! - `name:` → `rdfs:label`；`def:` → `IAO_0000115`；`comment:` → `rdfs:comment`
//! - `is_a:` → Term 位 `rdfs:subClassOf` / Typedef 位 `rdfs:subPropertyOf`
//! - `relationship: R B` → `SubClassOf(A, ObjectSomeValuesFrom(R,B))`
//!   restriction bnode 四件组
//! - `intersection_of:`（≥1 条；两词形态 `R B` = 限制成员）→
//!   `owl:equivalentClass` + `owl:intersectionOf` RDF 表；`union_of:` 同族
//!   → `owl:unionOf`
//! - `equivalent_to:` → `owl:equivalentClass`；`disjoint_from:` → `owl:disjointWith`
//! - `synonym: "text" SCOPE [xrefs]` → `oboInOwl:has{Exact,Broad,Narrow,Related}Synonym`
//!   （scope 缺席 → `oboInOwl:hasSynonym`；synonym typedef 词忽略）；
//!   `xref:` → `oboInOwl:hasDbXref`；def/synonym 内嵌 [xrefs] 同挂 hasDbXref
//!   （v1 简化：不做 axiom 注解，直接挂宿主——留档）
//! - `is_obsolete: true` → `owl:deprecated "true"^^xsd:boolean`
//! - `namespace:` → `oboInOwl:hasOBONamespace`；`subset:` → `oboInOwl:inSubset`
//! - Typedef 专属：`domain:`/`range:` → `rdfs:domain`/`rdfs:range`；
//!   `inverse_of:` → `owl:inverseOf`；`transitive: true` → `owl:TransitiveProperty`；
//!   `symmetric: true` → `owl:SymmetricProperty`
//! - Instance 专属：`property_value: R V`（V 为 id 或 `"lit"^^<dt>` 词法）
//!
//! 纪律：未知 tag 忽略 + 计数入 parse stats（不 fail——`parse_with_stats`
//! 公开面）；stanza 缺 `id:` fail-closed；tag-value 行词法坏（无冒号/未闭合
//! 引号）fail-closed；行尾 `{qualifier}` 与 `! comment` 引号外剥除。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};
use std::collections::BTreeMap;

pub struct OboParser;

/// 装载统计（未知 tag 计数面——忽略不 fail 的可见性出口）
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OboStats {
    /// 未知/不适用 tag → 出现次数
    pub unknown_tags: BTreeMap<String, usize>,
    pub terms: usize,
    pub typedefs: usize,
    pub instances: usize,
}

const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const OBOINOWL: &str = "http://www.geneontology.org/formats/oboInOwl#";
const IAO_DEFINITION: &str = "http://purl.obolibrary.org/obo/IAO_0000115";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

impl OboParser {
    /// 带统计装载（未知 tag 计数出口；trait `parse` 丢弃统计）
    pub fn parse_with_stats(reader: &[u8]) -> Result<(Vec<Quad>, OboStats), RdfError> {
        let text = String::from_utf8(reader.to_vec()).map_err(|_| RdfError::Parse {
            line: 0,
            col: 0,
            kind: "OBO 非 UTF-8 输入".into(),
        })?;
        parse_document(&text)
    }
}

impl RdfParser for OboParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        match Self::parse_with_stats(reader) {
            Ok((quads, _stats)) => Box::new(quads.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::Obo
    }
}

// ---------- 词法层 ----------

/// 剥除行尾 `{qualifier}` 与 `! comment`（引号外），并 trim。
fn strip_modifiers(v: &str) -> &str {
    let bytes = v.as_bytes();
    let mut in_quote = false;
    let mut escaped = false;
    let mut end = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quote => escaped = true,
            b'"' => in_quote = !in_quote,
            b'{' | b'!' if !in_quote => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    v[..end].trim()
}

/// 引号文本 + 剩余尾部分离：`"text" rest...`。返回 (展开后文本, 尾部)。
fn split_quoted(v: &str, line: usize) -> Result<(String, &str), RdfError> {
    let err = |kind: &str| RdfError::Parse {
        line,
        col: 0,
        kind: kind.to_string(),
    };
    if !v.starts_with('"') {
        return Err(err("OBO 值须以引号起始"));
    }
    let mut out = String::new();
    let mut chars = v.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                let rest = &v[i + 1..];
                return Ok((out, rest));
            }
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, 'r')) => out.push('\r'),
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, 'W')) => out.push(' '), // OBO 历史空格转义
                Some((_, other)) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return Err(err("OBO 转义未完结")),
            },
            _ => out.push(c),
        }
    }
    Err(err("OBO 引号未闭合"))
}

/// 尾部分方括号 xref 列表：`[a, b]` → [a, b]（无则空）。
fn split_xrefs(rest: &str) -> Vec<String> {
    let rest = rest.trim();
    let Some(inner) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
        return Vec::new();
    };
    inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

// ---------- 映射层 ----------

fn nn(iri: impl Into<String>) -> NamedNode {
    NamedNode::new(iri)
}

fn lit(text: impl Into<String>) -> Term {
    Term::Literal(Literal {
        lexical: text.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// id → IRI（purl 惯例；已含 scheme 原样）
fn obo_id_to_iri(id: &str) -> String {
    if id.starts_with("http://") || id.starts_with("https://") {
        id.to_string()
    } else {
        format!("http://purl.obolibrary.org/obo/{}", id.replace(':', "_"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StanzaKind {
    Term,
    Typedef,
    Instance,
}

struct Ctx<'a> {
    quads: Vec<Quad>,
    stats: &'a mut OboStats,
    session: u64,
    bnode_seq: u64,
}

impl Ctx<'_> {
    fn push(&mut self, s: Term, p: &str, o: Term) {
        self.quads.push(Quad::triple(s, nn(p), o));
    }

    fn fresh_bnode(&mut self) -> Term {
        self.bnode_seq += 1;
        Term::BlankNode(super::scope_bnode_label(
            self.session,
            &format!("obo-{}", self.bnode_seq),
        ))
    }

    fn unknown(&mut self, tag: &str) {
        *self.stats.unknown_tags.entry(tag.to_string()).or_insert(0) += 1;
    }

    /// restriction bnode 四件组：ObjectSomeValuesFrom(R, B)
    fn some_values_from(&mut self, rel: &str, target: &str) -> Term {
        let b = self.fresh_bnode();
        self.push(
            b.clone(),
            &format!("{RDF}type"),
            Term::NamedNode(nn(format!("{OWL}Restriction"))),
        );
        self.push(
            b.clone(),
            &format!("{OWL}onProperty"),
            Term::NamedNode(nn(obo_id_to_iri(rel))),
        );
        self.push(
            b.clone(),
            &format!("{OWL}someValuesFrom"),
            Term::NamedNode(nn(obo_id_to_iri(target))),
        );
        b
    }

    /// RDF 表（first/rest 链）：members → 表头 bnode（空表 → rdf:nil）
    fn rdf_list(&mut self, members: Vec<Term>) -> Term {
        let mut tail = Term::NamedNode(nn(format!("{RDF}nil")));
        for m in members.into_iter().rev() {
            let cell = self.fresh_bnode();
            self.push(cell.clone(), &format!("{RDF}first"), m);
            self.push(cell.clone(), &format!("{RDF}rest"), tail);
            tail = cell;
        }
        tail
    }
}

/// `intersection_of:`/`union_of:` 成员：一词 = 类；两词 = relationship 限制。
fn parse_member(v: &str, cx: &mut Ctx) -> Term {
    let mut toks = v.split_whitespace();
    match (toks.next(), toks.next()) {
        (Some(rel), Some(target)) => cx.some_values_from(rel, target),
        (Some(cls), None) => Term::NamedNode(nn(obo_id_to_iri(cls))),
        _ => Term::NamedNode(nn(obo_id_to_iri(v.trim()))),
    }
}

fn emit_synonym(cx: &mut Ctx, subj: &Term, value: &str, line: usize) -> Result<(), RdfError> {
    let (text, rest) = split_quoted(value, line)?;
    // rest: ` SCOPE [typedef] [xrefs]`——首词大写 scope 消费，typedef 词忽略
    let (before_bracket, xrefs) = match rest.split_once('[') {
        Some((head, tail)) => (head, split_xrefs(&format!("[{tail}"))),
        None => (rest, Vec::new()),
    };
    let mut toks = before_bracket.split_whitespace();
    let scope_pred = match toks.next() {
        Some("EXACT") => "hasExactSynonym",
        Some("BROAD") => "hasBroadSynonym",
        Some("NARROW") => "hasNarrowSynonym",
        Some("RELATED") => "hasRelatedSynonym",
        _ => "hasSynonym",
    };
    cx.push(subj.clone(), &format!("{OBOINOWL}{scope_pred}"), lit(text));
    for x in xrefs {
        cx.push(subj.clone(), &format!("{OBOINOWL}hasDbXref"), lit(x));
    }
    Ok(())
}

fn emit_def(cx: &mut Ctx, subj: &Term, value: &str, line: usize) -> Result<(), RdfError> {
    let (text, rest) = split_quoted(value, line)?;
    cx.push(subj.clone(), IAO_DEFINITION, lit(text));
    for x in split_xrefs(rest) {
        cx.push(subj.clone(), &format!("{OBOINOWL}hasDbXref"), lit(x));
    }
    Ok(())
}

/// `property_value: R V`：V 为 id 或 `"lit"^^<dt>`/`"lit"` 词法。
fn emit_property_value(
    cx: &mut Ctx,
    subj: &Term,
    value: &str,
    line: usize,
) -> Result<(), RdfError> {
    let err = |kind: &str| RdfError::Parse {
        line,
        col: 0,
        kind: kind.to_string(),
    };
    let (rel, v) = value
        .split_once(char::is_whitespace)
        .ok_or_else(|| err("OBO property_value 须为 `R V` 两词"))?;
    let pred = obo_id_to_iri(rel.trim());
    let v = v.trim();
    let obj = if v.starts_with('"') {
        let (text, rest) = split_quoted(v, line)?;
        let rest = rest.trim();
        let mut l = Literal {
            lexical: text,
            datatype: None,
            lang: None,
            dir: None,
        };
        if let Some(dt) = rest.strip_prefix("^^") {
            let dt = dt.trim().trim_start_matches('<').trim_end_matches('>');
            l.datatype = Some(nn(dt));
        }
        l.canonicalize();
        Term::Literal(l)
    } else {
        Term::NamedNode(nn(obo_id_to_iri(v)))
    };
    cx.push(subj.clone(), &pred, obj);
    Ok(())
}

fn emit_stanza(
    kind: StanzaKind,
    tags: &[(String, String, usize)],
    cx: &mut Ctx,
) -> Result<(), RdfError> {
    let err = |line: usize, kind_s: &str| RdfError::Parse {
        line,
        col: 0,
        kind: kind_s.to_string(),
    };
    let id_line = tags.iter().find(|(t, _, _)| t == "id");
    let Some((_, id, _)) = id_line else {
        let line = tags.first().map(|(_, _, l)| *l).unwrap_or(0);
        return Err(err(line, "OBO stanza 缺 id:（fail-closed）"));
    };
    let subj = Term::NamedNode(nn(obo_id_to_iri(id.trim())));
    let type_iri = match kind {
        StanzaKind::Term => format!("{OWL}Class"),
        StanzaKind::Typedef => format!("{OWL}ObjectProperty"),
        StanzaKind::Instance => format!("{OWL}NamedIndividual"),
    };
    cx.push(
        subj.clone(),
        &format!("{RDF}type"),
        Term::NamedNode(nn(type_iri)),
    );

    // intersection_of/union_of 聚集（RDF 表一次性产出）
    let mut intersection: Vec<Term> = Vec::new();
    let mut union: Vec<Term> = Vec::new();
    for (tag, value, _) in tags {
        match tag.as_str() {
            "intersection_of" if kind == StanzaKind::Term => {
                intersection.push(parse_member(value, cx));
            }
            "union_of" if kind == StanzaKind::Term => {
                union.push(parse_member(value, cx));
            }
            _ => {}
        }
    }
    if !intersection.is_empty() {
        let coll = cx.rdf_list(intersection);
        let eq = cx.fresh_bnode();
        cx.push(subj.clone(), &format!("{OWL}equivalentClass"), eq.clone());
        cx.push(eq, &format!("{OWL}intersectionOf"), coll);
    }
    if !union.is_empty() {
        let coll = cx.rdf_list(union);
        let eq = cx.fresh_bnode();
        cx.push(subj.clone(), &format!("{OWL}equivalentClass"), eq.clone());
        cx.push(eq, &format!("{OWL}unionOf"), coll);
    }

    for (tag, value, line) in tags {
        let line = *line;
        match (kind, tag.as_str()) {
            (_, "id") => {}
            (_, "name") => cx.push(subj.clone(), &format!("{RDFS}label"), lit(value)),
            (_, "def") => emit_def(cx, &subj, value, line)?,
            (_, "comment") => cx.push(subj.clone(), &format!("{RDFS}comment"), lit(value)),
            (_, "namespace") => cx.push(
                subj.clone(),
                &format!("{OBOINOWL}hasOBONamespace"),
                lit(value),
            ),
            (_, "subset") => cx.push(subj.clone(), &format!("{OBOINOWL}inSubset"), lit(value)),
            (_, "synonym") => emit_synonym(cx, &subj, value, line)?,
            (_, "xref") => cx.push(subj.clone(), &format!("{OBOINOWL}hasDbXref"), lit(value)),
            (_, "is_obsolete") => {
                if value.trim() == "true" {
                    cx.push(
                        subj.clone(),
                        &format!("{OWL}deprecated"),
                        Term::Literal(Literal {
                            lexical: "true".into(),
                            datatype: Some(nn(XSD_BOOLEAN)),
                            lang: None,
                            dir: None,
                        }),
                    );
                }
            }
            (StanzaKind::Term, "is_a") => {
                let target = value.split_whitespace().next().unwrap_or("");
                cx.push(
                    subj.clone(),
                    &format!("{RDFS}subClassOf"),
                    Term::NamedNode(nn(obo_id_to_iri(target))),
                );
            }
            (StanzaKind::Typedef, "is_a") => {
                let target = value.split_whitespace().next().unwrap_or("");
                cx.push(
                    subj.clone(),
                    &format!("{RDFS}subPropertyOf"),
                    Term::NamedNode(nn(obo_id_to_iri(target))),
                );
            }
            (StanzaKind::Instance, "instance_of") => {
                let target = value.split_whitespace().next().unwrap_or("");
                cx.push(
                    subj.clone(),
                    &format!("{RDF}type"),
                    Term::NamedNode(nn(obo_id_to_iri(target))),
                );
            }
            (StanzaKind::Term, "relationship") => {
                let mut toks = value.split_whitespace();
                let (Some(rel), Some(target)) = (toks.next(), toks.next()) else {
                    return Err(err(line, "OBO relationship 须为 `R B` 两词"));
                };
                let b = cx.some_values_from(rel, target);
                cx.push(subj.clone(), &format!("{RDFS}subClassOf"), b);
            }
            (StanzaKind::Term, "equivalent_to") => {
                let target = value.split_whitespace().next().unwrap_or("");
                cx.push(
                    subj.clone(),
                    &format!("{OWL}equivalentClass"),
                    Term::NamedNode(nn(obo_id_to_iri(target))),
                );
            }
            (StanzaKind::Term, "disjoint_from") => {
                let target = value.split_whitespace().next().unwrap_or("");
                cx.push(
                    subj.clone(),
                    &format!("{OWL}disjointWith"),
                    Term::NamedNode(nn(obo_id_to_iri(target))),
                );
            }
            (StanzaKind::Term, "intersection_of") | (StanzaKind::Term, "union_of") => {}
            (StanzaKind::Typedef, "domain") => {
                cx.push(
                    subj.clone(),
                    &format!("{RDFS}domain"),
                    Term::NamedNode(nn(obo_id_to_iri(value.trim()))),
                );
            }
            (StanzaKind::Typedef, "range") => {
                cx.push(
                    subj.clone(),
                    &format!("{RDFS}range"),
                    Term::NamedNode(nn(obo_id_to_iri(value.trim()))),
                );
            }
            (StanzaKind::Typedef, "inverse_of") => {
                cx.push(
                    subj.clone(),
                    &format!("{OWL}inverseOf"),
                    Term::NamedNode(nn(obo_id_to_iri(value.trim()))),
                );
            }
            (StanzaKind::Typedef, "transitive") => {
                if value.trim() == "true" {
                    cx.push(
                        subj.clone(),
                        &format!("{RDF}type"),
                        Term::NamedNode(nn(format!("{OWL}TransitiveProperty"))),
                    );
                }
            }
            (StanzaKind::Typedef, "symmetric") => {
                if value.trim() == "true" {
                    cx.push(
                        subj.clone(),
                        &format!("{RDF}type"),
                        Term::NamedNode(nn(format!("{OWL}SymmetricProperty"))),
                    );
                }
            }
            (StanzaKind::Instance, "property_value") => {
                emit_property_value(cx, &subj, value, line)?;
            }
            // 未知/不适用 tag：忽略 + 计数（不 fail）
            (_, other) => cx.unknown(other),
        }
    }
    Ok(())
}

fn parse_document(text: &str) -> Result<(Vec<Quad>, OboStats), RdfError> {
    let session = super::next_bnode_session();
    let mut stats = OboStats::default();
    let mut cx = Ctx {
        quads: Vec::new(),
        stats: &mut stats,
        session,
        bnode_seq: 0,
    };
    let mut cur_kind: Option<StanzaKind> = None;
    let mut cur_tags: Vec<(String, String, usize)> = Vec::new();

    let flush = |cx: &mut Ctx,
                 cur_kind: &mut Option<StanzaKind>,
                 cur_tags: &mut Vec<(String, String, usize)>|
     -> Result<(), RdfError> {
        if let Some(k) = cur_kind.take() {
            match k {
                StanzaKind::Term => cx.stats.terms += 1,
                StanzaKind::Typedef => cx.stats.typedefs += 1,
                StanzaKind::Instance => cx.stats.instances += 1,
            }
            emit_stanza(k, cur_tags, cx)?;
            cur_tags.clear();
        }
        Ok(())
    };

    for (ln, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let ln = ln + 1;
        if line.is_empty() || line.starts_with('!') {
            continue;
        }
        if line.starts_with('[') {
            flush(&mut cx, &mut cur_kind, &mut cur_tags)?;
            cur_kind = Some(match line {
                "[Term]" => StanzaKind::Term,
                "[Typedef]" => StanzaKind::Typedef,
                "[Instance]" => StanzaKind::Instance,
                other => {
                    return Err(RdfError::Parse {
                        line: ln,
                        col: 0,
                        kind: format!("OBO 未知 stanza 头 {other}（fail-closed）"),
                    })
                }
            });
            continue;
        }
        if cur_kind.is_none() {
            // 头段（format-version/ontology 等）：整体忽略，不产三元组
            continue;
        }
        let Some((tag, value)) = line.split_once(':') else {
            return Err(RdfError::Parse {
                line: ln,
                col: 0,
                kind: "OBO tag-value 行无冒号分隔".into(),
            });
        };
        cur_tags.push((
            tag.trim().to_string(),
            strip_modifiers(value).to_string(),
            ln,
        ));
    }
    flush(&mut cx, &mut cur_kind, &mut cur_tags)?;
    Ok((cx.quads, stats))
}
