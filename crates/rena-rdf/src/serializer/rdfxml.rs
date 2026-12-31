//! RDF/XML 序列化器（striping 形式输出，批 C T4）
//!
//! 形态：按主语分组（保持首见顺序），每组一个 typed node / rdf:Description 元素；
//! 首个可拆 qname 的 rdf:type 提升为元素名，其余逐条 property 元素。
//! 命名空间：谓语/类型 IRI 按最后一个 '#' 或 '/' 拆 (ns, local)，动态生成 nsN 前缀声明在根。
//! 不可拆 qname 的 IRI（local 段非法 NCName）→ 报错（P1 裁剪，豁免台账）。

use super::RdfSerializer;
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Quad, Term};
use std::collections::HashMap;

pub struct RdfXmlSerializer;

/// RDF 命名空间
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// rdf:XMLLiteral 数据类型 IRI
const XML_LITERAL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral";
/// ITS 命名空间（RDF 1.2 XML its:dir/its:version）
const ITS: &str = "http://www.w3.org/2005/11/its";

fn inspect_rdfxml_term(term: &Term, subject_pos: bool, has_12: &mut bool) -> Result<(), RdfError> {
    match term {
        Term::Literal(_) if subject_pos => Err(RdfError::Serialize(
            "RDF/XML subject must be iri/bnode".into(),
        )),
        Term::Triple(_) if subject_pos => Err(RdfError::Serialize(
            "RDF/XML forbids triple terms in subject position".into(),
        )),
        Term::Literal(l) => {
            if l.dir.is_some() {
                if matches!(l.lang.as_deref(), None | Some("")) {
                    return Err(RdfError::Serialize(
                        "RDF 1.2 directional literal requires non-empty language tag".into(),
                    ));
                }
                if l.datatype.as_ref().is_some_and(|d| d.0 == XML_LITERAL) {
                    return Err(RdfError::Serialize(
                        "XMLLiteral cannot carry base direction".into(),
                    ));
                }
                *has_12 = true;
            }
            Ok(())
        }
        Term::Triple(tt) => {
            *has_12 = true;
            inspect_rdfxml_term(tt.s(), true, has_12)?;
            inspect_rdfxml_term(tt.o(), false, has_12)
        }
        _ => Ok(()),
    }
}

fn pfx_of(ns_map: &HashMap<String, String>, ns: &str) -> String {
    if ns == RDF {
        "rdf".to_string()
    } else {
        ns_map[ns].clone()
    }
}

fn subj_attr(term: &Term) -> Result<String, RdfError> {
    match term {
        Term::NamedNode(n) => Ok(format!("rdf:about=\"{}\"", xml_escape_attr(&n.0))),
        Term::BlankNode(b) => Ok(format!(
            "rdf:nodeID=\"{}\"",
            xml_escape_attr(node_id_label(b)?)
        )),
        Term::Literal(_) => Err(RdfError::Serialize(
            "RDF/XML subject must be iri/bnode".into(),
        )),
        Term::Triple(_) => Err(RdfError::Serialize(
            "RDF/XML forbids triple terms in subject position".into(),
        )),
    }
}

fn collect_nested_namespaces<F>(term: &Term, split: &mut F) -> Result<(), RdfError>
where
    F: FnMut(&str) -> Result<Option<(String, String)>, RdfError>,
{
    if let Term::Triple(tt) = term {
        split(&tt.p.0)?.ok_or_else(|| {
            RdfError::Serialize(format!("谓语 IRI 不可拆为 qname（P1 裁剪）: {}", tt.p.0))
        })?;
        collect_nested_namespaces(tt.o(), split)?;
    }
    Ok(())
}

impl RdfSerializer for RdfXmlSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::RdfXml
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
        // 1. 收集 + 校验 + 按主语分组（保持首见顺序）；图名报错，检测 RDF 1.2 特性
        let mut groups: Vec<(Term, Vec<Quad>)> = Vec::new();
        let mut scope = super::BlankNodeScope::default();
        let mut has_12 = false;
        for q in quads {
            if q.g.is_some() {
                return Err(RdfError::Serialize(
                    "RDF/XML cannot serialize named graphs".into(),
                ));
            }
            inspect_rdfxml_term(&q.s, true, &mut has_12)?;
            inspect_rdfxml_term(&q.o, false, &mut has_12)?;
            scope.validate_quad(&q)?;
            match groups.iter_mut().find(|(s, _)| *s == q.s) {
                Some((_, qs)) => qs.push(q),
                None => groups.push((q.s.clone(), vec![q])),
            }
        }
        // 2. 第一遍：收集全部命名空间，分配 nsN 前缀（首见顺序）
        let mut ns_list: Vec<String> = Vec::new();
        let mut ns_map: HashMap<String, String> = HashMap::new();
        let mut split = |iri: &str| -> Result<Option<(String, String)>, RdfError> {
            split_qname(iri).map(|opt| {
                opt.map(|(ns, local)| {
                    // rdf 命名空间跳过动态前缀注册：输出侧统一走内置 rdf 前缀
                    // （根元素已声明 xmlns:rdf），注册进 nsN 会产出永不使用的多余声明。
                    if ns != RDF && !ns_map.contains_key(&ns) {
                        let pfx = format!("ns{}", ns_list.len());
                        ns_map.insert(ns.clone(), pfx);
                        ns_list.push(ns.clone());
                    }
                    (ns, local)
                })
            })
        };
        // (主语, 元素名 qname 或 None=Description, 属性四元组) 预计算
        struct Node<'a> {
            subj: &'a Term,
            elem: Option<(String, String)>, // typed node 元素名 (ns, local)
            props: Vec<Prop<'a>>,
        }
        struct Prop<'a> {
            qname: (String, String), // 谓语 (ns, local)
            obj: &'a Term,
        }
        let mut nodes: Vec<Node> = Vec::new();
        for (subj, qs) in &groups {
            // 首个可拆 qname 的 rdf:type 提升为元素名；不可拆的保留为 property 元素
            let mut elem: Option<(String, String)> = None;
            let mut skip: Option<usize> = None;
            for (i, q) in qs.iter().enumerate() {
                if q.p.0 == format!("{RDF}type") {
                    if let Term::NamedNode(t) = &q.o {
                        if let Some(pair) = split(&t.0)? {
                            elem = Some(pair);
                            skip = Some(i);
                            break;
                        }
                    }
                }
            }
            let mut props: Vec<Prop> = Vec::new();
            for (i, q) in qs.iter().enumerate() {
                if Some(i) == skip {
                    continue;
                }
                let qname = if q.p.0 == format!("{RDF}type") {
                    (RDF.to_string(), "type".to_string())
                } else {
                    split(&q.p.0)?.ok_or_else(|| {
                        RdfError::Serialize(format!(
                            "谓语 IRI 不可拆为 qname（P1 裁剪）: {}",
                            q.p.0
                        ))
                    })?
                };
                collect_nested_namespaces(&q.o, &mut split)?;
                props.push(Prop { qname, obj: &q.o });
            }
            nodes.push(Node { subj, elem, props });
        }
        // 3. 写头部 + 根元素（声明全部前缀；仅含 RDF 1.2 构造时加版本与 ITS 声明）
        writeln!(w, "<?xml version=\"1.0\" encoding=\"utf-8\"?>").map_err(io)?;
        write!(w, "<rdf:RDF xmlns:rdf=\"{RDF}\"").map_err(io)?;
        if has_12 {
            write!(
                w,
                " rdf:version=\"1.2\" xmlns:its=\"{ITS}\" its:version=\"2.0\""
            )
            .map_err(io)?;
        }
        for ns in &ns_list {
            write!(w, " xmlns:{}=\"{}\"", ns_map[ns], xml_escape_attr(ns)).map_err(io)?;
        }
        writeln!(w, ">").map_err(io)?;
        // 4. 逐主语写节点元素
        for node in &nodes {
            let elem_name = match &node.elem {
                Some((ns, local)) => format!("{}:{}", pfx_of(&ns_map, ns), local),
                None => "rdf:Description".to_string(),
            };
            let sa = subj_attr(node.subj)?;
            if node.props.is_empty() {
                writeln!(w, "  <{elem_name} {sa}/>").map_err(io)?;
                continue;
            }
            writeln!(w, "  <{elem_name} {sa}>").map_err(io)?;
            for p in &node.props {
                let pfx = pfx_of(&ns_map, &p.qname.0);
                write_prop(&format!("{pfx}:{}", p.qname.1), p.obj, &ns_map, 4, w)?;
            }
            writeln!(w, "  </{elem_name}>").map_err(io)?;
        }
        writeln!(w, "</rdf:RDF>").map_err(io)?;
        Ok(())
    }
}

/// 写单个 property 元素（支持 RDF 1.2 `its:dir` 与递归 `rdf:parseType="Triple"`）
fn write_prop(
    qname: &str,
    obj: &Term,
    ns_map: &HashMap<String, String>,
    indent: usize,
    w: &mut dyn std::io::Write,
) -> Result<(), RdfError> {
    let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
    let pad = " ".repeat(indent);
    match obj {
        Term::NamedNode(n) => writeln!(
            w,
            "{pad}<{qname} rdf:resource=\"{}\"/>",
            xml_escape_attr(&n.0)
        )
        .map_err(io),
        Term::BlankNode(b) => writeln!(
            w,
            "{pad}<{qname} rdf:nodeID=\"{}\"/>",
            xml_escape_attr(node_id_label(b)?)
        )
        .map_err(io),
        Term::Literal(l) => {
            if l.datatype.as_ref().is_some_and(|d| d.0 == XML_LITERAL) {
                // XMLLiteral：parseType="Literal" 原样内嵌（词法须为合法 XML，豁免台账）
                writeln!(
                    w,
                    "{pad}<{qname} rdf:parseType=\"Literal\">{}</{qname}>",
                    l.lexical
                )
                .map_err(io)
            } else {
                let dt = if l.lang.is_some() {
                    String::new()
                } else {
                    l.datatype
                        .as_ref()
                        .map(|d| format!(" rdf:datatype=\"{}\"", xml_escape_attr(&d.0)))
                        .unwrap_or_default()
                };
                let lang = l
                    .lang
                    .as_ref()
                    .map(|l| format!(" xml:lang=\"{}\"", xml_escape_attr(l)))
                    .unwrap_or_default();
                let dir = l
                    .dir
                    .as_ref()
                    .map(|d| format!(" its:dir=\"{}\"", d.as_str()))
                    .unwrap_or_default();
                writeln!(
                    w,
                    "{pad}<{qname}{dt}{lang}{dir}>{}</{qname}>",
                    xml_escape_text(&l.lexical)
                )
                .map_err(io)
            }
        }
        Term::Triple(tt) => {
            let desc_pad = " ".repeat(indent + 2);
            let inner_subj = subj_attr(tt.s())?;
            let (ns, local) = split_qname(&tt.p.0)?.ok_or_else(|| {
                RdfError::Serialize(format!("谓语 IRI 不可拆为 qname（P1 裁剪）: {}", tt.p.0))
            })?;
            let inner_qname = format!("{}:{local}", pfx_of(ns_map, &ns));
            writeln!(w, "{pad}<{qname} rdf:parseType=\"Triple\">").map_err(io)?;
            writeln!(w, "{desc_pad}<rdf:Description {inner_subj}>").map_err(io)?;
            write_prop(&inner_qname, tt.o(), ns_map, indent + 4, w)?;
            writeln!(w, "{desc_pad}</rdf:Description>").map_err(io)?;
            writeln!(w, "{pad}</{qname}>").map_err(io)
        }
    }
}

/// bnode 内部标签 → nodeID 输出标签
///
/// 两点策略登记：
/// - 只剥一个 "_:" 前缀（trim_start_matches 会剥掉全部连续 "_:"，把 `_:_:x` 篡改成 `x`）；
/// - nodeID 须为合法 NCName：含空格/冒号等特殊字符的非法标签直接报错，
///   不做静默重写（重写可能把两个不同 bnode 映射成同一 nodeID 撞名，静默并图更危险）。
fn node_id_label(b: &str) -> Result<&str, RdfError> {
    let label = b.strip_prefix("_:").unwrap_or(b);
    let valid = !label.is_empty()
        && label
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && label
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if valid {
        Ok(label)
    } else {
        Err(RdfError::Serialize(format!(
            "bnode label 非合法 NCName，不可输出 nodeID: {b}"
        )))
    }
}

/// IRI → (命名空间, local 名)：最后一个 '#' 或 '/' 拆分；local 须为合法 NCName
fn split_qname(iri: &str) -> Result<Option<(String, String)>, RdfError> {
    let pos = iri
        .rfind(['#', '/'])
        .ok_or_else(|| RdfError::Serialize(format!("IRI 无 '#'/'/' 分隔，不可拆 qname: {iri}")))?;
    let (ns, local) = (&iri[..=pos], &iri[pos + 1..]);
    let valid = !local.is_empty()
        && local
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && local
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
    Ok(valid.then(|| (ns.to_string(), local.to_string())))
}

/// XML 属性值转义
fn xml_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// XML 文本内容转义
fn xml_escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
