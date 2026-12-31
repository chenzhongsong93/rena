//! GraphML（XML）→ RDF 映射装载器（批 CE / ADR-CE1 P3 #10）
//!
//! 映射表（裁决留档见批 CE 报告；词汇命名空间 `http://rena.dev/ns/graphml#`）：
//! - node → 资源：id 为绝对 IRI 则 NamedNode(id)，否则 bnode（会话域化，批 T
//!   ADR-T5）；恒挂 `graphml:node` 类型 + `graphml:id` 字面量
//! - edge → 结构三元组 (source, P, target)：P = **指定 key 映射**——存在
//!   `for="edge"`（或 `all`）且 `attr.name="predicate"` 的 key 且本 edge 带其
//!   `<data>` 时，值绝对 IRI 直用、否则拼 `graphml:edge/{值}`（该 data 消费
//!   不再注解）；否则 `graphml:connects` 缺省
//! - node/edge `<data key="k">v</data>` → 字面量三元组：node 位挂 node 自身；
//!   **edge 位走 RDF-star 注解**（`<<s p o>> attrPred "v"`——批 Q1 triple term
//!   通路展示位）；edge 有 `id` 属性时追加 `<<s p o>> graphml:id "e1"`
//! - key 声明（`<key id for attr.name attr.type>` + 可选 `<default>`）解析；
//!   attr.predicate IRI = `graphml:{attr.name}`（无 attr.name 退回 `key_{id}`；
//!   非 IRI 字符 `_` 化）；typed data 按 attr.type 产 xsd 字面量
//!   （int/long→xsd:integer、float/double→xsd:double、boolean 规范化→
//!   xsd:boolean、string/未声明→plain）；**default 适用**：宿主缺该 key 的
//!   data 时补默认值（GraphML 规范语义）
//! - node 嵌套 `<graph>`：子图节点展平并入（结构不建模，v1 裁明留档）；
//!   扩展元素（yFiles 等）整棵子树忽略；graph 级 `<data>` 忽略（v1 裁明）
//!
//! fail-closed：XML 不闭合/标签错配、edge 缺 source/target 或引用未声明
//! node、node id 重复、data 引用未声明 key、graphml 根缺失。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};
use crate::triple_term::TripleTerm;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub struct GraphMlParser;

/// 词汇命名空间
const GML: &str = "http://rena.dev/ns/graphml#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
/// 指定谓语映射 key 的 attr.name（裁决：见模块头）
const PREDICATE_KEY_NAME: &str = "predicate";

impl RdfParser for GraphMlParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        match parse_doc(&text) {
            Ok(quads) => Box::new(quads.into_iter().map(Ok)),
            // 文档级错误产出单个错误 Item（rdfxml 同型先例）
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::GraphMl
    }
}

fn err0(kind: impl Into<String>) -> RdfError {
    RdfError::Parse {
        line: 0,
        col: 0,
        kind: kind.into(),
    }
}

/// key 声明
#[derive(Debug, Default, Clone)]
struct KeyDecl {
    /// for 域（node/edge/graph/all；缺省 all）
    domain: String,
    attr_name: Option<String>,
    attr_type: Option<String>,
    default: Option<String>,
}

/// attr.type → xsd datatype IRI（None = plain）
fn xsd_for(attr_type: Option<&str>) -> Option<String> {
    match attr_type {
        Some("int") | Some("long") => Some(format!("{XSD}integer")),
        Some("float") | Some("double") => Some(format!("{XSD}double")),
        Some("boolean") => Some(format!("{XSD}boolean")),
        _ => None,
    }
}

/// 名称 → IRI 安全段（非 [A-Za-z0-9._-~] 字符 `_` 化）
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

/// key → 属性谓语 IRI
fn attr_predicate(decl: Option<&KeyDecl>, key_id: &str) -> String {
    let name = decl
        .and_then(|d| d.attr_name.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| format!("key_{key_id}"));
    format!("{GML}{}", sanitize(&name))
}

/// typed 字面量产出（boolean 词法规范化 true/false；其余原样词法）
fn typed_literal(value: &str, attr_type: Option<&str>) -> Term {
    let (lexical, dt) = match attr_type {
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

/// node/edge id → 资源项（绝对 IRI 直用，否则 bnode 会话域化）
fn id_to_term(id: &str, session: u64, kind: &str) -> Term {
    if super::turtle::is_absolute_iri(id) {
        Term::NamedNode(NamedNode::new(id))
    } else {
        Term::BlankNode(super::scope_bnode_label(session, &format!("{kind}-{id}")))
    }
}

/// 元素栈帧
enum Frame {
    Graphml,
    Graph,
    Node {
        id: String,
        data: Attrs,
    },
    Edge {
        id: Option<String>,
        src: String,
        dst: String,
        data: Attrs,
    },
    Key {
        id: String,
    },
    Data {
        key_id: String,
        text: String,
    },
    Default {
        text: String,
    },
}

/// data 键 → 词法值
type Attrs = BTreeMap<String, String>;

fn parse_doc(text: &str) -> Result<Vec<Quad>, RdfError> {
    let session = super::next_bnode_session();
    let mut rdr = Reader::from_str(text);

    let mut keys: HashMap<String, KeyDecl> = HashMap::new();
    let mut nodes: HashMap<String, (Term, Attrs)> = HashMap::new();
    let mut edges: Vec<(Option<String>, String, String, Attrs)> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    // 未知元素子树忽略深度
    let mut ignore_depth: usize = 0;
    // 根元素出现标记（fail-closed：graphml 根缺失）
    let mut saw_root = false;

    /// 元素本地名（剥命名空间前缀）
    fn local_name(raw: &str) -> String {
        raw.rsplit(':').next().unwrap_or(raw).to_string()
    }

    fn read_attrs(e: &quick_xml::events::BytesStart) -> Result<HashMap<String, String>, RdfError> {
        let mut attrs = HashMap::new();
        for a in e.attributes() {
            let a = a.map_err(|e| err0(format!("GraphML attr: {e}")))?;
            let k = a.key.as_ref().to_string();
            let v = a
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| err0(format!("GraphML attr unescape: {e}")))?
                .into_owned();
            attrs.insert(k, v);
        }
        Ok(attrs)
    }

    loop {
        let ev = rdr
            .read_event()
            .map_err(|e| err0(format!("GraphML XML 事件错误: {e}")))?;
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
                    "graphml" => {
                        if !stack.is_empty() || saw_root {
                            return Err(err0("GraphML <graphml> 非根元素或重复"));
                        }
                        saw_root = true;
                        Frame::Graphml
                    }
                    "graph" => Frame::Graph,
                    "node" => {
                        let attrs = read_attrs(&e)?;
                        let Some(id) = attrs.get("id") else {
                            return Err(err0("GraphML <node> 缺 id"));
                        };
                        Frame::Node {
                            id: id.clone(),
                            data: Attrs::new(),
                        }
                    }
                    "edge" => {
                        let attrs = read_attrs(&e)?;
                        let (Some(src), Some(dst)) = (attrs.get("source"), attrs.get("target"))
                        else {
                            return Err(err0("GraphML <edge> 缺 source/target"));
                        };
                        Frame::Edge {
                            id: attrs.get("id").cloned(),
                            src: src.clone(),
                            dst: dst.clone(),
                            data: Attrs::new(),
                        }
                    }
                    "key" => {
                        let attrs = read_attrs(&e)?;
                        let Some(id) = attrs.get("id") else {
                            return Err(err0("GraphML <key> 缺 id"));
                        };
                        keys.insert(
                            id.clone(),
                            KeyDecl {
                                domain: attrs
                                    .get("for")
                                    .cloned()
                                    .unwrap_or_else(|| "all".to_string()),
                                attr_name: attrs.get("attr.name").cloned(),
                                attr_type: attrs.get("attr.type").cloned(),
                                default: None,
                            },
                        );
                        Frame::Key { id: id.clone() }
                    }
                    "data" => {
                        let attrs = read_attrs(&e)?;
                        let Some(key_id) = attrs.get("key") else {
                            return Err(err0("GraphML <data> 缺 key"));
                        };
                        if !matches!(stack.last(), Some(Frame::Node { .. } | Frame::Edge { .. })) {
                            // graph 级 data：忽略（v1 裁明）——仍以空帧保持栈平衡
                            if !self_closed {
                                ignore_depth = 1;
                            }
                            continue;
                        }
                        Frame::Data {
                            key_id: key_id.clone(),
                            text: String::new(),
                        }
                    }
                    "default" => {
                        if !matches!(stack.last(), Some(Frame::Key { .. })) {
                            return Err(err0("GraphML <default> 须在 <key> 内"));
                        }
                        Frame::Default {
                            text: String::new(),
                        }
                    }
                    // 未知元素（yFiles 扩展等）：整棵子树忽略
                    _ => {
                        if !self_closed {
                            ignore_depth = 1;
                        }
                        continue;
                    }
                };
                if self_closed {
                    // 自闭合：立即按 End 语义收尾
                    close_frame(
                        on_open, &mut stack, &mut keys, &mut nodes, &mut edges, session,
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
                    return Err(err0(format!("GraphML </{local}> 无匹配开标签")));
                };
                let expect = match &frame {
                    Frame::Graphml => "graphml",
                    Frame::Graph => "graph",
                    Frame::Node { .. } => "node",
                    Frame::Edge { .. } => "edge",
                    Frame::Key { .. } => "key",
                    Frame::Data { .. } => "data",
                    Frame::Default { .. } => "default",
                };
                if local != expect {
                    return Err(err0(format!(
                        "GraphML 标签错配：开 <{expect}> 闭 </{local}>"
                    )));
                }
                close_frame(
                    frame, &mut stack, &mut keys, &mut nodes, &mut edges, session,
                )?;
            }
            Event::Text(t) => {
                if ignore_depth > 0 {
                    continue;
                }
                let text = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                match stack.last_mut() {
                    Some(Frame::Data { text: buf, .. }) | Some(Frame::Default { text: buf }) => {
                        buf.push_str(&text);
                    }
                    _ => {}
                }
            }
            Event::GeneralRef(r) => {
                if ignore_depth > 0 {
                    continue;
                }
                if matches!(
                    stack.last(),
                    Some(Frame::Data { .. } | Frame::Default { .. })
                ) {
                    let resolved = super::resolve_xml_general_ref(&r)
                        .map_err(|e| err0(format!("GraphML text entity: {e}")))?;
                    match stack.last_mut() {
                        Some(Frame::Data { text: buf, .. })
                        | Some(Frame::Default { text: buf }) => {
                            buf.push_str(&resolved);
                        }
                        _ => {}
                    }
                }
            }
            Event::CData(t) => {
                if ignore_depth > 0 {
                    continue;
                }
                match stack.last_mut() {
                    Some(Frame::Data { text: buf, .. }) | Some(Frame::Default { text: buf }) => {
                        buf.push_str(t.as_ref());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if ignore_depth != 0 || !stack.is_empty() {
        return Err(err0("GraphML 文档未闭合"));
    }
    if !saw_root {
        return Err(err0("GraphML 根元素 <graphml> 缺失"));
    }

    // ---- 收尾产出 ----
    let mut out: Vec<Quad> = Vec::new();
    // node：类型 + id + data（default 补齐）
    for (id, (term, data)) in &nodes {
        out.push(Quad::triple(
            term.clone(),
            NamedNode::new(RDF_TYPE),
            Term::NamedNode(NamedNode::new(format!("{GML}node"))),
        ));
        out.push(Quad::triple(
            term.clone(),
            NamedNode::new(format!("{GML}id")),
            typed_literal(id, Some("string")),
        ));
        for (key_id, value) in apply_defaults(data, &keys, "node") {
            let Some(decl) = keys.get(&key_id) else {
                return Err(err0(format!(
                    "GraphML data 引用未声明 key {key_id:?}（fail-closed）"
                )));
            };
            let pred = attr_predicate(Some(decl), &key_id);
            out.push(Quad::triple(
                term.clone(),
                NamedNode::new(pred),
                typed_literal(&value, decl.attr_type.as_deref()),
            ));
        }
    }
    // 指定谓语映射 key（attr.name == "predicate" 且 for edge/all）
    let predicate_key = keys.iter().find_map(|(id, d)| {
        (d.attr_name.as_deref() == Some(PREDICATE_KEY_NAME)
            && matches!(d.domain.as_str(), "edge" | "all"))
        .then_some(id.clone())
    });
    // edge：结构三元组 + RDF-star 注解
    for (edge_id, src, dst, data) in edges {
        let s = nodes
            .get(&src)
            .ok_or_else(|| err0(format!("GraphML edge 引用未声明 node {src:?}")))?
            .0
            .clone();
        let o = nodes
            .get(&dst)
            .ok_or_else(|| err0(format!("GraphML edge 引用未声明 node {dst:?}")))?
            .0
            .clone();
        let mut data = data;
        let pred = match predicate_key.as_ref().and_then(|k| data.remove(k)) {
            Some(v) if super::turtle::is_absolute_iri(&v) => v,
            Some(v) => format!("{GML}edge/{}", sanitize(&v)),
            None => format!("{GML}connects"),
        };
        let p = NamedNode::new(pred);
        out.push(Quad::triple(s.clone(), p.clone(), o.clone()));
        // 注解主体 = 结构三元组的 quoted triple
        let ann_subject =
            || Term::Triple(Arc::new(TripleTerm::new(s.clone(), p.clone(), o.clone())));
        if let Some(eid) = edge_id {
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(format!("{GML}id")),
                typed_literal(&eid, Some("string")),
            ));
        }
        for (key_id, value) in apply_defaults(&data, &keys, "edge") {
            let Some(decl) = keys.get(&key_id) else {
                return Err(err0(format!(
                    "GraphML data 引用未声明 key {key_id:?}（fail-closed）"
                )));
            };
            let pred_iri = attr_predicate(Some(decl), &key_id);
            out.push(Quad::triple(
                ann_subject(),
                NamedNode::new(pred_iri),
                typed_literal(&value, decl.attr_type.as_deref()),
            ));
        }
    }
    Ok(out)
}

/// 闭帧收尾（End / 自闭合共用）：node/edge 入表，data/default 回填宿主。
fn close_frame(
    frame: Frame,
    stack: &mut [Frame],
    keys: &mut HashMap<String, KeyDecl>,
    nodes: &mut HashMap<String, (Term, Attrs)>,
    edges: &mut Vec<(Option<String>, String, String, Attrs)>,
    session: u64,
) -> Result<(), RdfError> {
    match frame {
        Frame::Graphml | Frame::Graph | Frame::Key { .. } => {}
        Frame::Node { id, data } => {
            if nodes.contains_key(&id) {
                return Err(err0(format!("GraphML node id {id:?} 重复")));
            }
            let term = id_to_term(&id, session, "n");
            nodes.insert(id, (term, data));
        }
        Frame::Edge { id, src, dst, data } => {
            edges.push((id, src, dst, data));
        }
        Frame::Data { key_id, text } => match stack.last_mut() {
            Some(Frame::Node { data, .. }) | Some(Frame::Edge { data, .. }) => {
                data.insert(key_id, text.trim().to_string());
            }
            _ => return Err(err0("GraphML <data> 宿主缺失")),
        },
        Frame::Default { text } => match stack.last_mut() {
            Some(Frame::Key { id }) => {
                if let Some(decl) = keys.get_mut(id) {
                    decl.default = Some(text.trim().to_string());
                }
            }
            _ => return Err(err0("GraphML <default> 宿主缺失")),
        },
    }
    Ok(())
}

/// default 适用：宿主缺失的 key（domain 匹配 node/edge/all）补默认值。
fn apply_defaults(data: &Attrs, keys: &HashMap<String, KeyDecl>, domain: &str) -> Attrs {
    let mut out = data.clone();
    for (id, decl) in keys {
        if decl.default.is_some()
            && matches!(decl.domain.as_str(), "all") | (decl.domain == domain)
            && !out.contains_key(id)
        {
            out.insert(id.clone(), decl.default.clone().unwrap_or_default());
        }
    }
    out
}
