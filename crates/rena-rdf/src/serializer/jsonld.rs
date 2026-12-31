//! JSON-LD 序列化器（自实现展开式输出，批 C T5 / 决策 D1②）
//!
//! 形态：合法 JSON-LD 1.1 展开式（expanded form）——`@id` + 属性数组 + `@graph` 分图。
/// 不做 context 压缩美化；roundtrip 以图同构为准（无 bnode 时逐条相等）。
use super::RdfSerializer;
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Quad, Term};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub struct JsonLdSerializer;

impl RdfSerializer for JsonLdSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::JsonLd
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
        // (graph, subject) → properties 节点对象。
        // graph 为空串代表默认图；非空串为命名图 IRI。
        let mut nodes: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            if super::quad_contains_triple(&q) {
                return Err(RdfError::TripleTermFormatUnsupported("jsonld".into()));
            }
            scope.validate_quad(&q)?;
            let g = q.g.as_ref().map(|n| n.0.clone()).unwrap_or_default();
            let sid = match &q.s {
                Term::NamedNode(n) => n.0.clone(),
                Term::BlankNode(b) => format!("_:{}", super::blank_node_label(b)?),
                _ => {
                    return Err(RdfError::Serialize(
                        "json-ld subject must be iri/bnode".into(),
                    ))
                }
            };
            let node = nodes.entry((g, sid.clone())).or_default();
            node.entry("@id").or_insert(Value::String(sid));
            if q.p.0 == "@id" || q.p.0 == "@graph" || q.p.0.starts_with('@') {
                return Err(RdfError::Serialize(format!(
                    "json-ld predicate cannot be reserved keyword '{}'",
                    q.p.0
                )));
            }
            let entry = node
                .entry(q.p.0.clone())
                .or_insert_with(|| Value::Array(vec![]));
            let arr = entry.as_array_mut().ok_or_else(|| {
                RdfError::Serialize(format!(
                    "predicate '{}' collided with non-array slot",
                    q.p.0
                ))
            })?;
            arr.push(obj_value(&q.o)?);
        }
        // 按图分组：默认图节点直接进顶层 @graph；命名图包成 {"@id": g, "@graph": [...]}。
        let mut graphs: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for ((g, _sid), node) in nodes {
            graphs.entry(g).or_default().push(Value::Object(node));
        }
        let mut top = Vec::new();
        for (g, ns) in graphs {
            if g.is_empty() {
                top.extend(ns);
            } else {
                top.push(json!({"@id": g, "@graph": ns}));
            }
        }
        let doc = json!({"@graph": top});
        let body =
            serde_json::to_string_pretty(&doc).map_err(|e| RdfError::Serialize(e.to_string()))?;
        writeln!(w, "{body}").map_err(io)
    }
}

/// rena Term → 展开式 value 对象。
/// - NamedNode/BlankNode → `{"@id": ...}`
/// - Literal → `{"@value": ...}`；lang 优先（`@language`），否则 datatype 非 xsd:string 写 `@type`
/// - Triple → Err（非 star 序列化器，v1 不支持 triple term 输出）
fn obj_value(o: &Term) -> Result<Value, RdfError> {
    match o {
        Term::NamedNode(n) => Ok(json!({"@id": n.0})),
        Term::BlankNode(b) => Ok(json!({"@id": format!("_:{}", super::blank_node_label(b)?)})),
        Term::Literal(l) => {
            if matches!(l.lang.as_deref(), Some("")) {
                return Err(RdfError::Serialize(
                    "RDF 1.2 language tag must not be empty".into(),
                ));
            }
            let mut m = Map::new();
            m.insert("@value".into(), Value::String(l.lexical.clone()));
            if let Some(lang) = &l.lang {
                m.insert("@language".into(), Value::String(lang.clone()));
                if let Some(dir) = &l.dir {
                    m.insert("@direction".into(), Value::String(dir.as_str().into()));
                }
            } else {
                if let Some(dir) = &l.dir {
                    if l.datatype.is_some() {
                        return Err(RdfError::Serialize(
                            "JSON-LD directional literal cannot specify custom datatype".into(),
                        ));
                    }
                    m.insert("@direction".into(), Value::String(dir.as_str().into()));
                } else if let Some(dt) = &l.datatype {
                    // xsd:string 是展开式默认 datatype，省略以保持规范最小形态。
                    if dt.0 != "http://www.w3.org/2001/XMLSchema#string" {
                        m.insert("@type".into(), Value::String(dt.0.clone()));
                    }
                }
            }
            Ok(Value::Object(m))
        }
        Term::Triple(_) => Err(RdfError::TripleTermFormatUnsupported("jsonld".into())),
    }
}
