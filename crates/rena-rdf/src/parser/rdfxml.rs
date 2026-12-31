//! RDF/XML 解析器（quick-xml 事件流 striping 状态机，批 C T4）
//!
//! 核心：node 元素 ↔ property 元素交替（striping）；
//! 属性 as attribute 展开；rdf:li 计数序号化；parseType=Literal 抓子树原文。
//! RDF 1.2 三面（批 T T9 / ADR-T9，Debt #69 接入）：
//! - rdf:annotation / rdf:annotationNodeID 属性 → 主语句 + reifier rdf:reifies <<(s p o)>>
//!   （不随 rdf:version 门控——RDF 1.2 XML 注解面独立生效；rdf:ID reification 同轮转正
//!   实现〔四件 quad 组，reifier = 基址#id〕，与 annotation 可组合，an-reif-01 语义锚）；
//! - its:dir + xml:lang + rdf:version="1.2" 三者同域 → 字面量 base direction（dir-01~06）；
//! - rdf:parseType="Triple" → Term::Triple 宾语（rdf:version 门控：无版本静默摘除〔tt-01〕、
//!   1.2-basic fail-closed 拒收；内容须恰描述一条三元组〔tt-07 空/tt-08 多 = 负例〕）；
//! - rdf:version 属性白名单校验（ADR-T6 同口径：未知值 fail-closed）。
//!
//! 裁剪豁免（批 C 决策 D3 同款豁免台账）：
//! - rdf:bagID reification 忽略（RDF 1.2 已废止）；
//!   parseType="Collection" 已随批 T T9 转正（an-15/16 语义锚：成员 node 元素序列
//!   → rdf:List first/rest 链 + 尾 nil；空集合 → 对象 rdf:nil）；
//! - XMLLiteral 不做规范 canonicalization（逐事件重组，命名空间声明不规范化）；
//! - xml:base 只取最近一层（不做逐层相对拼接）。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{BaseDir, Literal, NamedNode, Quad, Term};
use crate::triple_term::TripleTerm;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashMap;
use std::sync::Arc;

pub struct RdfXmlParser;

/// RDF 命名空间
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// rdf:XMLLiteral 数据类型 IRI
const XML_LITERAL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral";
/// ITS 命名空间（RDF 1.2 XML its:dir/its:version 作用域属性）
const ITS: &str = "http://www.w3.org/2005/11/its";

impl RdfParser for RdfXmlParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse_with_base(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let mut out = Vec::new();
        match parse_doc(&text, base) {
            Ok(quads) => out.extend(quads.into_iter().map(Ok)),
            Err(e) => {
                // 文档级错误产出单个错误 Item（XML 事件流遇错无法安全续传，部分产出丢弃）
                out.push(Err(e));
            }
        }
        Box::new(out.into_iter())
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::RdfXml
    }
}

/// 词法作用域：命名空间前缀映射 + 默认命名空间 + xml:lang + xml:base
/// （随元素栈压/弹，修正设计稿不弹栈 bug）
#[derive(Clone, Default)]
struct Scope {
    ns: HashMap<String, String>,
    /// 默认命名空间（xmlns="..." 声明，无前缀）；RDF/XML 允许 bare 元素名走默认命名空间
    default_ns: Option<String>,
    lang: Option<String>,
    base: Option<String>,
    /// 批 T ADR-T9：its:dir 作用域值（"ltr"/"rtl"，收集时白名单校验）
    dir: Option<String>,
    /// 批 T ADR-T9：rdf:version 作用域版本 profile（收集时经 check_version_value
    /// 白名单校验——未知值 fail-closed；ADR-T6 同口径）
    rdf_version: Option<super::VersionProfile>,
}

impl Scope {
    /// QName → 完整 IRI。
    /// - 带前缀（pfx:local）：前缀必须在作用域内声明
    /// - 无前缀（bare local）：走默认命名空间（RDF/XML 规范允许 xmlns="..." 声明默认命名空间，
    ///   bare 元素如 `<Seq>` `<RDF>` 展开为默认命名空间 + local）；无默认命名空间返回 None
    fn expand(&self, qname: &str) -> Option<String> {
        match qname.split_once(':') {
            Some((pfx, local)) => self.ns.get(pfx).map(|b| format!("{b}{local}")),
            None => self.default_ns.as_ref().map(|b| format!("{b}{qname}")),
        }
    }
}

/// 元素帧栈：striping 状态机的核心
enum Frame {
    /// rdf:RDF 根
    Root,
    /// node 元素（typed node / rdf:Description / parseType=Resource 的隐式 bnode）
    Node { subj: Term, li: u32 },
    /// property 元素（等待字面量文本或嵌套 node）
    Prop {
        subj: Term,
        pred: String,
        datatype: Option<NamedNode>,
        lang: Option<String>,
        /// 批 T ADR-T9：元素起始处冻结的 base direction（dir 三条件在 handle_prop 判定）
        dir: Option<BaseDir>,
        text: String,
        /// 是否已含嵌套 node 元素（含嵌套则文本按 striping 规则忽略）
        nested: bool,
        /// 批 T ADR-T9：rdf:annotation/annotationNodeID 解析后的 reifier 项
        annotation: Option<Term>,
        /// 批 T ADR-T9：rdf:ID 解析后的 reifier 项（基址#id 在元素作用域预解析）
        id_reifier: Option<Term>,
    },
    /// 批 T ADR-T9：parseType="Collection" 捕获帧——成员 node 元素主语顺序入 cells，
    /// 闭合时展开 rdf:List first/rest 链（an-15/16 语义锚）
    Collection {
        subj: Term,
        pred: String,
        annotation: Option<Term>,
        id_reifier: Option<Term>,
        cells: Vec<Term>,
    },
    /// 批 T ADR-T9：parseType="Triple" 捕获帧——内容 quad 先入 st.quads，
    /// 闭合时自 mark 起回收，须恰为一条三元组（tt-07 零条/tt-08 多条 = 负例）
    TripleCapture {
        subj: Term,
        pred: String,
        annotation: Option<Term>,
        id_reifier: Option<Term>,
        /// 捕获起点（st.quads 长度）
        mark: usize,
    },
}

struct State {
    quads: Vec<Quad>,
    bnode_seq: u64,
    /// 批 T ADR-T5：文档级 bnode 会话序号（跨次解析标签不相交）
    bnode_session: u64,
    frames: Vec<Frame>,
    scopes: Vec<Scope>,
}

impl State {
    fn fresh(&mut self) -> Term {
        self.bnode_seq += 1;
        Term::BlankNode(super::scope_bnode_label(
            self.bnode_session,
            &format!("rx{}", self.bnode_seq),
        ))
    }

    /// nodeID 标签 bnode：同文档同标签同一节点，跨文档不相交
    fn scoped_node_id(&self, n: &str) -> Term {
        Term::BlankNode(super::scope_bnode_label(self.bnode_session, n))
    }

    fn emit(&mut self, s: Term, p: String, o: Term) {
        self.quads.push(Quad {
            g: None,
            s,
            p: NamedNode(p),
            o,
        });
    }

    fn scope(&self) -> &Scope {
        self.scopes.last().expect("scope 栈与元素栈同深")
    }

    /// 批 T ADR-T9：base direction 三条件同域判定——当前作用域有 xml:lang +
    /// its:dir + rdf:version（1.2 任档）时置位（dir-01~06 语义锚：its:version
    /// 无关〔dir-03〕、无 xml:lang 则不携 dir〔dir-06〕、无 rdf:version 不生效〔dir-02〕）
    fn scoped_dir(&self, has_lang: bool) -> Option<BaseDir> {
        if !has_lang || self.scope().rdf_version.is_none() {
            return None;
        }
        match self.scope().dir.as_deref() {
            Some("ltr") => Some(BaseDir::Ltr),
            Some("rtl") => Some(BaseDir::Rtl),
            _ => None,
        }
    }
}

/// 批 T ADR-T9：主语句 (s,p,o) 发出后附着注解/reification——
/// annotation → reifier rdf:reifies <<(s p o)>>；rdf:ID → reification 四件组
///（reifier rdf:type rdf:Statement / subject / predicate / object，an-reif-01 组合锚）
fn emit_adornments(
    st: &mut State,
    s: &Term,
    p: &str,
    o: &Term,
    ann: &Option<Term>,
    idr: &Option<Term>,
) {
    if let Some(r) = ann {
        st.emit(
            r.clone(),
            format!("{RDF}reifies"),
            Term::Triple(Arc::new(TripleTerm::new(
                s.clone(),
                NamedNode(p.to_string()),
                o.clone(),
            ))),
        );
    }
    if let Some(r) = idr {
        st.emit(
            r.clone(),
            format!("{RDF}type"),
            Term::NamedNode(NamedNode::new(format!("{RDF}Statement"))),
        );
        st.emit(r.clone(), format!("{RDF}subject"), s.clone());
        st.emit(
            r.clone(),
            format!("{RDF}predicate"),
            Term::NamedNode(NamedNode::new(p.to_string())),
        );
        st.emit(r.clone(), format!("{RDF}object"), o.clone());
    }
}

/// 属性分类结果
#[derive(Default)]
struct Attrs {
    about: Option<String>,
    node_id: Option<String>,
    resource: Option<String>,
    datatype: Option<String>,
    parse_type: Option<String>,
    /// 批 T ADR-T9：rdf:annotation（IRI reifier，原始词法——用处在元素作用域解析）
    annotation: Option<String>,
    /// 批 T ADR-T9：rdf:annotationNodeID（bnode reifier 标签，会话域化同 nodeID）
    annotation_node_id: Option<String>,
    /// 批 T ADR-T9：rdf:ID（reification 四件组触发；NCName 白名单校验）
    id: Option<String>,
    /// 属性 as attribute（已展开谓语 IRI → 值；rdf:type 也在此列，展开为 {RDF}type）
    props: Vec<(String, String)>,
}

/// NCName 词法校验（rdf:ID 用；简化口径：首字符字母/下划线，后续字母/数字/.-_，
/// 不含冒号——NCName 核心约束即无冒号 + 起始字符合法）
fn is_ncname(v: &str) -> bool {
    let mut cs = v.chars();
    match cs.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    cs.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn err0(kind: impl Into<String>) -> RdfError {
    RdfError::Parse {
        line: 0,
        col: 0,
        kind: kind.into(),
    }
}

fn err_at(text: &str, pos: u64, kind: impl Into<String>) -> RdfError {
    let pos = pos as usize;
    let upto = &text[..pos.min(text.len())];
    let line = upto.matches('\n').count() + 1;
    let col = upto.rsplit('\n').next().map_or(0, |l| l.len()) + 1;
    RdfError::Parse {
        line,
        col,
        kind: kind.into(),
    }
}

/// 相对 IRI 解析：绝对形式（RFC 3986 scheme，含 `mailto:`/`tel:` 无 `//` 形态——
/// 批 J T5 基址子项修正，判定口径与 turtle.rs is_absolute_iri 一致）原样；
/// 否则拼最近 xml:base（无 base 原样保留）
fn resolve(scope: &Scope, iri: &str) -> String {
    if super::turtle::is_absolute_iri(iri) {
        iri.to_string()
    } else if let Some(base) = &scope.base {
        format!("{base}{iri}")
    } else {
        iri.to_string()
    }
}

/// 收集属性：xmlns 声明并入新作用域；rdf:*/xml:* 结构属性分类；其余为属性 as attribute
fn collect_attrs(
    e: &BytesStart,
    scope: &mut Scope,
    structural: &mut Attrs,
) -> Result<(), RdfError> {
    for a in e.attributes() {
        let a = a.map_err(|e| err0(format!("xml attr: {e}")))?;
        let k = a.key.as_ref().to_string();
        let v = a
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|e| err0(format!("xml attr unescape: {e}")))?
            .into_owned();
        if k == "xmlns" {
            // 默认命名空间：RDF/XML 允许 bare 元素名（如 <Seq> <RDF>）走默认命名空间
            scope.default_ns = Some(v);
            continue;
        }
        if let Some(pfx) = k.strip_prefix("xmlns:") {
            scope.ns.insert(pfx.to_string(), v);
            continue;
        }
        match k.as_str() {
            "xml:lang" => scope.lang = Some(v),
            "xml:base" => scope.base = Some(v),
            _ => {
                let iri = scope
                    .expand(&k)
                    .ok_or_else(|| err0(format!("属性前缀未声明: {k}")))?;
                match iri.as_str() {
                    i if i == format!("{RDF}about") => structural.about = Some(v),
                    i if i == format!("{RDF}nodeID") => structural.node_id = Some(v),
                    i if i == format!("{RDF}resource") => structural.resource = Some(v),
                    i if i == format!("{RDF}datatype") => structural.datatype = Some(v),
                    i if i == format!("{RDF}parseType") => structural.parse_type = Some(v),
                    // 批 T ADR-T9：rdf:version 白名单校验（ADR-T6 同口径 fail-closed）
                    i if i == format!("{RDF}version") => {
                        scope.rdf_version = Some(
                            super::check_version_value(&v)
                                .ok_or_else(|| err0(format!("未知 rdf:version 值: {v:?}")))?,
                        );
                    }
                    i if i == format!("{RDF}annotation") => structural.annotation = Some(v),
                    i if i == format!("{RDF}annotationNodeID") => {
                        structural.annotation_node_id = Some(v)
                    }
                    // 批 T ADR-T9：rdf:ID 转正——NCName 校验（fail-closed）+ reification
                    i if i == format!("{RDF}ID") => {
                        if !is_ncname(&v) {
                            return Err(err0(format!("rdf:ID 非法 NCName: {v:?}")));
                        }
                        structural.id = Some(v);
                    }
                    i if i == format!("{RDF}bagID") => {
                        // 裁剪：RDF 1.2 已废止，豁免台账
                    }
                    // 批 T ADR-T9：its:dir 作用域属性（ltr/rtl 白名单 fail-closed）；
                    // its:version 识别但无语义（dir-03 实证：不参与 dir 判定）
                    i if i == format!("{ITS}dir") => match v.as_str() {
                        "ltr" | "rtl" => scope.dir = Some(v),
                        _ => return Err(err0(format!("its:dir 非法值: {v:?}"))),
                    },
                    i if i == format!("{ITS}version") => {}
                    _ => structural.props.push((iri, v)),
                }
            }
        }
    }
    Ok(())
}

/// 属性 as attribute 展开为三元组（rdf:type 值为 IRI；rdf:li 值用节点 li 计数；其余纯字面量）
fn emit_attr_props(st: &mut State, subj: &Term, props: &[(String, String)], li: &mut u32) {
    for (p, v) in props {
        let (pred, obj) = if *p == format!("{RDF}type") {
            (
                p.clone(),
                Term::NamedNode(NamedNode::new(resolve(st.scope(), v))),
            )
        } else if *p == format!("{RDF}li") {
            *li += 1;
            (
                format!("{RDF}_{li}"),
                Term::Literal(Literal {
                    lexical: v.clone(),
                    datatype: None,
                    lang: st.scope().lang.clone(),
                    dir: st.scoped_dir(st.scope().lang.is_some()),
                }),
            )
        } else {
            (
                p.clone(),
                Term::Literal(Literal {
                    lexical: v.clone(),
                    datatype: None,
                    lang: st.scope().lang.clone(),
                    dir: st.scoped_dir(st.scope().lang.is_some()),
                }),
            )
        };
        st.emit(subj.clone(), pred, obj);
    }
}

/// node 元素处理：确定主语 + typed node 的 rdf:type + 属性 as attribute + 嵌套挂边
fn handle_node(st: &mut State, name_iri: &str, attrs: Attrs, empty: bool) -> Result<(), RdfError> {
    // 批 T ADR-T9：rdf:annotation/rdf:ID 仅注解语句（property 元素），node 元素出现即拒
    if attrs.annotation.is_some() || attrs.annotation_node_id.is_some() || attrs.id.is_some() {
        return Err(err0(
            "rdf:annotation/annotationNodeID/ID 仅允许 property 元素",
        ));
    }
    let subj = match (&attrs.about, &attrs.node_id) {
        (Some(a), _) => Term::NamedNode(NamedNode::new(resolve(st.scope(), a))),
        (_, Some(n)) => st.scoped_node_id(n),
        _ => st.fresh(),
    };
    if name_iri != format!("{RDF}Description") {
        st.emit(
            subj.clone(),
            format!("{RDF}type"),
            Term::NamedNode(NamedNode::new(name_iri.to_string())),
        );
    }
    let mut li = 0u32;
    emit_attr_props(st, &subj, &attrs.props, &mut li);
    // 嵌套 node：由父 property 帧挂边（先取值再放借用，避免 frames 借用冲突）
    // 批 T ADR-T9：父 Prop 帧的 annotation/id 附着随嵌套挂边语句一并发出（an-10 锚）
    let link = match st.frames.last_mut() {
        Some(Frame::Prop {
            subj: ps,
            pred,
            annotation,
            id_reifier,
            ..
        }) => Some((
            ps.clone(),
            pred.clone(),
            annotation.clone(),
            id_reifier.clone(),
        )),
        _ => None,
    };
    if let Some((ps, pred, ann, idr)) = link {
        st.emit(ps.clone(), pred.clone(), subj.clone());
        emit_adornments(st, &ps, &pred, &subj, &ann, &idr);
        if let Some(Frame::Prop { nested, .. }) = st.frames.last_mut() {
            *nested = true;
        }
    } else if let Some(Frame::Collection { cells, .. }) = st.frames.last_mut() {
        cells.push(subj.clone());
    }
    if !empty {
        st.frames.push(Frame::Node { subj, li });
    }
    Ok(())
}

/// property 元素处理：rdf:li 序号化 / parseType / rdf:resource 空属性元素 / 内容等待
fn handle_prop(
    st: &mut State,
    rdr: &mut Reader<&[u8]>,
    text: &str,
    name_iri: &str,
    attrs: Attrs,
    empty: bool,
) -> Result<(), RdfError> {
    let Some(Frame::Node { subj, li }) = st.frames.last_mut() else {
        return Err(err0("property 元素的父帧必须是 node 元素"));
    };
    let pred = if name_iri == format!("{RDF}li") {
        *li += 1;
        format!("{RDF}_{li}")
    } else {
        name_iri.to_string()
    };
    let subj = subj.clone();
    // 批 T ADR-T9：annotation/id reifier 在元素作用域预解析（End 时作用域已弹，
    // 基址解析必须在此处完成）；annotation 与 annotationNodeID 互斥 fail-closed
    if attrs.annotation.is_some() && attrs.annotation_node_id.is_some() {
        return Err(err0("rdf:annotation 与 rdf:annotationNodeID 互斥"));
    }
    let annotation = match (&attrs.annotation, &attrs.annotation_node_id) {
        (Some(a), _) => Some(Term::NamedNode(NamedNode::new(resolve(st.scope(), a)))),
        (_, Some(n)) => Some(st.scoped_node_id(n)),
        _ => None,
    };
    let id_reifier = attrs
        .id
        .as_ref()
        .map(|i| Term::NamedNode(NamedNode::new(resolve(st.scope(), &format!("#{i}")))));
    match attrs.parse_type.as_deref() {
        Some("Literal") => {
            let inner = if empty {
                String::new()
            } else {
                read_inner_xml(rdr, text)?
            };
            st.emit(
                subj.clone(),
                pred.clone(),
                Term::Literal(Literal {
                    lexical: inner,
                    datatype: Some(NamedNode::new(XML_LITERAL)),
                    lang: None,
                    dir: None,
                }),
            );
            let o = st.quads.last().expect("刚发出").o.clone();
            emit_adornments(st, &subj, &pred, &o, &annotation, &id_reifier);
            return Ok(());
        }
        Some("Resource") => {
            // 隐式 bnode 节点：属性 as attribute 挂到该 bnode，子元素成为其 property
            let b = st.fresh();
            st.emit(subj.clone(), pred.clone(), b.clone());
            emit_adornments(st, &subj, &pred, &b, &annotation, &id_reifier);
            let mut li2 = 0u32;
            emit_attr_props(st, &b, &attrs.props, &mut li2);
            if !empty {
                st.frames.push(Frame::Node { subj: b, li: li2 });
            }
            return Ok(());
        }
        // 批 T ADR-T9（Debt #69 tt 族）：rdf:version 门控——无版本静默摘除子树
        //（tt-01 语义锚：整句不产）；1.2-basic fail-closed（Basic = 无 triple term 子集）；
        // Full → TripleCapture 捕获帧（内容须恰一条三元组，tt-07/tt-08 负例）
        Some("Triple") => {
            match st.scope().rdf_version {
                None => {
                    if !empty {
                        skip_subtree(rdr, text)?;
                    }
                    return Ok(());
                }
                Some(super::VersionProfile::Basic) => {
                    return Err(err0(
                        "parseType=Triple not allowed in RDF 1.2 Basic (rdf:version=\"1.2-basic\")",
                    ));
                }
                Some(super::VersionProfile::Full) => {}
            }
            if empty {
                return Err(err0(
                    "parseType=Triple 内容须恰描述一条三元组（空内容零条）",
                ));
            }
            st.frames.push(Frame::TripleCapture {
                subj,
                pred,
                annotation,
                id_reifier,
                mark: st.quads.len(),
            });
            return Ok(());
        }
        // 批 T ADR-T9：parseType=Collection 转正——Collection 捕获帧；空元素 → rdf:nil
        Some("Collection") => {
            if empty {
                let obj = Term::NamedNode(NamedNode::new(format!("{RDF}nil")));
                st.emit(subj.clone(), pred.clone(), obj.clone());
                emit_adornments(st, &subj, &pred, &obj, &annotation, &id_reifier);
                return Ok(());
            }
            st.frames.push(Frame::Collection {
                subj,
                pred,
                annotation,
                id_reifier,
                cells: Vec::new(),
            });
            return Ok(());
        }
        Some(other) => return Err(err0(format!("未知 parseType: {other}"))),
        None => {}
    }
    // rdf:resource：对象为该 IRI；额外属性（property attribute）描述该对象本身
    // （RDF/XML 规范 [6.17]：rdf:resource 上的 property attribute 挂到 resource 对象，
    //   非新 bnode——修正原实现误挂 bnode 的 bug，覆盖 rdfms-not-id-and-resource-attr-test002）
    if let Some(r) = &attrs.resource {
        let obj = Term::NamedNode(NamedNode::new(resolve(st.scope(), r)));
        st.emit(subj.clone(), pred.clone(), obj.clone());
        emit_adornments(st, &subj, &pred, &obj, &annotation, &id_reifier);
        let mut dummy = 0u32;
        emit_attr_props(st, &obj, &attrs.props, &mut dummy);
        return Ok(());
    }
    if let Some(n) = &attrs.node_id {
        let obj = st.scoped_node_id(n);
        st.emit(subj.clone(), pred.clone(), obj.clone());
        emit_adornments(st, &subj, &pred, &obj, &annotation, &id_reifier);
        let mut dummy = 0u32;
        emit_attr_props(st, &obj, &attrs.props, &mut dummy);
        return Ok(());
    }
    let datatype = attrs
        .datatype
        .map(|d| NamedNode::new(resolve(st.scope(), &d)));
    // RDF 1.1 数据模型：lang 与 datatype 互斥（language-tagged string 的 datatype 恒为
    // rdf:langString，不可再携其他 datatype）。RDF/XML 惯例 datatype 优先：
    // rdf:datatype 存在时丢弃词法作用域的 xml:lang，避免产出 lang+datatype 同现的非法 Literal。
    // 互斥判定须先于 #债36 归一（xsd:string 亦属 datatype 优先，不因其归一为 None 而放行 xml:lang）。
    let lang = if datatype.is_some() {
        None
    } else {
        st.scope().lang.clone()
    };
    // 批 T ADR-T9：dir 三条件在元素起始处冻结（End 时作用域已弹）
    let dir = st.scoped_dir(lang.is_some());
    // #债36：xsd:string 摄入归一为 simple literal（RDF 1.1 §3.3 plain ≡ xsd:string）
    let datatype = crate::term::normalize_datatype(datatype);
    // 有 property attribute（attrs.props 非空）但无 resource/nodeID/parseType：
    // 对象为隐式 bnode，属性挂 bnode（RDF/XML [6.12] 末支，覆盖
    // rdfms-empty-property-elements-test015）。无属性的空元素 → 空字面量；
    // 无属性的非空元素 → 走 Prop 帧收字面量文本。
    if !attrs.props.is_empty() {
        let b = st.fresh();
        st.emit(subj.clone(), pred.clone(), b.clone());
        emit_adornments(st, &subj, &pred, &b, &annotation, &id_reifier);
        let mut li2 = 0u32;
        emit_attr_props(st, &b, &attrs.props, &mut li2);
        return Ok(());
    }
    if empty {
        // 无属性空 property 元素 → 空字面量
        let obj = Term::Literal(Literal {
            lexical: String::new(),
            datatype,
            lang,
            dir,
        });
        st.emit(subj.clone(), pred.clone(), obj.clone());
        emit_adornments(st, &subj, &pred, &obj, &annotation, &id_reifier);
        return Ok(());
    }
    st.frames.push(Frame::Prop {
        subj,
        pred,
        datatype,
        lang,
        dir,
        text: String::new(),
        nested: false,
        annotation,
        id_reifier,
    });
    Ok(())
}

fn parse_doc(text: &str, doc_base: Option<&str>) -> Result<Vec<Quad>, RdfError> {
    let mut rdr = Reader::from_str(text);
    let mut scope0 = Scope::default();
    // 基址注入（批 J T5 M-4）：文档内 `rdf:resource=""` 空 IRI / 相对 IRI 解析为
    // 文档基址（w3c 套件 runner 以数据文档路径为 base；xml:base 属性仍就近覆盖）
    if let Some(b) = doc_base {
        scope0.base = Some(b.to_string());
    }
    let mut st = State {
        quads: Vec::new(),
        bnode_seq: 0,
        bnode_session: super::next_bnode_session(),
        frames: Vec::new(),
        scopes: vec![scope0],
    };
    loop {
        match rdr.read_event() {
            Ok(Event::Start(e)) => handle_element(&mut st, &mut rdr, text, &e, false)?,
            Ok(Event::Empty(e)) => handle_element(&mut st, &mut rdr, text, &e, true)?,
            Ok(Event::Text(t)) => {
                if let Some(Frame::Prop {
                    text: txt, nested, ..
                }) = st.frames.last_mut()
                {
                    if !*nested {
                        txt.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0));
                    }
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(Frame::Prop {
                    text: txt, nested, ..
                }) = st.frames.last_mut()
                {
                    if !*nested {
                        let resolved = super::resolve_xml_general_ref(&r)
                            .map_err(|e| err_at(text, rdr.buffer_position(), e))?;
                        txt.push_str(&resolved);
                    }
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(Frame::Prop {
                    text: txt, nested, ..
                }) = st.frames.last_mut()
                {
                    if !*nested {
                        txt.push_str(t.as_ref());
                    }
                }
            }
            Ok(Event::End(_)) => {
                st.scopes.pop();
                match st.frames.pop() {
                    Some(Frame::Prop {
                        subj,
                        pred,
                        datatype,
                        lang,
                        dir,
                        text,
                        nested,
                        annotation,
                        id_reifier,
                    }) => {
                        if !nested {
                            st.emit(
                                subj.clone(),
                                pred.clone(),
                                Term::Literal(Literal {
                                    lexical: text.trim().to_string(),
                                    datatype,
                                    lang,
                                    dir,
                                }),
                            );
                            let o = st.quads.last().expect("刚发出").o.clone();
                            emit_adornments(&mut st, &subj, &pred, &o, &annotation, &id_reifier);
                        }
                    }
                    // 批 T ADR-T9：parseType=Triple 闭合——自 mark 回收内容 quad，
                    // 须恰为一条三元组（tt-07 零条/tt-08 多条 fail-closed）
                    Some(Frame::TripleCapture {
                        subj,
                        pred,
                        annotation,
                        id_reifier,
                        mark,
                    }) => {
                        let drained: Vec<Quad> = st.quads.drain(mark..).collect();
                        if drained.len() != 1 {
                            return Err(err0(format!(
                                "parseType=Triple 内容须恰描述一条三元组（实得 {}）",
                                drained.len()
                            )));
                        }
                        let inner = drained.into_iter().next().expect("len==1");
                        let obj =
                            Term::Triple(Arc::new(TripleTerm::new(inner.s, inner.p, inner.o)));
                        st.emit(subj.clone(), pred.clone(), obj.clone());
                        emit_adornments(&mut st, &subj, &pred, &obj, &annotation, &id_reifier);
                    }
                    // 批 T ADR-T9：Collection 闭合——成员序列展开 first/rest 链，
                    // 主语句 (subj, pred, 头单元)；空成员 → rdf:nil（防御：empty 已前置处理）
                    Some(Frame::Collection {
                        subj,
                        pred,
                        annotation,
                        id_reifier,
                        cells,
                    }) => {
                        let nil = || Term::NamedNode(NamedNode::new(format!("{RDF}nil")));
                        if cells.is_empty() {
                            let obj = nil();
                            st.emit(subj.clone(), pred.clone(), obj.clone());
                            emit_adornments(&mut st, &subj, &pred, &obj, &annotation, &id_reifier);
                        } else {
                            let heads: Vec<Term> = cells.iter().map(|_| st.fresh()).collect();
                            for (i, member) in cells.iter().enumerate() {
                                st.emit(heads[i].clone(), format!("{RDF}first"), member.clone());
                                let nxt = if i + 1 < cells.len() {
                                    heads[i + 1].clone()
                                } else {
                                    nil()
                                };
                                st.emit(heads[i].clone(), format!("{RDF}rest"), nxt);
                            }
                            let head = heads[0].clone();
                            st.emit(subj.clone(), pred.clone(), head.clone());
                            emit_adornments(&mut st, &subj, &pred, &head, &annotation, &id_reifier);
                        }
                    }
                    Some(Frame::Root) => break,
                    Some(Frame::Node { .. }) => {}
                    None => return Err(err0("元素闭合与栈不匹配")),
                }
            }
            Ok(Event::Eof) => {
                if st.frames.is_empty() {
                    break;
                }
                return Err(err0("XML 不闭合（EOF 时元素栈非空）"));
            }
            Err(e) => return Err(err_at(text, rdr.buffer_position(), format!("xml: {e}"))),
            _ => {} // Decl / Comment / PI / DocType 忽略
        }
    }
    Ok(st.quads)
}

/// Start/Empty 统一入口：建作用域 → 分类属性 → 按 striping 位置分派 node/property
fn handle_element(
    st: &mut State,
    rdr: &mut Reader<&[u8]>,
    text: &str,
    e: &BytesStart,
    empty: bool,
) -> Result<(), RdfError> {
    let mut scope = st.scope().clone();
    let mut attrs = Attrs::default();
    collect_attrs(e, &mut scope, &mut attrs)?;
    let name = e.name().as_ref().to_string();
    let name_iri = scope
        .expand(&name)
        .ok_or_else(|| err0(format!("元素名前缀未声明: {name}")))?;
    // rdf:RDF 根（仅允许出现在最顶层）
    if name_iri == format!("{RDF}RDF") {
        if !st.frames.is_empty() {
            return Err(err0("rdf:RDF 不允许嵌套出现"));
        }
        if !empty {
            st.frames.push(Frame::Root);
            st.scopes.push(scope);
        }
        return Ok(());
    }
    // striping：父帧为 Root/Prop（或裸文档顶层）→ node 元素；父帧为 Node → property 元素
    let is_node = matches!(
        st.frames.last(),
        None | Some(Frame::Root)
            | Some(Frame::Prop { .. })
            | Some(Frame::TripleCapture { .. })
            | Some(Frame::Collection { .. })
    );
    // Empty 元素不压栈：临时换入新作用域，处理完恢复快照（修正设计稿 ns 跨兄弟泄漏 bug）
    let saved = if empty {
        Some(std::mem::replace(
            st.scopes.last_mut().expect("scope 栈非空"),
            scope,
        ))
    } else {
        st.scopes.push(scope);
        None
    };
    let r = if is_node {
        handle_node(st, &name_iri, attrs, empty)
    } else {
        handle_prop(st, rdr, text, &name_iri, attrs, empty)
    };
    if let Some(prev) = saved {
        *st.scopes.last_mut().expect("scope 栈非空") = prev;
    }
    r
}

/// 批 T ADR-T9：parseType=Triple 无 rdf:version 门控未开——静默消费子树至配对闭合
///（tt-01 语义锚：语句整株摘除，不产任何 quad、不报错）
fn skip_subtree(rdr: &mut Reader<&[u8]>, text: &str) -> Result<(), RdfError> {
    let mut depth = 1usize;
    loop {
        match rdr.read_event() {
            Ok(Event::Start(_)) => depth += 1,
            Ok(Event::End(_)) => {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            Ok(Event::Eof) => return Err(err0("parseType=Triple 摘除路径内遇 EOF")),
            Err(e) => return Err(err_at(text, rdr.buffer_position(), format!("xml: {e}"))),
            _ => {}
        }
    }
}

/// parseType=Literal：抓配对深度内的原始 XML 文本（简化重组，canonicalization 豁免）
fn read_inner_xml(rdr: &mut Reader<&[u8]>, text: &str) -> Result<String, RdfError> {
    let mut depth = 1usize;
    let mut out = String::new();
    loop {
        match rdr.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                out.push('<');
                out.push_str(e.name().as_ref());
                write_attrs(&e, &mut out);
                out.push('>');
            }
            Ok(Event::Empty(e)) => {
                // 批 T ADR-T9：空元素展开为起止对（C14N 最小步，rdfxml12 an-13/14 锚）
                let name = e.name().as_ref().to_string();
                out.push('<');
                out.push_str(&name);
                write_attrs(&e, &mut out);
                out.push('>');
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
            }
            Ok(Event::End(e)) => {
                depth -= 1;
                if depth == 0 {
                    return Ok(out);
                }
                out.push_str("</");
                out.push_str(e.name().as_ref());
                out.push('>');
            }
            Ok(Event::Text(t)) => out.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) => {
                out.push('&');
                out.push_str(r.as_ref());
                out.push(';');
            }
            Ok(Event::CData(t)) => {
                out.push_str("<![CDATA[");
                out.push_str(t.as_ref());
                out.push_str("]]>");
            }
            Ok(Event::Eof) => return Err(err0("parseType=Literal 内遇 EOF")),
            Err(e) => return Err(err_at(text, rdr.buffer_position(), format!("xml: {e}"))),
            _ => {}
        }
    }
}

fn write_attrs(e: &BytesStart, out: &mut String) {
    for a in e.attributes().flatten() {
        out.push(' ');
        out.push_str(a.key.as_ref());
        out.push_str("=\"");
        out.push_str(&a.value);
        out.push('"');
    }
}
