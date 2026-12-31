//! OWL/XML 解析器（批 CE，P2 #11，ADR-CE1/CE2）：W3C XML Serialization →
//! `Vec<Quad>`（OWL 2 Mapping to RDF Graphs 功能核映射）。
//!
//! 覆盖功能核（批 CE 任务书逐字清单）：Declaration / SubClassOf /
//! EquivalentClasses / DisjointClasses（n=2 disjointWith；n≥3 AllDisjointClasses
//! 带 owl:members）/ DisjointUnion / ClassAssertion / ObjectPropertyAssertion /
//! DataPropertyAssertion / NegativeObject·DataPropertyAssertion /
//! ObjectPropertyDomain·Range / DataPropertyDomain·Range / SubObjectPropertyOf
//! （含 ObjectPropertyChain → owl:propertyChainAxiom）/ SubDataPropertyOf /
//! Equivalent·Disjoint Object·DataProperties / 属性特征七族（Transitive /
//! Symmetric / Asymmetric / Reflexive / Irreflexive / Functional /
//! InverseFunctionalObjectProperty 与 FunctionalDataProperty）/ InverseObjectProperties /
//! HasKey / SameIndividual / DifferentIndividuals（n=2 differentFrom；n≥3
//! AllDifferent 带 owl:distinctMembers）/ AnnotationAssertion 与类表达式全族
//! （ObjectIntersectionOf/UnionOf/ComplementOf/SomeValuesFrom/AllValuesFrom/
//! HasValue/HasSelf/Min·Max·ExactCardinality（qualified = owl:onClass 与
//! QualifiedCardinality 族）/OneOf + Data 对偶〔Data 族 + onDataRange +
//! DataOneOf/ComplementOf/IntersectionOf/UnionOf + DatatypeRestriction facet〕）。
//!
//! 裁剪登记（诚实面）：
//! - 公理级嵌套 `<Annotation>` 注解不支持（fail-closed——公理注解的 RDF 映射走
//!   reification，属原文外序列化保真面）；Ontology 根级 Annotation 正常映射到
//!   ontology IRI；
//! - `<Import>` fail-closed（引擎永不触网——ADR-CE2；抓取面调用方自持，
//!   SRL IMPORTS 沙箱同口径先例）；
//! - IRI 解析 = IRI 属性（含相对 IRI 经 xml:base 极简拼接）/ abbreviatedIRI
//!   （Prefix 元素声明 + rdf/rdfs/owl/xsd 内建四前缀）；自定义实体引用不支持
//!   （DOCTYPE 出现即拒——实体展开面关闭，安全 fail-closed）；
//! - Literal 无 datatypeIRI → simple literal（rena-rdf canonical：xsd:string
//!   归一为无 datatype）；无 xml:lang 面（OWL/XML 规范 Literal 不携语言标签）。
//!
//! 不识别元素一律 fail-closed 报错（带行号）——绝不静默跳过本体公理。

use crate::error::OwlSyntaxError;
use quick_xml::events::Event;
use quick_xml::Reader;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// bnode 会话序号（批 T Debt #65 纪律复刻：rena-rdf `next_bnode_session`/
/// `scope_bnode_label` 为 pub(crate) 不可跨 crate 复用，此处同机制同形态
/// `_:b{session}-{local}` 本 crate 自持——跨文档标签空间永不相交）
fn next_session() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1_000_000); // 高段起步，与 rdf 侧低段序列区分
    SEQ.fetch_add(1, Ordering::Relaxed)
}

const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const OWL_ONDATATYPE: &str = "http://www.w3.org/2002/07/owl#onDatatype";
const OWL_WITHRESTRICTIONS: &str = "http://www.w3.org/2002/07/owl#withRestrictions";
const OWL_ONPROPERTIES: &str = "http://www.w3.org/2002/07/owl#onProperties";
const OWL_ONDATARANGE: &str = "http://www.w3.org/2002/07/owl#onDataRange";
const OWL_MINC: &str = "http://www.w3.org/2002/07/owl#minCardinality";
const OWL_MAXC: &str = "http://www.w3.org/2002/07/owl#maxCardinality";
const OWL_CARD: &str = "http://www.w3.org/2002/07/owl#cardinality";
const OWL_MINQC: &str = "http://www.w3.org/2002/07/owl#minQualifiedCardinality";
const OWL_MAXQC: &str = "http://www.w3.org/2002/07/owl#maxQualifiedCardinality";
const OWL_QC: &str = "http://www.w3.org/2002/07/owl#qualifiedCardinality";
const OWL_NEGATIVE_PROPERTY_ASSERTION: &str =
    "http://www.w3.org/2002/07/owl#NegativePropertyAssertion";

fn nn(iri: impl Into<String>) -> NamedNode {
    NamedNode::new(iri)
}

fn nnt(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

/// OWL/XML 文档 → quads（统一公开面；文档级错误 fail-closed 整体拒收——
/// XML 事件流遇错无法安全续传，rena-rdf rdfxml 同口径先例）
pub fn parse_owl_xml(bytes: &[u8]) -> Result<Vec<Quad>, OwlSyntaxError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| OwlSyntaxError::new(1, 1, format!("非 UTF-8 输入：{e}")))?;
    // DOCTYPE/实体声明 fail-closed（自定义实体引用展开面关闭，安全面）
    if text.to_ascii_uppercase().contains("<!DOCTYPE") {
        return Err(OwlSyntaxError::new(
            1,
            1,
            "DOCTYPE/实体声明不支持（实体展开面关闭，fail-closed）",
        ));
    }
    let root = build_dom(text)?;
    if root.name != "Ontology" {
        return Err(err_node(
            &root,
            format!("根元素须为 Ontology，实见 <{}>", root.name),
        ));
    }
    let mut cx = Ctx::new();
    // xml:base（Ontology 元素属性；缺省回落 ontologyIRI）
    cx.base = attr(&root, "xml:base").or_else(|| attr(&root, "ontologyIRI"));
    // Prefix 声明先行（规范：Prefix 为 Ontology 子元素，name/IRI 属性）
    for ch in &root.children {
        if ch.name == "Prefix" {
            let name = attr(ch, "name").ok_or_else(|| err_node(ch, "Prefix 缺 name 属性"))?;
            let iri = attr(ch, "IRI").ok_or_else(|| err_node(ch, "Prefix 缺 IRI 属性"))?;
            cx.prefixes.insert(name, iri);
        }
    }
    for ch in &root.children {
        match ch.name.as_str() {
            "Prefix" => {}
            "Import" => {
                return Err(err_node(
                    ch,
                    "Import 元素不支持（引擎永不触网——ADR-CE2 零网络红线；抓取面调用方自持）",
                ));
            }
            "Annotation" => {
                // Ontology 根级注解 → 挂 ontology IRI（匿名本体无宿主——规范允许；
                // 无 ontologyIRI 时 fail-closed 指认，不静默丢注解）
                let Some(oi) = cx.base.clone() else {
                    return Err(err_node(
                        ch,
                        "Ontology 级 Annotation 需 ontologyIRI/xml:base 宿主（匿名本体注解无映射面）",
                    ));
                };
                cx.parse_annotation(ch, &nnt(&oi))?;
            }
            _ => cx.parse_axiom(ch)?,
        }
    }
    Ok(cx.out)
}

// —— DOM 构建（quick-xml 事件流 → 树；公理映射为递归树行走，较 striping 状态机直白）——

struct XNode {
    /// 本地名（命名空间前缀已剥——OWL/XML 词汇为 owl 命名空间单族，
    /// 前缀形态（`<owl:Ontology>`/默认命名空间 `<Ontology>`）均接受）
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XNode>,
    text: String,
    line: u32,
    col: u32,
}

fn pos_to_line_col(text: &str, pos: usize) -> (u32, u32) {
    let pos = pos.min(text.len());
    let upto = &text[..pos];
    let line = upto.bytes().filter(|b| *b == b'\n').count() as u32 + 1;
    let col = upto.rfind('\n').map(|i| pos - i).unwrap_or(pos + 1) as u32;
    (line, col)
}

fn err_node(n: &XNode, message: impl Into<String>) -> OwlSyntaxError {
    OwlSyntaxError::new(n.line, n.col, message)
}

fn extract_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    line: u32,
    col: u32,
) -> Result<Vec<(String, String)>, OwlSyntaxError> {
    let mut attrs = Vec::new();
    for a in e.attributes().flatten() {
        let key = a.key.as_ref().to_string();
        let val = a
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| OwlSyntaxError::new(line, col, format!("属性值反转义失败：{err}")))?
            .into_owned();
        attrs.push((key, val));
    }
    Ok(attrs)
}

fn resolve_general_ref(
    r: &quick_xml::events::BytesRef<'_>,
    line: u32,
    col: u32,
) -> Result<String, OwlSyntaxError> {
    if let Some(ch) = r
        .resolve_char_ref()
        .map_err(|err| OwlSyntaxError::new(line, col, format!("字符引用反转义失败：{err}")))?
    {
        return Ok(ch.to_string());
    }
    let name = r.as_ref();
    quick_xml::escape::resolve_xml_entity(name)
        .map(str::to_string)
        .ok_or_else(|| OwlSyntaxError::new(line, col, format!("未知 XML 实体引用：&{name};")))
}

fn build_dom(text: &str) -> Result<XNode, OwlSyntaxError> {
    let mut rdr = Reader::from_str(text);
    let mut stack: Vec<XNode> = Vec::new();
    let mut root: Option<XNode> = None;
    loop {
        let pos = rdr.buffer_position() as usize;
        match rdr.read_event() {
            Ok(Event::Start(e)) => {
                let (line, col) = pos_to_line_col(text, pos);
                let node = XNode {
                    name: local_name(e.name().as_ref()),
                    attrs: extract_attrs(&e, line, col)?,
                    children: Vec::new(),
                    text: String::new(),
                    line,
                    col,
                };
                stack.push(node);
            }
            Ok(Event::Empty(e)) => {
                let (line, col) = pos_to_line_col(text, pos);
                let node = XNode {
                    name: local_name(e.name().as_ref()),
                    attrs: extract_attrs(&e, line, col)?,
                    children: Vec::new(),
                    text: String::new(),
                    line,
                    col,
                };
                attach(&mut stack, &mut root, node, text, pos)?;
            }
            Ok(Event::Text(t)) => {
                let unescaped = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&unescaped);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let (line, col) = pos_to_line_col(text, pos);
                let resolved = resolve_general_ref(&r, line, col)?;
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&resolved);
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(t.as_ref());
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                let Some(mut node) = stack.pop() else {
                    let (l, c) = pos_to_line_col(text, pos);
                    return Err(OwlSyntaxError::new(l, c, format!("孤立闭合 </{name}>")));
                };
                if node.name != name {
                    return Err(err_node(
                        &node,
                        format!("标签不配：开 <{}> 闭 </{name}>", node.name),
                    ));
                }
                node.text = node.text.trim().to_string();
                attach(&mut stack, &mut root, node, text, pos)?;
            }
            Ok(Event::Eof) => break,
            Ok(_) => {} // Decl/Comment/PI
            Err(e) => {
                let (l, c) = pos_to_line_col(text, rdr.buffer_position() as usize);
                return Err(OwlSyntaxError::new(l, c, format!("xml 事件流错误：{e}")));
            }
        }
    }
    if let Some(open) = stack.last() {
        return Err(err_node(open, format!("元素 <{}> 未闭合", open.name)));
    }
    root.ok_or_else(|| OwlSyntaxError::new(1, 1, "空文档"))
}

fn attach(
    stack: &mut [XNode],
    root: &mut Option<XNode>,
    node: XNode,
    text: &str,
    pos: usize,
) -> Result<(), OwlSyntaxError> {
    if let Some(top) = stack.last_mut() {
        top.children.push(node);
        Ok(())
    } else if root.is_none() {
        *root = Some(node);
        Ok(())
    } else {
        let (l, c) = pos_to_line_col(text, pos);
        Err(OwlSyntaxError::new(l, c, "多根元素"))
    }
}

/// 本地名剥前缀（`owl:SubClassOf` → `SubClassOf`；无冒号原样）
fn local_name(s: &str) -> String {
    match s.rfind(':') {
        Some(i) => s[i + 1..].to_string(),
        None => s.to_string(),
    }
}

/// 属性查找（全名匹配优先（`xml:base`），回落本地名（`IRI` 匹配 `owl:IRI`））
fn attr(n: &XNode, name: &str) -> Option<String> {
    n.attrs
        .iter()
        .find(|(k, _)| k == name)
        .or_else(|| {
            n.attrs
                .iter()
                .find(|(k, _)| k.rsplit(':').next() == Some(name))
        })
        .map(|(_, v)| v.clone())
}

// —— 映射上下文 ——

struct Ctx {
    prefixes: HashMap<String, String>,
    base: Option<String>,
    session: u64,
    serial: usize,
    out: Vec<Quad>,
}

impl Ctx {
    fn new() -> Self {
        let mut prefixes = HashMap::new();
        // 内建四前缀（OWL/XML 规范预声明）
        prefixes.insert("rdf".to_string(), RDF.to_string());
        prefixes.insert("rdfs".to_string(), RDFS.to_string());
        prefixes.insert("owl".to_string(), OWL.to_string());
        prefixes.insert("xsd".to_string(), XSD.to_string());
        Self {
            prefixes,
            base: None,
            session: next_session(),
            serial: 0,
            out: Vec::new(),
        }
    }

    fn bnode(&mut self) -> Term {
        self.serial += 1;
        Term::BlankNode(format!("_:b{}-{}", self.session, self.serial))
    }

    fn emit(&mut self, s: Term, p: &str, o: Term) {
        self.out.push(Quad::triple(s, nn(p), o));
    }

    /// IRI 属性解析：IRI（全 IRI 或相对经 xml:base 拼接）/ abbreviatedIRI
    ///（prefix:local，Prefix 声明 + 内建四前缀）
    fn resolve_iri(&self, n: &XNode) -> Result<NamedNode, OwlSyntaxError> {
        if let Some(raw) = attr(n, "IRI") {
            return Ok(nn(self.absolutize(&raw)));
        }
        if let Some(abbr) = attr(n, "abbreviatedIRI") {
            let Some(i) = abbr.find(':') else {
                return Err(err_node(n, format!("abbreviatedIRI 缺前缀分隔：{abbr}")));
            };
            let (pfx, local) = (&abbr[..i], &abbr[i + 1..]);
            let Some(base) = self.prefixes.get(pfx) else {
                return Err(err_node(n, format!("未声明前缀：{pfx}（{abbr}）")));
            };
            return Ok(nn(format!("{base}{local}")));
        }
        Err(err_node(
            n,
            format!("<{}> 缺 IRI/abbreviatedIRI 属性", n.name),
        ))
    }

    /// 相对 IRI 极简拼接（xml:base 裁决面：scheme 有则原样；#frag 挂去碎基址；
    /// 其余拼目录段——不实现 RFC 3986 全算法，登记裁剪）
    fn absolutize(&self, raw: &str) -> String {
        let has_scheme = raw.find(':').is_some_and(|i| {
            raw[..i]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        });
        if has_scheme || self.base.is_none() {
            return raw.to_string();
        }
        let base = self.base.as_deref().unwrap_or("");
        if raw.is_empty() {
            return base.to_string();
        }
        if let Some(frag) = raw.strip_prefix('#') {
            let no_frag = base.split('#').next().unwrap_or(base);
            return format!("{no_frag}#{frag}");
        }
        let dir = match base.rfind('/') {
            Some(i) => &base[..=i],
            None => base,
        };
        format!("{dir}{raw}")
    }

    /// RDF 列表构建（first/rest 链；空表 → rdf:nil）
    fn list(&mut self, items: &[Term]) -> Term {
        if items.is_empty() {
            return nnt(&format!("{RDF}nil"));
        }
        let head = self.bnode();
        let mut cur = head.clone();
        for (i, item) in items.iter().enumerate() {
            self.emit(cur.clone(), &format!("{RDF}first"), item.clone());
            let next = if i + 1 == items.len() {
                nnt(&format!("{RDF}nil"))
            } else {
                self.bnode()
            };
            self.emit(cur.clone(), &format!("{RDF}rest"), next.clone());
            cur = next;
        }
        head
    }

    /// 匿名个体 nodeID → 会话域 bnode（文档内同 nodeID 恒同个体）
    fn anonymous(&self, node_id: &str) -> Term {
        Term::BlankNode(format!("_:b{}-anon-{}", self.session, node_id))
    }

    // —— 实体/类表达式/属性表达式/数据范围 ——

    /// 个体项（NamedIndividual / AnonymousIndividual）
    fn individual(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        match n.name.as_str() {
            "NamedIndividual" => Ok(Term::NamedNode(self.resolve_iri(n)?)),
            "AnonymousIndividual" => {
                let id = attr(n, "nodeID")
                    .ok_or_else(|| err_node(n, "AnonymousIndividual 缺 nodeID 属性"))?;
                Ok(self.anonymous(&id))
            }
            other => Err(err_node(n, format!("个体位不识别元素 <{other}>"))),
        }
    }

    /// 属性表达式（ObjectProperty / ObjectInverseOf / DataProperty /
    /// AnnotationProperty）
    fn property_expr(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        match n.name.as_str() {
            "ObjectProperty" | "DataProperty" | "AnnotationProperty" => {
                Ok(Term::NamedNode(self.resolve_iri(n)?))
            }
            "ObjectInverseOf" => {
                let child = only_child(n)?;
                let inner = self.property_expr(child)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}inverseOf"), inner);
                Ok(bn)
            }
            other => Err(err_node(n, format!("属性表达式位不识别元素 <{other}>"))),
        }
    }

    /// 类表达式（OWL 2 Mapping 类表达式全族 + Data 对偶）
    fn class_expr(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        match n.name.as_str() {
            "Class" => Ok(Term::NamedNode(self.resolve_iri(n)?)),
            "ObjectIntersectionOf" | "ObjectUnionOf" => {
                let items = self.class_children(n)?;
                if items.is_empty() {
                    return Err(err_node(n, format!("<{}> 至少一个类表达式子元素", n.name)));
                }
                let list = self.list(&items);
                let bn = self.bnode();
                let pred = if n.name == "ObjectIntersectionOf" {
                    "intersectionOf"
                } else {
                    "unionOf"
                };
                self.emit(bn.clone(), &format!("{OWL}{pred}"), list);
                Ok(bn)
            }
            "ObjectComplementOf" => {
                let inner = self.class_expr(only_child(n)?)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}complementOf"), inner);
                Ok(bn)
            }
            "ObjectSomeValuesFrom" | "ObjectAllValuesFrom" => {
                let (pe, rest) = two(n)?;
                let p = self.property_expr(pe)?;
                let filler = self.class_expr(rest)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                let pred = if n.name == "ObjectSomeValuesFrom" {
                    "someValuesFrom"
                } else {
                    "allValuesFrom"
                };
                self.emit(bn.clone(), &format!("{OWL}{pred}"), filler);
                Ok(bn)
            }
            "ObjectHasValue" => {
                let (pe, rest) = two(n)?;
                let p = self.property_expr(pe)?;
                let v = self.individual(rest)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                self.emit(bn.clone(), &format!("{OWL}hasValue"), v);
                Ok(bn)
            }
            "ObjectHasSelf" => {
                let p = self.property_expr(only_child(n)?)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                self.emit(bn.clone(), &format!("{OWL}hasSelf"), bool_lit(true));
                Ok(bn)
            }
            "ObjectMinCardinality" | "ObjectMaxCardinality" | "ObjectExactCardinality" => {
                self.cardinality(n, false)
            }
            "ObjectOneOf" => {
                let mut items = Vec::new();
                for ch in &n.children {
                    items.push(self.individual(ch)?);
                }
                let list = self.list(&items);
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}oneOf"), list);
                Ok(bn)
            }
            // —— Data 对偶 ——
            "DataSomeValuesFrom" | "DataAllValuesFrom" => {
                if n.children.len() < 2 {
                    return Err(err_node(
                        n,
                        format!("<{}> 须为 属性+ 数据范围子元素", n.name),
                    ));
                }
                let (props, dr_node) = n.children.split_at(n.children.len() - 1);
                let dr = self.data_range(&dr_node[0])?;
                let bn = self.bnode();
                if props.len() == 1 {
                    let p = self.property_expr(&props[0])?;
                    self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                } else {
                    // n 元数据属性面（OWL 2 Mapping：owl:onProperties 列表）
                    let mut pts = Vec::new();
                    for pe in props {
                        pts.push(self.property_expr(pe)?);
                    }
                    let list = self.list(&pts);
                    self.emit(bn.clone(), OWL_ONPROPERTIES, list);
                }
                let pred = if n.name == "DataSomeValuesFrom" {
                    "someValuesFrom"
                } else {
                    "allValuesFrom"
                };
                self.emit(bn.clone(), &format!("{OWL}{pred}"), dr);
                Ok(bn)
            }
            "DataHasValue" => {
                let (pe, rest) = two(n)?;
                let p = self.property_expr(pe)?;
                let v = self.literal(rest)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                self.emit(bn.clone(), &format!("{OWL}hasValue"), v);
                Ok(bn)
            }
            "DataMinCardinality" | "DataMaxCardinality" | "DataExactCardinality" => {
                self.cardinality(n, true)
            }
            other => Err(err_node(n, format!("类表达式位不识别元素 <{other}>"))),
        }
    }

    /// 基数限制（Object/Data 共用；qualified = onClass/onDataRange +
    /// *QualifiedCardinality，否则 plain *Cardinality；exact → cardinality 族）
    fn cardinality(&mut self, n: &XNode, data: bool) -> Result<Term, OwlSyntaxError> {
        let card = attr(n, "cardinality")
            .ok_or_else(|| err_node(n, format!("<{}> 缺 cardinality 属性", n.name)))?;
        if card.is_empty() || card.bytes().any(|b| !b.is_ascii_digit()) {
            return Err(err_node(n, format!("cardinality 须非负整数词法：{card}")));
        }
        let card_term = Term::Literal(Literal {
            lexical: card,
            datatype: Some(nn(format!("{XSD}nonNegativeInteger"))),
            lang: None,
            dir: None,
        });
        if n.children.is_empty() {
            return Err(err_node(n, format!("<{}> 缺属性表达式子元素", n.name)));
        }
        let p = self.property_expr(&n.children[0])?;
        let bn = self.bnode();
        self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
        let min = n.name.contains("Min");
        let max = n.name.contains("Max");
        if let Some(filler_node) = n.children.get(1) {
            let filler = if data {
                self.data_range(filler_node)?
            } else {
                self.class_expr(filler_node)?
            };
            let qual_pred = if min {
                OWL_MINQC
            } else if max {
                OWL_MAXQC
            } else {
                OWL_QC
            };
            self.emit(bn.clone(), qual_pred, card_term);
            let on = if data {
                OWL_ONDATARANGE.to_string()
            } else {
                format!("{OWL}onClass")
            };
            self.emit(bn.clone(), &on, filler);
        } else {
            let pred = if min {
                OWL_MINC
            } else if max {
                OWL_MAXC
            } else {
                OWL_CARD
            };
            self.emit(bn.clone(), pred, card_term);
        }
        Ok(bn)
    }

    /// 数据范围（Datatype / DataIntersectionOf / DataUnionOf / DataComplementOf /
    /// DataOneOf / DatatypeRestriction）
    fn data_range(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        match n.name.as_str() {
            "Datatype" => Ok(Term::NamedNode(self.resolve_iri(n)?)),
            "DataIntersectionOf" | "DataUnionOf" => {
                let mut items = Vec::new();
                for ch in &n.children {
                    items.push(self.data_range(ch)?);
                }
                let list = self.list(&items);
                let bn = self.bnode();
                let pred = if n.name == "DataIntersectionOf" {
                    "intersectionOf"
                } else {
                    "unionOf"
                };
                self.emit(bn.clone(), &format!("{OWL}{pred}"), list);
                Ok(bn)
            }
            "DataComplementOf" => {
                let inner = self.data_range(only_child(n)?)?;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}complementOf"), inner);
                Ok(bn)
            }
            "DataOneOf" => {
                let mut items = Vec::new();
                for ch in &n.children {
                    items.push(self.literal(ch)?);
                }
                let list = self.list(&items);
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}oneOf"), list);
                Ok(bn)
            }
            "DatatypeRestriction" => {
                if n.children.is_empty() {
                    return Err(err_node(n, "DatatypeRestriction 缺 Datatype 子元素"));
                }
                let dt = self.data_range(&n.children[0])?;
                let mut facet_nodes = Vec::new();
                for f in &n.children[1..] {
                    if f.name != "Facet" {
                        return Err(err_node(
                            f,
                            format!("DatatypeRestriction 子元素须为 Facet，实见 <{}>", f.name),
                        ));
                    }
                    let facet_iri =
                        attr(f, "facet").ok_or_else(|| err_node(f, "Facet 缺 facet 属性"))?;
                    let lit = self.literal(only_child(f)?)?;
                    let fb = self.bnode();
                    self.emit(fb.clone(), &self.absolutize(&facet_iri), lit);
                    facet_nodes.push(fb);
                }
                if facet_nodes.is_empty() {
                    return Err(err_node(n, "DatatypeRestriction 至少一个 Facet"));
                }
                let list = self.list(&facet_nodes);
                let bn = self.bnode();
                self.emit(bn.clone(), OWL_ONDATATYPE, dt);
                self.emit(bn.clone(), OWL_WITHRESTRICTIONS, list);
                Ok(bn)
            }
            other => Err(err_node(n, format!("数据范围位不识别元素 <{other}>"))),
        }
    }

    /// 字面量（<Literal datatypeIRI="...">文本</Literal>；无 datatype = simple
    /// literal——rena-rdf canonical 归一〔xsd:string → None〕同口径）
    fn literal(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        if n.name != "Literal" {
            return Err(err_node(n, format!("字面量位不识别元素 <{}>", n.name)));
        }
        let mut lit = Literal {
            lexical: n.text.clone(),
            datatype: attr(n, "datatypeIRI").map(|d| nn(self.absolutize(&d))),
            lang: None,
            dir: None,
        };
        lit.canonicalize();
        Ok(Term::Literal(lit))
    }

    fn class_children(&mut self, n: &XNode) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut items = Vec::new();
        for ch in &n.children {
            items.push(self.class_expr(ch)?);
        }
        Ok(items)
    }

    // —— 公理映射 ——

    fn parse_axiom(&mut self, n: &XNode) -> Result<(), OwlSyntaxError> {
        match n.name.as_str() {
            "Declaration" => {
                let e = only_child(n)?;
                let type_iri = match e.name.as_str() {
                    "Class" => format!("{OWL}Class"),
                    "Datatype" => format!("{RDFS}Datatype"),
                    "ObjectProperty" => format!("{OWL}ObjectProperty"),
                    "DataProperty" => format!("{OWL}DatatypeProperty"),
                    "AnnotationProperty" => format!("{OWL}AnnotationProperty"),
                    "NamedIndividual" => format!("{OWL}NamedIndividual"),
                    other => {
                        return Err(err_node(e, format!("Declaration 不识别实体 <{other}>")));
                    }
                };
                let iri = self.resolve_iri(e)?;
                self.emit(Term::NamedNode(iri), &format!("{RDF}type"), nnt(&type_iri));
                Ok(())
            }
            "SubClassOf" => {
                let (sub, sup) = two(n)?;
                let s = self.class_expr(sub)?;
                let o = self.class_expr(sup)?;
                self.emit(s, &format!("{RDFS}subClassOf"), o);
                Ok(())
            }
            "EquivalentClasses" | "EquivalentObjectProperties" | "EquivalentDataProperties" => {
                let pred = match n.name.as_str() {
                    "EquivalentClasses" => format!("{OWL}equivalentClass"),
                    _ => format!("{OWL}equivalentProperty"),
                };
                let mut terms = Vec::new();
                for ch in &n.children {
                    terms.push(if n.name == "EquivalentClasses" {
                        self.class_expr(ch)?
                    } else {
                        self.property_expr(ch)?
                    });
                }
                if terms.len() < 2 {
                    return Err(err_node(n, format!("<{}> 至少两元", n.name)));
                }
                // 全配对（i<j；确定性序——等价闭包经 RL eq 传递面回补）
                for i in 0..terms.len() {
                    for j in i + 1..terms.len() {
                        self.emit(terms[i].clone(), &pred, terms[j].clone());
                    }
                }
                Ok(())
            }
            "DisjointClasses" => {
                let terms = self.class_children(n)?;
                if terms.len() == 2 {
                    self.emit(
                        terms[0].clone(),
                        &format!("{OWL}disjointWith"),
                        terms[1].clone(),
                    );
                } else if terms.len() > 2 {
                    let list = self.list(&terms);
                    let bn = self.bnode();
                    self.emit(
                        bn.clone(),
                        &format!("{RDF}type"),
                        nnt(&format!("{OWL}AllDisjointClasses")),
                    );
                    self.emit(bn.clone(), &format!("{OWL}members"), list);
                } else {
                    return Err(err_node(n, "DisjointClasses 至少两个类表达式"));
                }
                Ok(())
            }
            "DisjointUnion" => {
                if n.children.len() < 3 {
                    return Err(err_node(n, "DisjointUnion 须为 宿主类 + ≥2 成员"));
                }
                let host = self.class_expr(&n.children[0])?;
                let mut members = Vec::new();
                for ch in &n.children[1..] {
                    members.push(self.class_expr(ch)?);
                }
                let list = self.list(&members);
                // OWL 2 mapping：DisjointUnion → owl:disjointUnionOf（批 CE-A2
                // 残留原写 unionOf+pairwise disjointWith——非规范谓语，主会话
                // 核验修正；语义等价的规范承载是 disjointUnionOf 单点）
                self.emit(host, &format!("{OWL}disjointUnionOf"), list);
                for i in 0..members.len() {
                    for j in i + 1..members.len() {
                        self.emit(
                            members[i].clone(),
                            &format!("{OWL}disjointWith"),
                            members[j].clone(),
                        );
                    }
                }
                Ok(())
            }
            "ClassAssertion" => {
                let (ce, ind) = two(n)?;
                let c = self.class_expr(ce)?;
                let i = self.individual(ind)?;
                self.emit(i, &format!("{RDF}type"), c);
                Ok(())
            }
            "ObjectPropertyAssertion" | "DataPropertyAssertion" => {
                if n.children.len() != 3 {
                    return Err(err_node(
                        n,
                        format!("<{}> 须为 属性+主语+宾语 三元", n.name),
                    ));
                }
                let p = self.property_expr(&n.children[0])?;
                let s = self.individual(&n.children[1])?;
                let o = if n.name == "DataPropertyAssertion" {
                    self.literal(&n.children[2])?
                } else {
                    self.individual(&n.children[2])?
                };
                let Term::NamedNode(pnn) = p else {
                    return Err(err_node(
                        n,
                        "断言属性须为命名属性（bnode 逆属性 fail-closed）",
                    ));
                };
                self.out.push(Quad::triple(s, pnn, o));
                Ok(())
            }
            "NegativeObjectPropertyAssertion" | "NegativeDataPropertyAssertion" => {
                if n.children.len() != 3 {
                    return Err(err_node(
                        n,
                        format!("<{}> 须为 属性+主语+目标 三元", n.name),
                    ));
                }
                let p = self.property_expr(&n.children[0])?;
                let s = self.individual(&n.children[1])?;
                let bn = self.bnode();
                self.emit(
                    bn.clone(),
                    &format!("{RDF}type"),
                    nnt(OWL_NEGATIVE_PROPERTY_ASSERTION),
                );
                self.emit(bn.clone(), &format!("{OWL}sourceIndividual"), s);
                self.emit(bn.clone(), &format!("{OWL}assertionProperty"), p);
                if n.name == "NegativeDataPropertyAssertion" {
                    let v = self.literal(&n.children[2])?;
                    self.emit(bn.clone(), &format!("{OWL}targetValue"), v);
                } else {
                    let t = self.individual(&n.children[2])?;
                    self.emit(bn.clone(), &format!("{OWL}targetIndividual"), t);
                }
                Ok(())
            }
            "ObjectPropertyDomain" => {
                let (pe, ce) = two(n)?;
                let p = self.property_expr(pe)?;
                let c = self.class_expr(ce)?;
                self.emit(p, &format!("{RDFS}domain"), c);
                Ok(())
            }
            // 批 CE-A2 残留缺口（主会话核验，owl154 红步）：DataPropertyDomain
            // 客体是数据范围（Datatype 元素），非类表达式
            "DataPropertyDomain" => {
                let (pe, dr) = two(n)?;
                let p = self.property_expr(pe)?;
                let d = self.data_range(dr)?;
                self.emit(p, &format!("{RDFS}domain"), d);
                Ok(())
            }
            "ObjectPropertyRange" => {
                let (pe, ce) = two(n)?;
                let p = self.property_expr(pe)?;
                let c = self.class_expr(ce)?;
                self.emit(p, &format!("{RDFS}range"), c);
                Ok(())
            }
            "DataPropertyRange" => {
                let (pe, dr) = two(n)?;
                let p = self.property_expr(pe)?;
                let d = self.data_range(dr)?;
                self.emit(p, &format!("{RDFS}range"), d);
                Ok(())
            }
            "SubObjectPropertyOf" => {
                if n.children.len() != 2 {
                    return Err(err_node(n, "SubObjectPropertyOf 须二元（或 chain+属性）"));
                }
                if n.children[0].name == "ObjectPropertyChain" {
                    let chain = &n.children[0];
                    if chain.children.len() < 2 {
                        return Err(err_node(chain, "ObjectPropertyChain 至少两个属性"));
                    }
                    let mut props = Vec::new();
                    for ch in &chain.children {
                        props.push(self.property_expr(ch)?);
                    }
                    let list = self.list(&props);
                    let sup_t = self.property_expr(&n.children[1])?;
                    // OWL 2 Mapping：T(p) owl:propertyChainAxiom T(SEQ …)
                    self.emit(sup_t, &format!("{OWL}propertyChainAxiom"), list);
                    return Ok(());
                }
                let sub = self.property_expr(&n.children[0])?;
                let sup_t = self.property_expr(&n.children[1])?;
                self.emit(sub, &format!("{RDFS}subPropertyOf"), sup_t);
                Ok(())
            }
            "SubDataPropertyOf" => {
                let (a, b) = two(n)?;
                let pa = self.property_expr(a)?;
                let pb = self.property_expr(b)?;
                self.emit(pa, &format!("{RDFS}subPropertyOf"), pb);
                Ok(())
            }
            "DisjointObjectProperties" | "DisjointDataProperties" => {
                let mut terms = Vec::new();
                for ch in &n.children {
                    terms.push(self.property_expr(ch)?);
                }
                if terms.len() == 2 {
                    self.emit(
                        terms[0].clone(),
                        &format!("{OWL}propertyDisjointWith"),
                        terms[1].clone(),
                    );
                } else if terms.len() > 2 {
                    let list = self.list(&terms);
                    let bn = self.bnode();
                    self.emit(
                        bn.clone(),
                        &format!("{RDF}type"),
                        nnt(&format!("{OWL}AllDisjointProperties")),
                    );
                    self.emit(bn.clone(), &format!("{OWL}members"), list);
                } else {
                    return Err(err_node(n, format!("<{}> 至少两个属性", n.name)));
                }
                Ok(())
            }
            "InverseObjectProperties" => {
                let (a, b) = two(n)?;
                let pa = self.property_expr(a)?;
                let pb = self.property_expr(b)?;
                self.emit(pa, &format!("{OWL}inverseOf"), pb);
                Ok(())
            }
            "FunctionalObjectProperty"
            | "InverseFunctionalObjectProperty"
            | "TransitiveObjectProperty"
            | "SymmetricObjectProperty"
            | "AsymmetricObjectProperty"
            | "ReflexiveObjectProperty"
            | "IrreflexiveObjectProperty"
            | "FunctionalDataProperty" => {
                // 批 CE-A2 残留 bug（主会话核验捕获，owl136 红步）：
                // strip_suffix("ObjectProperty") 产出 "Transitive" 而规范 IRI
                // 是 owl:TransitiveProperty——须 ObjectProperty→Property 替换
                let type_local_owned;
                let type_local = match n.name.as_str() {
                    "FunctionalDataProperty" => "FunctionalProperty",
                    other => {
                        type_local_owned = other.replacen("ObjectProperty", "Property", 1);
                        type_local_owned.as_str()
                    }
                };
                let p = self.property_expr(only_child(n)?)?;
                self.emit(p, &format!("{RDF}type"), nnt(&format!("{OWL}{type_local}")));
                Ok(())
            }
            "HasKey" => {
                if n.children.len() < 2 {
                    return Err(err_node(n, "HasKey 须为 类表达式 + ≥1 键属性"));
                }
                let ce = self.class_expr(&n.children[0])?;
                let mut keys = Vec::new();
                for ch in &n.children[1..] {
                    keys.push(self.property_expr(ch)?);
                }
                let list = self.list(&keys);
                self.emit(ce, &format!("{OWL}hasKey"), list);
                Ok(())
            }
            "SameIndividual" => {
                let mut inds = Vec::new();
                for ch in &n.children {
                    inds.push(self.individual(ch)?);
                }
                if inds.len() < 2 {
                    return Err(err_node(n, "SameIndividual 至少两个个体"));
                }
                for i in 0..inds.len() {
                    for j in i + 1..inds.len() {
                        self.emit(inds[i].clone(), &format!("{OWL}sameAs"), inds[j].clone());
                    }
                }
                Ok(())
            }
            "DifferentIndividuals" => {
                let mut inds = Vec::new();
                for ch in &n.children {
                    inds.push(self.individual(ch)?);
                }
                if inds.len() == 2 {
                    self.emit(
                        inds[0].clone(),
                        &format!("{OWL}differentFrom"),
                        inds[1].clone(),
                    );
                } else if inds.len() > 2 {
                    let list = self.list(&inds);
                    let bn = self.bnode();
                    self.emit(
                        bn.clone(),
                        &format!("{RDF}type"),
                        nnt(&format!("{OWL}AllDifferent")),
                    );
                    self.emit(bn.clone(), &format!("{OWL}distinctMembers"), list);
                } else {
                    return Err(err_node(n, "DifferentIndividuals 至少两个个体"));
                }
                Ok(())
            }
            "AnnotationAssertion" => {
                // AnnotationAssertion(AP s v)：首子 AnnotationProperty，次主语，
                // 末值（Literal 或 IRI 承载元素/个体）
                if n.children.len() != 3 {
                    return Err(err_node(n, "AnnotationAssertion 须为 属性+主语+值 三元"));
                }
                let ap = self.property_expr(&n.children[0])?;
                let ap_pred = named_of(&ap, n)?;
                let s = self.annotation_subject(&n.children[1])?;
                let v = if n.children[2].name == "Literal" {
                    self.literal(&n.children[2])?
                } else {
                    self.annotation_subject(&n.children[2])?
                };
                self.emit(s, &ap_pred, v);
                Ok(())
            }
            "Annotation" => Err(err_node(
                n,
                "公理级嵌套 Annotation 不支持（公理注解 reification 映射属原文外面，fail-closed）",
            )),
            other => Err(err_node(n, format!("不识别公理元素 <{other}>"))),
        }
    }

    /// 注解主语/值：个体元素 / Literal / 带 IRI 属性的实体元素
    fn annotation_subject(&mut self, n: &XNode) -> Result<Term, OwlSyntaxError> {
        match n.name.as_str() {
            "NamedIndividual" | "AnonymousIndividual" => self.individual(n),
            "Literal" => self.literal(n),
            // IRI/AbbreviatedIRI 元素：IRI 在文本内容（规范形态；批 CE-A2
            // 残留仅认属性承载——主会话核验补齐，owl141 红步）
            "IRI" => Ok(Term::NamedNode(NamedNode::new(n.text.trim().to_string()))),
            "AbbreviatedIRI" => {
                let text = n.text.trim();
                let resolved = self
                    .prefixes
                    .iter()
                    .find_map(|(pfx, base)| {
                        text.strip_prefix(format!("{pfx}:").as_str())
                            .map(|local| format!("{base}{local}"))
                    })
                    .ok_or_else(|| err_node(n, format!("AbbreviatedIRI 前缀未声明: {text}")))?;
                Ok(Term::NamedNode(NamedNode::new(resolved)))
            }
            _ => {
                if attr(n, "IRI").is_some() || attr(n, "abbreviatedIRI").is_some() {
                    Ok(Term::NamedNode(self.resolve_iri(n)?))
                } else {
                    Err(err_node(n, format!("注解主语/值位不识别元素 <{}>", n.name)))
                }
            }
        }
    }

    /// Ontology 根级注解（<Annotation><AnnotationProperty/><Literal/>…）
    fn parse_annotation(&mut self, n: &XNode, host: &Term) -> Result<(), OwlSyntaxError> {
        if n.children.len() != 2 {
            return Err(err_node(n, "Annotation 须为 属性+值 二元"));
        }
        let ap = self.property_expr(&n.children[0])?;
        let ap_pred = named_of(&ap, n)?;
        let v = if n.children[1].name == "Literal" {
            self.literal(&n.children[1])?
        } else {
            self.annotation_subject(&n.children[1])?
        };
        self.emit(host.clone(), &ap_pred, v);
        Ok(())
    }
}

fn named_of(t: &Term, n: &XNode) -> Result<String, OwlSyntaxError> {
    match t {
        Term::NamedNode(nn2) => Ok(nn2.0.clone()),
        _ => Err(err_node(n, "注解/谓语位须为命名属性 IRI")),
    }
}

fn only_child(n: &XNode) -> Result<&XNode, OwlSyntaxError> {
    if n.children.len() == 1 {
        Ok(&n.children[0])
    } else {
        Err(err_node(
            n,
            format!("<{}> 须恰一子元素，实见 {}", n.name, n.children.len()),
        ))
    }
}

fn two(n: &XNode) -> Result<(&XNode, &XNode), OwlSyntaxError> {
    if n.children.len() == 2 {
        Ok((&n.children[0], &n.children[1]))
    } else {
        Err(err_node(
            n,
            format!("<{}> 须恰二子元素，实见 {}", n.name, n.children.len()),
        ))
    }
}

fn bool_lit(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: if b { "true" } else { "false" }.to_string(),
        datatype: Some(nn(format!("{XSD}boolean"))),
        lang: None,
        dir: None,
    })
}
