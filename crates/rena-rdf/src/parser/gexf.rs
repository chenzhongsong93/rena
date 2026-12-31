//! GEXF 1.2（XML）→ RDF 映射装载器（批 CE / ADR-CE1 P3 #10）
//!
//! 映射表（与 GraphML 同族；词汇命名空间 `http://rena.dev/ns/gexf#`）：
//! - node → 资源：id 为绝对 IRI 则 NamedNode(id)，否则 bnode（会话域化）；
//!   恒挂 `gexf:node` 类型 + `gexf:id` 字面量；`label` 属性 → `rdfs:label`
//! - edge → 结构三元组 (source, `gexf:connects`, target)；`id`/`label`/`type`/
//!   `weight`（xsd:double）边属性 + attvalues **走 RDF-star 注解**
//!   （`<<s p o>> pred "v"`——批 Q1 triple term 通路展示位）
//! - `<attributes class="node|edge"><attribute id title type>` 声明解析；
//!   属性谓语 = `gexf:{title}`（无 title 退回 `attr_{id}`；非 IRI 字符 `_` 化）；
//!   type 映射 xsd（integer/long→xsd:integer、float/double→xsd:double、
//!   boolean→xsd:boolean、string/其他→plain）；`<default>` 缺省时补值
//! - `<attvalues><attvalue for="aid" value="v"/>` → typed 字面量三元组
//!   （node 位挂自身，edge 位挂注解主体）
//!
//! fail-closed：mode="dynamic" / `<spell>` / node·edge 的 `start`/`end`
//! 时段属性（v1 裁明——动态面不在导入范围，理由登记批 CE 报告）；
//! XML 不闭合/标签错配；edge 缺 source/target 或引用未声明 node；
//! attvalue 引用未声明 attribute；gexf 根缺失。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};
use crate::triple_term::TripleTerm;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub struct GexfParser;

/// 词汇命名空间
const GEXF: &str = "http://rena.dev/ns/gexf#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

impl RdfParser for GexfParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        match parse_doc(&text) {
            Ok(quads) => Box::new(quads.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::Gexf
    }
}

fn err0(kind: impl Into<String>) -> RdfError {
    RdfError::Parse {
        line: 0,
        col: 0,
        kind: kind.into(),
    }
}

/// attribute 声明（按 class 域分桶）
#[derive(Debug, Default, Clone)]
struct AttrDecl {
    class: String,
    title: Option<String>,
    typ: Option<String>,
    default: Option<String>,
}

fn xsd_for(typ: Option<&str>) -> Option<String> {
    match typ {
        Some("integer") | Some("long") => Some(format!("{XSD}integer")),
        Some("float") | Some("double") => Some(format!("{XSD}double")),
        Some("boolean") => Some(format!("{XSD}boolean")),
        _ => None,
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '~') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn attr_predicate(decl: Option<&AttrDecl>, attr_id: &str) -> String {
    let name = decl
        .and_then(|d| d.title.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| format!("attr_{attr_id}"));
    format!("{GEXF}{}", sanitize(&name))
}

fn typed_literal(value: &str, typ: Option<&str>) -> Term {
    let (lexical, dt) = match typ {
        Some("boolean") => (
            match value.trim() {
                "true" | "1" => "true".to_string(),
                _ => "false".to_string(),
            },
            Some(format!("{XSD}boolean")),
        ),
        other => (value.to_string(), xsd_for(other)),
    };
    let mut l = Literal {
        lexical,
        datatype: dt.map(NamedNode::new),
        lang: None,
        dir: None,
    };
    l.canonicalize();
    Term::Literal(l)
}

fn id_to_term(id: &str, session: u64, kind: &str) -> Term {
    if super::turtle::is_absolute_iri(id) {
        Term::NamedNode(NamedNode::new(id))
    } else {
        Term::BlankNode(super::scope_bnode_label(session, &format!("{kind}-{id}")))
    }
}

/// attvalue 键 → 值
type Attrs = BTreeMap<String, String>;

/// 边记录（id / source / target / label / weight / kind / 属性集）
type EdgeRec = (
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Attrs,
);

enum Frame {
    Gexf,
    Graph,
    Attributes {
        class: String,
    },
    Attribute {
        id: String,
    },
    Nodes,
    Node {
        id: String,
        label: Option<String>,
        data: Attrs,
    },
    Edges,
    Edge {
        id: Option<String>,
        src: String,
        dst: String,
        label: Option<String>,
        typ: Option<String>,
        weight: Option<String>,
        data: Attrs,
    },
    Attvalues,
    Default {
        text: String,
    },
}

fn parse_doc(text: &str) -> Result<Vec<Quad>, RdfError> {
    let session = super::next_bnode_session();
    let mut rdr = Reader::from_str(text);

    let mut decls: HashMap<String, AttrDecl> = HashMap::new();
    let mut nodes: HashMap<String, (Term, Option<String>, Attrs)> = HashMap::new();
    let mut edges: Vec<EdgeRec> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut ignore_depth: usize = 0;

    fn local_name(raw: &str) -> String {
        raw.rsplit(':').next().unwrap_or(raw).to_string()
    }

    fn read_attrs(e: &quick_xml::events::BytesStart) -> Result<HashMap<String, String>, RdfError> {
        let mut attrs = HashMap::new();
        for a in e.attributes() {
            let a = a.map_err(|e| err0(format!("GEXF attr: {e}")))?;
            let k = a.key.as_ref().to_string();
            let v = a
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| err0(format!("GEXF attr unescape: {e}")))?
                .into_owned();
            attrs.insert(k, v);
        }
        Ok(attrs)
    }

    /// 动态面 fail-closed（v1 裁明）
    fn reject_dynamic(what: &str) -> RdfError {
        err0(format!(
            "GEXF 动态面 {what}：v1 裁明 fail-closed（时段属性不支持导入）"
        ))
    }

    loop {
        let ev = rdr
            .read_event()
            .map_err(|e| err0(format!("GEXF XML 事件错误: {e}")))?;
        let self_closed = matches!(ev, Event::Empty(_));
        match ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                let local = local_name(e.name().as_ref());
                if ignore_depth > 0 {
                    if !self_closed {
                        ignore_depth += 1;
                    }
                    continue;
                }
                let on_open = match local.as_str() {
                    "gexf" => {
                        if !stack.is_empty() {
                            return Err(err0("GEXF <gexf> 非根元素"));
                        }
                        Frame::Gexf
                    }
                    "graph" => {
                        let attrs = read_attrs(&e)?;
                        if attrs.get("mode").map(String::as_str) == Some("dynamic") {
                            return Err(reject_dynamic("mode=\"dynamic\""));
                        }
                        Frame::Graph
                    }
                    "attributes" => {
                        let attrs = read_attrs(&e)?;
                        Frame::Attributes {
                            class: attrs
                                .get("class")
                                .cloned()
                                .unwrap_or_else(|| "node".to_string()),
                        }
                    }
                    "attribute" => {
                        let attrs = read_attrs(&e)?;
                        let Some(id) = attrs.get("id") else {
                            return Err(err0("GEXF <attribute> 缺 id"));
                        };
                        let class = match stack.last() {
                            Some(Frame::Attributes { class }) => class.clone(),
                            _ => return Err(err0("GEXF <attribute> 须在 <attributes> 内")),
                        };
                        decls.insert(
                            id.clone(),
                            AttrDecl {
                                class,
                                title: attrs.get("title").cloned(),
                                typ: attrs.get("type").cloned(),
                                default: None,
                            },
                        );
                        Frame::Attribute { id: id.clone() }
                    }
                    "nodes" => Frame::Nodes,
                    "node" => {
                        let attrs = read_attrs(&e)?;
                        let Some(id) = attrs.get("id") else {
                            return Err(err0("GEXF <node> 缺 id"));
                        };
                        if attrs.contains_key("start") || attrs.contains_key("end") {
                            return Err(reject_dynamic("node start/end"));
                        }
                        Frame::Node {
                            id: id.clone(),
                            label: attrs.get("label").cloned(),
                            data: Attrs::new(),
                        }
                    }
                    "edges" => Frame::Edges,
                    "edge" => {
                        let attrs = read_attrs(&e)?;
                        let (Some(src), Some(dst)) = (attrs.get("source"), attrs.get("target"))
                        else {
                            return Err(err0("GEXF <edge> 缺 source/target"));
                        };
                        if attrs.contains_key("start") || attrs.contains_key("end") {
                            return Err(reject_dynamic("edge start/end"));
                        }
                        Frame::Edge {
                            id: attrs.get("id").cloned(),
                            src: src.clone(),
                            dst: dst.clone(),
                            label: attrs.get("label").cloned(),
                            typ: attrs.get("type").cloned(),
                            weight: attrs.get("weight").cloned(),
                            data: Attrs::new(),
                        }
                    }
                    "attvalues" => {
                        if !matches!(stack.last(), Some(Frame::Node { .. } | Frame::Edge { .. })) {
                            return Err(err0("GEXF <attvalues> 须在 node/edge 内"));
                        }
                        Frame::Attvalues
                    }
                    "attvalue" => {
                        let attrs = read_attrs(&e)?;
                        let (Some(for_id), Some(value)) = (attrs.get("for"), attrs.get("value"))
                        else {
                            return Err(err0("GEXF <attvalue> 缺 for/value"));
                        };
                        if !decls.contains_key(for_id) {
                            return Err(err0(format!(
                                "GEXF attvalue 引用未声明 attribute {for_id:?}（fail-closed）"
                            )));
                        }
                        // 宿主 = 最近的 Node/Edge 帧（顶层可为 Attvalues 容器）
                        let host = stack.iter_mut().rev().find_map(|f| match f {
                            Frame::Node { data, .. } | Frame::Edge { data, .. } => Some(data),
                            _ => None,
                        });
                        match host {
                            Some(data) => {
                                data.insert(for_id.clone(), value.clone());
                            }
                            None => return Err(err0("GEXF <attvalue> 宿主缺失")),
                        }
                        if self_closed {
                            continue;
                        }
                        // 非自闭合容错：压一个忽略帧等 End 平衡
                        Frame::Attvalues // 复用帧型作平衡占位（语义见下 End 臂）
                    }
                    "default" => {
                        if !matches!(stack.last(), Some(Frame::Attribute { .. })) {
                            return Err(err0("GEXF <default> 须在 <attribute> 内"));
                        }
                        Frame::Default {
                            text: String::new(),
                        }
                    }
                    "spell" => return Err(reject_dynamic("<spell>")),
                    // spells 容器同为动态面（子元素 spell 必现）
                    "spells" => return Err(reject_dynamic("<spells>")),
                    // 未知元素整棵子树忽略
                    _ => {
                        if !self_closed {
                            ignore_depth = 1;
                        }
                        continue;
                    }
                };
                if self_closed {
                    close_frame(
                        on_open, &mut stack, &mut decls, &mut nodes, &mut edges, session,
                    )?;
                } else {
                    stack.push(on_open);
                }
            }
            Event::End(e) => {
                if ignore_depth > 0 {
                    ignore_depth -= 1;
                    continue;
                }
                let local = local_name(e.name().as_ref());
                let Some(frame) = stack.pop() else {
                    return Err(err0(format!("GEXF </{local}> 无匹配开标签")));
                };
                let expect = match &frame {
                    Frame::Gexf => "gexf",
                    Frame::Graph => "graph",
                    Frame::Attributes { .. } => "attributes",
                    Frame::Attribute { .. } => "attribute",
                    Frame::Nodes => "nodes",
                    Frame::Node { .. } => "node",
                    Frame::Edges => "edges",
                    Frame::Edge { .. } => "edge",
                    Frame::Attvalues => "attvalues",
                    Frame::Default { .. } => "default",
                };
                // 非自闭合 attvalue 的平衡占位帧型与标签不同名——特判放行
                if local != expect && !(local == "attvalue" && expect == "attvalues") {
                    return Err(err0(format!("GEXF 标签错配：开 <{expect}> 闭 </{local}>")));
                }
                close_frame(
                    frame, &mut stack, &mut decls, &mut nodes, &mut edges, session,
                )?;
            }
            Event::Text(t) => {
                if ignore_depth > 0 {
                    continue;
                }
                let text = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                if let Some(Frame::Default { text: buf }) = stack.last_mut() {
                    buf.push_str(&text);
                }
            }
            Event::GeneralRef(r) => {
                if ignore_depth > 0 {
                    continue;
                }
                if let Some(Frame::Default { text: buf }) = stack.last_mut() {
                    let resolved = super::resolve_xml_general_ref(&r)
                        .map_err(|e| err0(format!("GEXF text entity: {e}")))?;
                    buf.push_str(&resolved);
                }
            }
            Event::CData(t) => {
                if ignore_depth > 0 {
                    continue;
                }
                if let Some(Frame::Default { text: buf }) = stack.last_mut() {
                    buf.push_str(t.as_ref());
                }
            }
            _ => {}
        }
    }
    if ignore_depth != 0 || !stack.is_empty() {
        return Err(err0("GEXF 文档未闭合"));
    }

    // ---- 收尾产出 ----
    let mut out: Vec<Quad> = Vec::new();
    for (id, (term, label, data)) in &nodes {
        out.push(Quad::triple(
            term.clone(),
            NamedNode::new(RDF_TYPE),
            Term::NamedNode(NamedNode::new(format!("{GEXF}node"))),
        ));
        out.push(Quad::triple(
            term.clone(),
            NamedNode::new(format!("{GEXF}id")),
            typed_literal(id, Some("string")),
        ));
        if let Some(l) = label {
            out.push(Quad::triple(
                term.clone(),
                NamedNode::new(RDFS_LABEL),
                typed_literal(l, Some("string")),
            ));
        }
        for (attr_id, value) in apply_defaults(data, &decls, "node") {
            let decl = decls.get(&attr_id);
            out.push(Quad::triple(
                term.clone(),
                NamedNode::new(attr_predicate(decl, &attr_id)),
                typed_literal(&value, decl.and_then(|d| d.typ.as_deref())),
            ));
        }
    }
    for (edge_id, src, dst, label, typ, weight, data) in edges {
        let s = nodes
            .get(&src)
            .ok_or_else(|| err0(format!("GEXF edge 引用未声明 node {src:?}")))?
            .0
            .clone();
        let o = nodes
            .get(&dst)
            .ok_or_else(|| err0(format!("GEXF edge 引用未声明 node {dst:?}")))?
            .0
            .clone();
        let p = NamedNode::new(format!("{GEXF}connects"));
        out.push(Quad::triple(s.clone(), p.clone(), o.clone()));
        let ann_subject =
            || Term::Triple(Arc::new(TripleTerm::new(s.clone(), p.clone(), o.clone())));
        if let Some(eid) = edge_id {
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(format!("{GEXF}id")),
                typed_literal(&eid, Some("string")),
            ));
        }
        if let Some(l) = label {
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(RDFS_LABEL),
                typed_literal(&l, Some("string")),
            ));
        }
        if let Some(t) = typ {
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(format!("{GEXF}type")),
                typed_literal(&t, Some("string")),
            ));
        }
        if let Some(w) = weight {
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(format!("{GEXF}weight")),
                typed_literal(&w, Some("double")),
            ));
        }
        for (attr_id, value) in apply_defaults(&data, &decls, "edge") {
            let decl = decls.get(&attr_id);
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(attr_predicate(decl, &attr_id)),
                typed_literal(&value, decl.and_then(|d| d.typ.as_deref())),
            ));
        }
    }
    Ok(out)
}

fn close_frame(
    frame: Frame,
    stack: &mut [Frame],
    decls: &mut HashMap<String, AttrDecl>,
    nodes: &mut HashMap<String, (Term, Option<String>, Attrs)>,
    edges: &mut Vec<EdgeRec>,
    session: u64,
) -> Result<(), RdfError> {
    match frame {
        Frame::Gexf
        | Frame::Graph
        | Frame::Attributes { .. }
        | Frame::Nodes
        | Frame::Edges
        | Frame::Attvalues => {}
        Frame::Attribute { id, .. } => {
            let _ = id;
        }
        Frame::Node { id, label, data } => {
            if nodes.contains_key(&id) {
                return Err(err0(format!("GEXF node id {id:?} 重复")));
            }
            let term = id_to_term(&id, session, "n");
            nodes.insert(id, (term, label, data));
        }
        Frame::Edge {
            id,
            src,
            dst,
            label,
            typ,
            weight,
            data,
        } => {
            edges.push((id, src, dst, label, typ, weight, data));
        }
        Frame::Default { text } => match stack.last_mut() {
            Some(Frame::Attribute { id, .. }) => {
                if let Some(decl) = decls.get_mut(id) {
                    decl.default = Some(text.trim().to_string());
                }
            }
            _ => return Err(err0("GEXF <default> 宿主缺失")),
        },
    }
    Ok(())
}

/// default 适用：宿主缺失的 attribute（class 匹配 node/edge）补默认值。
fn apply_defaults(data: &Attrs, decls: &HashMap<String, AttrDecl>, class: &str) -> Attrs {
    let mut out = data.clone();
    for (id, decl) in decls {
        if decl.default.is_some() && decl.class == class && !out.contains_key(id) {
            out.insert(id.clone(), decl.default.clone().unwrap_or_default());
        }
    }
    out
}
