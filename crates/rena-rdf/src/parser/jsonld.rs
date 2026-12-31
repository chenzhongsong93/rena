//! JSON-LD 解析器（json-ld crate 适配，批 C T5 / 决策 D1 + RDF 1.2 @direction 扩展）
//!
//! 核心：json-ld crate 的 `JsonLdProcessor::to_rdf_using` 实现 JSON-LD 1.1 算法族
//! （expand + relabel/canonicalize），异步 API 用本地 noop-waker `block_on` 收敛成同步
//! `RdfParser`（决策 D1③：不引 futures/tokio 进 rena-rdf）。远程 @context 用
//! `NoLoader` 离线拒绝（决策 D1①）：远程引用由 Loader 返回 LoadError，错误入流。
//!
//! 方向标签（`@direction` / `i18n` datatype）说明：
//! - `json-ld 0.21.4` 原生 `rdf_value_with` 会丢弃 `@direction`（`rdf_types::Literal` 无
//!   direction 字段）、对无语言 `@direction` 错产出 `i18n#<dir>`（缺 `_`）、且对
//!   `compound-literal` 留空 `triples: None`。
//! - 本模块从 `ExpandedDocument` 遍历发出 RDF 四元组，按 `JsonLdRdfDirection` 完整支持：
//!   1. `NativeRdf12`（默认 `RdfParser` 入口）：将 `@language` + `@direction` 及
//!      `https://www.w3.org/ns/i18n#<lang>_<ltr|rtl>` 映射为 `Literal { dir: Some(...), .. }`；
//!   2. `I18nDatatype`：输出 W3C `https://www.w3.org/ns/i18n#<lang_lc>_<dir>` / `#_<dir>`；
//!   3. `CompoundLiteral`：输出 `rdf:value` / `rdf:direction` / 可选小写 `rdf:language` 三元组；
//!   4. `Ignore`：沿用 JSON-LD 1.1 `rdfDirection: null` 忽略 `@direction` 的规范行为。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{BaseDir, Literal, NamedNode, Quad, Term};
use json_ld::object::{value::Literal as JldLiteral, Value as JldValue};
use json_ld::quad::{LdQuads, ObjectRef, PropertyRef, QuadRef};
use json_ld::rdf::{RDF_DIRECTION, RDF_FIRST, RDF_JSON, RDF_NIL, RDF_REST, RDF_TYPE, RDF_VALUE};
use json_ld::syntax::{Parse, Print};
use json_ld::{
    Direction, ExpandedDocument, Id, IriBuf, JsonLdProcessor, Object, Options, ProcessingMode,
    RemoteDocument, ValidId,
};
use rdf_types::generator::Blank;

const RDF_LANGUAGE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#language";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const I18N_NS: &str = "https://www.w3.org/ns/i18n#";

/// JSON-LD `@direction` 映射到 RDF 的模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonLdRdfDirection {
    /// 默认 RDF 1.2 模式：保留 `@language` + `@direction` 及 `i18n#<lang>_<dir>` 到
    /// `Literal { dir: Some(BaseDir::Ltr | BaseDir::Rtl), .. }`。
    #[default]
    NativeRdf12,
    /// JSON-LD 1.1 `rdfDirection` 未设/`null` 语义：忽略 `@direction`。
    Ignore,
    /// JSON-LD 1.1 `i18n-datatype`：编码为 `https://www.w3.org/ns/i18n#<lang_lc>_<dir>`（无语言则为 `#_<dir>`）。
    I18nDatatype,
    /// JSON-LD 1.1 `compound-literal`：生成空白节点并挂接 `rdf:value` / `rdf:direction` / `rdf:language`。
    CompoundLiteral,
}

/// JSON-LD 处理器版本模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonLdProcessingMode {
    JsonLd1_0,
    #[default]
    JsonLd1_1,
}

/// JSON-LD 解析选项（供测试套件及上层需要显式控制 `base`/`rdfDirection` 的调用方使用）。
#[derive(Debug, Clone, Default)]
pub struct JsonLdOptions {
    /// 文档源 IRI（未设 `base` 时作为文档初始基址）。
    pub document_url: Option<String>,
    /// 显式 `base` 选项（覆盖文档内 `@base`）。
    pub base: Option<String>,
    /// JSON-LD 处理模式（1.0 / 1.1）。
    pub processing_mode: JsonLdProcessingMode,
    /// `@direction` 转 RDF 策略（`JsonLdParser::parse` 默认使用 `NativeRdf12`）。
    pub rdf_direction: JsonLdRdfDirection,
    /// 是否允许空白节点作谓语（`produceGeneralizedRdf`）。
    pub produce_generalized_rdf: bool,
}

pub struct JsonLdParser;

impl JsonLdParser {
    /// 使用显式选项解析 JSON-LD 文档（支持 W3C `base`/`processingMode`/`rdfDirection`）。
    pub fn parse_with_options(
        &self,
        reader: &[u8],
        opts: &JsonLdOptions,
    ) -> Result<Vec<Quad>, RdfError> {
        parse_jsonld_with_options(reader, opts)
    }
}

impl RdfParser for JsonLdParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse_with_base(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let opts = JsonLdOptions {
            document_url: base.map(str::to_string),
            ..Default::default()
        };
        let result = parse_jsonld_with_options(reader, &opts);
        Box::new(match result {
            Ok(quads) => quads.into_iter().map(Ok).collect::<Vec<_>>().into_iter(),
            Err(e) => vec![Err(e)].into_iter(),
        })
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::JsonLd
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}

/// 解析 JSON-LD 文档 → rena Quad 列表。
fn parse_jsonld_with_options(reader: &[u8], opts: &JsonLdOptions) -> Result<Vec<Quad>, RdfError> {
    let text = std::str::from_utf8(reader).map_err(|e| err0(format!("utf8: {e}")))?;
    let (value, _) =
        json_ld::syntax::Value::parse_str(text).map_err(|e| err0(format!("json: {e}")))?;
    let doc_url = match &opts.document_url {
        Some(u) => Some(
            IriBuf::new(u.clone())
                .map_err(|e| err0(format!("json-ld document_url invalid IRI: {e:?}")))?,
        ),
        None => None,
    };
    let input = RemoteDocument::new(doc_url, Some("application/ld+json".parse().unwrap()), value);
    let loader = json_ld::NoLoader;
    let generator = Blank::new();

    let mut jld_opts = Options::default();
    if let Some(b) = &opts.base {
        jld_opts.base = Some(
            IriBuf::new(b.clone())
                .map_err(|e| err0(format!("json-ld base option invalid IRI: {e:?}")))?,
        );
    }
    jld_opts.processing_mode = match opts.processing_mode {
        JsonLdProcessingMode::JsonLd1_0 => ProcessingMode::JsonLd1_0,
        JsonLdProcessingMode::JsonLd1_1 => ProcessingMode::JsonLd1_1,
    };
    jld_opts.produce_generalized_rdf = opts.produce_generalized_rdf;

    let mut rdf = block_on(input.to_rdf_using(generator, &loader, jld_opts))
        .map_err(|e| err0(format!("json-ld toRdf: {e}")))?;
    let session = super::next_bnode_session();

    if opts.rdf_direction == JsonLdRdfDirection::Ignore {
        return Ok(rdf.cloned_quads().map(|q| map_quad(q, session)).collect());
    }

    let doc = rdf.into_document();
    Ok(emit_expanded_quads(&doc, opts, session))
}

fn emit_expanded_quads(
    doc: &ExpandedDocument<IriBuf, json_ld::BlankIdBuf>,
    opts: &JsonLdOptions,
    session: u64,
) -> Vec<Quad> {
    let mut out = Vec::new();
    let mut local_gen: u64 = 0;

    for QuadRef(graph, subject, property, object) in doc.quads() {
        let g = match graph {
            Some(Id::Valid(id)) => Some(map_valid_id_graph(id, session)),
            Some(Id::Invalid(_)) => continue,
            None => None,
        };
        let Id::Valid(subj_id) = subject else {
            continue;
        };
        let s = map_valid_id(subj_id, session);
        let p = match property {
            PropertyRef::Type => NamedNode(RDF_TYPE.as_str().to_string()),
            PropertyRef::Ref(r) => {
                let Id::Valid(prop_id) = r else {
                    continue;
                };
                if !opts.produce_generalized_rdf && prop_id.is_blank() {
                    continue;
                }
                map_valid_id_pred(prop_id, session)
            }
        };
        if let Some(o) = convert_object_ref(
            &object,
            g.as_ref(),
            opts.rdf_direction,
            session,
            &mut local_gen,
            &mut out,
        ) {
            out.push(Quad { g, s, p, o });
        }
    }

    out
}

fn convert_object_ref(
    obj: &ObjectRef<'_, IriBuf, json_ld::BlankIdBuf>,
    graph: Option<&NamedNode>,
    rdf_direction: JsonLdRdfDirection,
    session: u64,
    local_gen: &mut u64,
    out: &mut Vec<Quad>,
) -> Option<Term> {
    match obj {
        ObjectRef::Ref(Id::Valid(id)) => Some(map_valid_id(id, session)),
        ObjectRef::Ref(Id::Invalid(_)) => None,
        ObjectRef::Node(node) => match node.id.as_ref()? {
            Id::Valid(id) => Some(map_valid_id(id, session)),
            Id::Invalid(_) => None,
        },
        ObjectRef::Object(indexed) => {
            convert_object(indexed, graph, rdf_direction, session, local_gen, out)
        }
    }
}

fn convert_object(
    obj: &Object<IriBuf, json_ld::BlankIdBuf>,
    graph: Option<&NamedNode>,
    rdf_direction: JsonLdRdfDirection,
    session: u64,
    local_gen: &mut u64,
    out: &mut Vec<Quad>,
) -> Option<Term> {
    match obj {
        Object::Node(node) => match node.id.as_ref()? {
            Id::Valid(id) => Some(map_valid_id(id, session)),
            Id::Invalid(_) => None,
        },
        Object::Value(val) => convert_value(val, graph, rdf_direction, session, local_gen, out),
        Object::List(list) => {
            let mut items = Vec::new();
            for item in list {
                if let Some(term) =
                    convert_object(item.inner(), graph, rdf_direction, session, local_gen, out)
                {
                    items.push(term);
                }
            }
            if items.is_empty() {
                return Some(Term::NamedNode(NamedNode(RDF_NIL.as_str().to_string())));
            }
            let cells: Vec<Term> = (0..items.len())
                .map(|_| fresh_bnode(session, local_gen))
                .collect();
            for (idx, item) in items.into_iter().enumerate() {
                let cur = cells[idx].clone();
                let rest = if idx + 1 < cells.len() {
                    cells[idx + 1].clone()
                } else {
                    Term::NamedNode(NamedNode(RDF_NIL.as_str().to_string()))
                };
                out.push(Quad {
                    g: graph.cloned(),
                    s: cur.clone(),
                    p: NamedNode(RDF_FIRST.as_str().to_string()),
                    o: item,
                });
                out.push(Quad {
                    g: graph.cloned(),
                    s: cur,
                    p: NamedNode(RDF_REST.as_str().to_string()),
                    o: rest,
                });
            }
            Some(cells[0].clone())
        }
    }
}

fn convert_value(
    val: &JldValue<IriBuf>,
    graph: Option<&NamedNode>,
    rdf_direction: JsonLdRdfDirection,
    session: u64,
    local_gen: &mut u64,
    out: &mut Vec<Quad>,
) -> Option<Term> {
    match val {
        JldValue::Json(json) => Some(Term::Literal(Literal {
            lexical: json.compact_print().to_string(),
            datatype: Some(NamedNode(RDF_JSON.as_str().to_string())),
            lang: None,
            dir: None,
        })),
        JldValue::LangString(ls) => {
            emit_lang_string(ls, graph, rdf_direction, session, local_gen, out)
        }
        JldValue::Literal(lit, ty) => {
            let ty_iri = ty.as_ref().map(|t| t.to_string());
            let (lexical, default_dt) = match lit {
                JldLiteral::Boolean(b) => (
                    if *b { "true" } else { "false" }.to_string(),
                    Some(XSD_BOOLEAN.to_string()),
                ),
                JldLiteral::Null => ("null".to_string(), None),
                JldLiteral::String(s) => (s.to_string(), None),
                JldLiteral::Number(n) => {
                    if n.is_i64() && ty_iri.as_deref() != Some(XSD_DOUBLE) {
                        (n.to_string(), Some(XSD_INTEGER.to_string()))
                    } else {
                        (
                            format_number_via_json_ld(n.as_str(), ty_iri.as_deref()),
                            Some(XSD_DOUBLE.to_string()),
                        )
                    }
                }
            };
            let effective_dt = ty_iri.map(NamedNode).or_else(|| default_dt.map(NamedNode));
            if rdf_direction == JsonLdRdfDirection::NativeRdf12 {
                if let Some(ref dt) = effective_dt {
                    if let Some((lang, dir)) = decode_i18n_datatype(&dt.0) {
                        return Some(Term::Literal(Literal {
                            lexical,
                            datatype: None,
                            lang: Some(lang),
                            dir: Some(dir),
                        }));
                    }
                }
            }
            Some(Term::Literal(Literal {
                lexical,
                datatype: crate::term::normalize_datatype(effective_dt),
                lang: None,
                dir: None,
            }))
        }
    }
}

fn emit_lang_string(
    ls: &json_ld::LangString,
    graph: Option<&NamedNode>,
    rdf_direction: JsonLdRdfDirection,
    session: u64,
    local_gen: &mut u64,
    out: &mut Vec<Quad>,
) -> Option<Term> {
    let (lexical, lang_opt, dir_opt) = ls.parts();
    let lang = match lang_opt {
        Some(l) => match l.as_well_formed() {
            Some(well) => Some(well.to_string()),
            None => return None,
        },
        None => None,
    };
    let dir = dir_opt.map(|d| match d {
        Direction::Ltr => BaseDir::Ltr,
        Direction::Rtl => BaseDir::Rtl,
    });

    match (rdf_direction, dir) {
        (JsonLdRdfDirection::Ignore, _) | (_, None) => Some(Term::Literal(Literal {
            lexical: lexical.to_string(),
            datatype: None,
            lang,
            dir: None,
        })),
        (JsonLdRdfDirection::NativeRdf12, Some(d)) => match lang {
            Some(tag) => Some(Term::Literal(Literal {
                lexical: lexical.to_string(),
                datatype: None,
                lang: Some(tag),
                dir: Some(d),
            })),
            None => Some(Term::Literal(Literal {
                lexical: lexical.to_string(),
                datatype: Some(NamedNode(format!("{I18N_NS}_{}", d.as_str()))),
                lang: None,
                dir: None,
            })),
        },
        (JsonLdRdfDirection::I18nDatatype, Some(d)) => {
            let dt = match lang {
                Some(tag) => format!("{I18N_NS}{}_{}", tag.to_ascii_lowercase(), d.as_str()),
                None => format!("{I18N_NS}_{}", d.as_str()),
            };
            Some(Term::Literal(Literal {
                lexical: lexical.to_string(),
                datatype: Some(NamedNode(dt)),
                lang: None,
                dir: None,
            }))
        }
        (JsonLdRdfDirection::CompoundLiteral, Some(d)) => {
            let bnode = fresh_bnode(session, local_gen);
            out.push(Quad {
                g: graph.cloned(),
                s: bnode.clone(),
                p: NamedNode(RDF_VALUE.as_str().to_string()),
                o: Term::Literal(Literal {
                    lexical: lexical.to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            });
            out.push(Quad {
                g: graph.cloned(),
                s: bnode.clone(),
                p: NamedNode(RDF_DIRECTION.as_str().to_string()),
                o: Term::Literal(Literal {
                    lexical: d.as_str().to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            });
            if let Some(tag) = lang {
                out.push(Quad {
                    g: graph.cloned(),
                    s: bnode.clone(),
                    p: NamedNode(RDF_LANGUAGE.to_string()),
                    o: Term::Literal(Literal {
                        lexical: tag.to_ascii_lowercase(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                });
            }
            Some(bnode)
        }
    }
}

fn decode_i18n_datatype(iri: &str) -> Option<(String, BaseDir)> {
    let frag = iri.strip_prefix(I18N_NS)?;
    let (lang, dir_str) = frag.rsplit_once('_')?;
    if lang.is_empty()
        || lang.split('-').any(|seg| {
            seg.is_empty() || seg.len() > 8 || !seg.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        return None;
    }
    let dir = match dir_str {
        "ltr" => BaseDir::Ltr,
        "rtl" => BaseDir::Rtl,
        _ => return None,
    };
    Some((lang.to_string(), dir))
}

fn format_number_via_json_ld(raw_num: &str, ty: Option<&str>) -> String {
    let doc_json = match ty {
        Some(t) => serde_json::json!({
            "@id": "http://example.invalid/s",
            "http://example.invalid/p": { "@value": serde_json::from_str::<serde_json::Value>(raw_num).unwrap_or(serde_json::Value::String(raw_num.to_string())), "@type": t }
        }),
        None => serde_json::json!({
            "@id": "http://example.invalid/s",
            "http://example.invalid/p": serde_json::from_str::<serde_json::Value>(raw_num).unwrap_or(serde_json::Value::String(raw_num.to_string()))
        }),
    };
    if let Ok((val, _)) = json_ld::syntax::Value::parse_str(&doc_json.to_string()) {
        let remote = RemoteDocument::new(None, Some("application/ld+json".parse().unwrap()), val);
        let mut gen = Blank::new();
        if let Ok(mut rdf) = block_on(remote.to_rdf(&mut gen, &json_ld::NoLoader)) {
            if let Some(rdf_types::Quad(_, _, rdf_types::Term::Literal(l), _)) =
                rdf.cloned_quads().next()
            {
                return l.into_parts().0;
            }
        }
    }
    raw_num.to_string()
}

fn fresh_bnode(session: u64, counter: &mut u64) -> Term {
    *counter += 1;
    Term::BlankNode(super::scope_bnode_label(session, &format!("jld_{counter}")))
}

fn map_valid_id(id: &ValidId<IriBuf, json_ld::BlankIdBuf>, session: u64) -> Term {
    match id {
        ValidId::Iri(i) => Term::NamedNode(NamedNode(i.to_string())),
        ValidId::Blank(b) => Term::BlankNode(super::scope_bnode_label(session, b.as_ref())),
    }
}

fn map_valid_id_graph(id: &ValidId<IriBuf, json_ld::BlankIdBuf>, session: u64) -> NamedNode {
    match id {
        ValidId::Iri(i) => NamedNode(i.to_string()),
        ValidId::Blank(b) => NamedNode(super::scope_bnode_label(session, b.as_ref())),
    }
}

fn map_valid_id_pred(id: &ValidId<IriBuf, json_ld::BlankIdBuf>, session: u64) -> NamedNode {
    match id {
        ValidId::Iri(i) => NamedNode(i.to_string()),
        ValidId::Blank(b) => NamedNode(super::scope_bnode_label(session, b.as_ref())),
    }
}

/// json-ld/rdf-types quad → rena Quad。
fn map_quad(
    q: json_ld::rdf::Quad<IriBuf, rdf_types::BlankIdBuf, rdf_types::Literal>,
    session: u64,
) -> Quad {
    let rdf_types::Quad(s, p, o, g) = q;
    Quad {
        g: g.map(|id| map_id_to_named_or_bnode(id, session)),
        s: map_id(s, session),
        p: map_id_to_named(p),
        o: map_object(o, session),
    }
}

fn map_id(id: rdf_types::Id<IriBuf, rdf_types::BlankIdBuf>, session: u64) -> Term {
    match id {
        rdf_types::Id::Iri(i) => Term::NamedNode(NamedNode(i.to_string())),
        rdf_types::Id::Blank(b) => Term::BlankNode(super::scope_bnode_label(session, b.as_ref())),
    }
}

fn map_id_to_named_or_bnode(
    id: rdf_types::Id<IriBuf, rdf_types::BlankIdBuf>,
    session: u64,
) -> NamedNode {
    match id {
        rdf_types::Id::Iri(i) => NamedNode(i.to_string()),
        rdf_types::Id::Blank(b) => NamedNode(super::scope_bnode_label(session, b.as_ref())),
    }
}

fn map_id_to_named(id: rdf_types::Id<IriBuf, rdf_types::BlankIdBuf>) -> NamedNode {
    match id {
        rdf_types::Id::Iri(i) => NamedNode(i.to_string()),
        rdf_types::Id::Blank(b) => NamedNode(b.to_string()),
    }
}

fn map_object(o: rdf_types::Object, session: u64) -> Term {
    match o {
        rdf_types::Term::Id(id) => map_id(id, session),
        rdf_types::Term::Literal(l) => {
            let (value, type_) = l.into_parts();
            let (datatype, lang) = match type_ {
                rdf_types::LiteralType::Any(iri) => (Some(NamedNode(iri.to_string())), None),
                rdf_types::LiteralType::LangString(tag) => (None, Some(tag.to_string())),
            };
            Term::Literal(Literal {
                lexical: value,
                datatype: crate::term::normalize_datatype(datatype),
                lang,
                dir: None,
            })
        }
    }
}

fn err0(kind: impl Into<String>) -> RdfError {
    RdfError::Parse {
        line: 0,
        col: 0,
        kind: kind.into(),
    }
}

/// noop-waker block_on（决策 D1③：不引 futures/tokio 进 rena-rdf）。
fn block_on<F: std::future::Future>(mut fut: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn no_op(_: *const ()) {}
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
    let waker: Waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => std::hint::spin_loop(),
        }
    }
}
