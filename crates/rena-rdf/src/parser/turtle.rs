//! Turtle 全规格解析器（RDF 1.1：指令两式、`a`、`;`/`,`、`[]`、`()`、字面量全形态、
//! `_:label`、PN_LOCAL 转义、@base 相对 IRI 解析）
//!
//! 递归下降，token 流来自 `lexer.rs`。`TurtleDoc` 状态机同时被 TriG（T3）
//! 与 Turtle-star（T7）复用——嵌套结构产出的 quad 经 `pending` 缓冲在语句边界冲刷，
//! T3 图块分支与 T7 `<< >>` 分支已留扩展位（`cur_graph` / `star` / `quoted_triple`）。

use super::lexer::{Lexer, Tok};
use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};
use std::collections::HashMap;

pub struct TurtleParser;

pub(crate) const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
pub(crate) const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// RFC 3986 绝对 IRI 判定：`scheme ":" hier-part`，scheme = ALPHA *( ALPHA / DIGIT /
/// "+" / "-" / "." )。覆盖 `http://`/`urn:`（原判定）与 `mailto:`/`tel:`/`file:` 等
/// 无 `//` 形态（批 J T5 基址子项：base 注入后误拼相对 IRI 曾破坏 add/delete-insert
/// 套件 `mailto:` 数据，修正判定后零回归）。
pub(crate) fn is_absolute_iri(iri: &str) -> bool {
    let (scheme, rest) = match iri.split_once(':') {
        Some(s) => s,
        None => return false,
    };
    if rest.starts_with("//") {
        return true;
    }
    !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
}

impl RdfParser for TurtleParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse_with_base(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = match std::str::from_utf8(reader) {
            Ok(s) => std::borrow::Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(reader),
        };
        let mut doc = TurtleDoc::new(&text);
        // 基址注入（批 J T5 M-4）：文档内 `< >` 空 IRI / 相对 IRI 解析为文档基址
        // （w3c 套件 runner 以数据文档路径为 base，图名侧 resolve_path 同源一致）
        if let Some(b) = base {
            doc.base = Some(b.to_string());
        }
        let mut out = Vec::with_capacity((reader.len() / 56).max(16));
        if let Err(e) = doc.run(&mut out) {
            out.push(Err(e));
        }
        Box::new(out.into_iter())
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::Turtle
    }
}

pub(crate) struct TurtleDoc<'a> {
    lx: Lexer<'a>,
    peeked: Option<Tok>,
    pub prefixes: HashMap<String, String>,
    pub base: Option<String>,
    bnode_seq: u64,
    /// 批 T ADR-T5（Debt #65）：解析会话序号——构造期取进程级唯一值，
    /// fresh/标签 bnode 均携 `b{session}-` 前缀（跨文档标签空间不相交）
    bnode_session: u64,
    /// 批 T ADR-T6（Debt #68）：VERSION 指令声明的 profile——
    /// Some(Basic) 时拒 tripleTerm/reifiedTriple/annotation 构造
    version_profile: Option<super::VersionProfile>,
    /// TriG 用：当前图名（Turtle 恒为 None）
    pub cur_graph: Option<NamedNode>,
    /// Turtle-star 用（T7）：是否接受 << >>
    pub star: bool,
    /// Turtle-star 用（T7）：quoted triple 嵌套深度（上限 8 防栈炸）
    qt_depth: u8,
    /// 集合 `()` / bnode 属性表 `[]` 嵌套深度（深审 C-1：输入可控递归加深点——
    /// `(`×400 即可在 tokio worker 栈溢出打挂进程，GSP /data 与 /shacl 未认证
    /// 端点中招；对称 inc/dec，超 MAX_NEST_DEPTH → Parse 错误）。
    /// TriG 复用本状态机，图块内同受保护。
    nest_depth: usize,
    /// 嵌套结构（[] / ()）产出的 quad 缓冲，语句边界冲刷
    pending: Vec<Result<Quad, RdfError>>,
}

/// 集合/bnode 属性表嵌套深度上限（深审 C-1）。
/// 取值依据（双侧实测定值）：合法侧全量 W3C 语料（conformance 目录 1145 个
/// .ttl/.trig 全量解析）峰值嵌套 = 6 层，128 留出 21 倍余量；安全侧上限须保证
/// 限深前最大递归在 2MB tokio worker / debug 测试线程栈下不溢出（与 rena-sparql
/// MAX_PARSE_DEPTH 同口径定 128——512 在 debug 构建下会先溢出后限深，形同虚设）。
pub(crate) const MAX_NEST_DEPTH: usize = 128;

impl<'a> TurtleDoc<'a> {
    pub fn new(s: &'a str) -> Self {
        Self {
            lx: Lexer::new(s),
            peeked: None,
            prefixes: HashMap::new(),
            base: None,
            bnode_seq: 0,
            bnode_session: super::next_bnode_session(),
            version_profile: None,
            cur_graph: None,
            star: false,
            qt_depth: 0,
            nest_depth: 0,
            pending: Vec::new(),
        }
    }

    pub(crate) fn err(&self, kind: impl Into<String>) -> RdfError {
        RdfError::Parse {
            line: self.lx.line,
            col: 0,
            kind: kind.into(),
        }
    }

    /// 嵌套加深点进入（深审 C-1）：计数 +1，超限回退计数后返回 Parse 错误——
    /// 回退保证错误早退路径不滞留计数（调用方见到 Err 直接 `?` 返回，不会再
    /// 配对调用 nest_leave）
    fn nest_enter(&mut self) -> Result<(), RdfError> {
        self.nest_depth += 1;
        if self.nest_depth > MAX_NEST_DEPTH {
            self.nest_depth -= 1;
            return Err(self.err(format!(
                "collection/blank-node-property-list nesting exceeds parse limit {MAX_NEST_DEPTH}"
            )));
        }
        Ok(())
    }

    /// 嵌套加深点离开：与 nest_enter 成功路径严格对称（包裹法：先收结果再 dec，
    /// 任何 `?` 早退都不泄漏计数）
    fn nest_leave(&mut self) {
        debug_assert!(self.nest_depth > 0, "nest_leave 与 nest_enter 必须配对");
        self.nest_depth -= 1;
    }

    /// quoted triple 加深点进入（与 nest_enter 同型）：计数 +1，超限回退计数后
    /// 返回 Parse 错误——回退保证错误早退路径不滞留计数
    fn qt_enter(&mut self) -> Result<(), RdfError> {
        self.qt_depth += 1;
        if self.qt_depth > 8 {
            self.qt_depth -= 1;
            return Err(self.err("quoted triple nesting > 8"));
        }
        Ok(())
    }

    /// quoted triple 加深点离开：与 qt_enter 成功路径严格对称
    fn qt_leave(&mut self) {
        debug_assert!(self.qt_depth > 0, "qt_leave 与 qt_enter 必须配对");
        self.qt_depth -= 1;
    }

    pub(crate) fn peek(&mut self) -> Result<&Tok, RdfError> {
        if self.peeked.is_none() {
            self.peeked = Some(self.lx.next_tok_with_prefixes(&self.prefixes)?);
        }
        Ok(self.peeked.as_ref().unwrap())
    }

    pub(crate) fn next(&mut self) -> Result<Tok, RdfError> {
        if let Some(t) = self.peeked.take() {
            Ok(t)
        } else {
            self.lx.next_tok_with_prefixes(&self.prefixes)
        }
    }

    fn next_raw(&mut self) -> Result<Tok, RdfError> {
        if let Some(t) = self.peeked.take() {
            Ok(t)
        } else {
            self.lx.next_tok()
        }
    }

    fn fresh_bnode(&mut self) -> Term {
        self.bnode_seq += 1;
        Term::BlankNode(super::scope_bnode_label(
            self.bnode_session,
            &format!("gen{}", self.bnode_seq),
        ))
    }

    /// 文档内标签 bnode 会话域化（批 T ADR-T5：标签 bnode 同为文档作用域——
    /// 跨文档碰撞面与匿名位同根，一并收口）
    fn scoped_bnode(&self, label: &str) -> Term {
        Term::BlankNode(super::scope_bnode_label(self.bnode_session, label))
    }

    pub(crate) fn flush(&mut self, out: &mut Vec<Result<Quad, RdfError>>) {
        out.append(&mut self.pending);
    }

    /// triples 语句（含末尾 '.' 与 pending flush）。
    /// blankNodePropertyList（`[ ... ]`）主语时后续 predicateObjectList 可省
    /// （Turtle [6]：`[ rdf:type ex:A ].` 合法——data-shapes class-002.ttl 实证，
    /// 批 F T5 首跑修复「expected iri, got Dot」误报）。
    /// 集合主语（`( ... )`）不可省——[6] 仅 blankNodePropertyList 分支允许省略，
    /// `( ex:a ).` 顶层应 Parse 错误（批 F T5 评审 Minor 1 收紧 LParen 过度接受）。
    pub(crate) fn triples_stmt(
        &mut self,
        out: &mut Vec<Result<Quad, RdfError>>,
    ) -> Result<(), RdfError> {
        // 批 P：reifiedTriple 主语同 blankNodePropertyList 享 po-list 可省
        //（[11] 第三备选 `reifiedTriple predicateObjectList?`——basic-04 `<<:s:p:o>> .`）
        let reified_subj = matches!(self.peek()?, Tok::LtLt) && self.star;
        let optional_po = matches!(self.peek()?, Tok::LBracket) || reified_subj;
        let s = self.subject()?;
        if !optional_po || !matches!(self.peek()?, Tok::Dot) {
            self.predicate_object_list(s, out)?;
        }
        self.expect(Tok::Dot)?;
        self.flush(out);
        Ok(())
    }

    /// 单条语句（指令 或 triples '.'），TriG（T3）默认图分支与图块内复用
    pub(crate) fn one_statement(
        &mut self,
        out: &mut Vec<Result<Quad, RdfError>>,
    ) -> Result<(), RdfError> {
        let star = self.star;
        match self.peek()? {
            Tok::AtPrefix | Tok::PrefixKw => self.directive_prefix(),
            Tok::AtBase | Tok::BaseKw => self.directive_base(),
            // 批 P：VERSION 指令仅 1.2 通路（star）接受；1.1 遇之落 triples_stmt 报错
            Tok::AtVersion | Tok::VersionKw if star => self.directive_version(),
            _ => self.triples_stmt(out),
        }
    }

    /// Turtle 文档主循环；TriG（T3）在子类化入口 override 图块分支
    pub fn run(&mut self, out: &mut Vec<Result<Quad, RdfError>>) -> Result<(), RdfError> {
        loop {
            let star = self.star;
            match self.peek()? {
                Tok::Eof => return Ok(()),
                Tok::AtPrefix | Tok::PrefixKw => self.directive_prefix()?,
                Tok::AtBase | Tok::BaseKw => self.directive_base()?,
                Tok::AtVersion | Tok::VersionKw if star => self.directive_version()?,
                _ => self.triples_stmt(out)?,
            }
        }
    }

    pub(crate) fn directive_prefix(&mut self) -> Result<(), RdfError> {
        let at_form = matches!(self.next()?, Tok::AtPrefix);
        let prefix = match self.next_raw()? {
            Tok::PNameNs(p) | Tok::PNameLn(p, _) => p,
            t => return Err(self.err(format!("expected prefix name, got {t:?}"))),
        };
        let iri = match self.next()? {
            Tok::IriRef(i) => i,
            t => return Err(self.err(format!("expected iri, got {t:?}"))),
        };
        if at_form {
            self.expect(Tok::Dot)?;
        }
        let resolved = self.resolve_base(&iri);
        self.prefixes.insert(prefix, resolved);
        Ok(())
    }

    pub(crate) fn directive_base(&mut self) -> Result<(), RdfError> {
        let at_form = matches!(self.next()?, Tok::AtBase);
        let iri = match self.next()? {
            Tok::IriRef(i) => i,
            t => return Err(self.err(format!("expected iri, got {t:?}"))),
        };
        if at_form {
            self.expect(Tok::Dot)?;
        }
        self.base = Some(self.resolve_base(&iri));
        Ok(())
    }

    /// 相对 IRI 对 base 解析（简化拼接：绝对 IRI 原样；无 base 的相对 IRI 原样保留，
    /// 套件相对 IRI 用例由 runner 注入 base）
    pub(crate) fn resolve_base(&self, iri: &str) -> String {
        if is_absolute_iri(iri) {
            return iri.to_string();
        }
        match &self.base {
            Some(b) => format!("{b}{iri}"),
            None => iri.to_string(),
        }
    }

    pub(crate) fn expect(&mut self, t: Tok) -> Result<(), RdfError> {
        let got = self.next()?;
        if std::mem::discriminant(&got) == std::mem::discriminant(&t) {
            Ok(())
        } else {
            Err(self.err(format!("expected {t:?}, got {got:?}")))
        }
    }

    pub(crate) fn iri_of(&mut self, t: Tok) -> Result<NamedNode, RdfError> {
        match t {
            Tok::ExpandedIri(i) => Ok(NamedNode(i)),
            Tok::IriRef(i) => {
                if self.base.is_none() || is_absolute_iri(&i) {
                    Ok(NamedNode(i))
                } else {
                    Ok(NamedNode(self.resolve_base(&i)))
                }
            }
            Tok::PNameNs(p) => self
                .prefixes
                .get(&p)
                .map(|b| NamedNode(b.clone()))
                .ok_or_else(|| self.err(format!("undeclared prefix: {p}"))),
            Tok::PNameLn(p, l) => self
                .prefixes
                .get(&p)
                .map(|b| {
                    let mut s = String::with_capacity(b.len() + l.len());
                    s.push_str(b);
                    s.push_str(&l);
                    NamedNode(s)
                })
                .ok_or_else(|| self.err(format!("undeclared prefix: {p}"))),
            _ => Err(self.err(format!("expected iri, got {t:?}"))),
        }
    }

    pub(crate) fn subject(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            Tok::LBracket => self.bnode_property_list(),
            Tok::LParen => self.collection(),
            // 批 P / ADR-P2：语句级主语只收 reifiedTriple（[11] 第三备选）——
            // tripleTerm（`<<(` 形态）不在 subject 产生式内，精确拒绝
            Tok::LtLt if self.star => {
                if matches!(self.peek()?, Tok::LParen) {
                    return Err(self.err(
                        "triple term <<( )>> not allowed as statement subject (RDF 1.2 [11])",
                    ));
                }
                self.reified_triple()
            }
            _ => Err(self.err(format!("bad subject: {t:?}"))),
        }
    }

    pub(crate) fn object(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            Tok::Str {
                lex,
                lang,
                dt,
                long: _,
            } => self.build_str_literal(lex, lang, dt),
            Tok::Int(v) => Ok(lit(v, "integer")),
            Tok::Dec(v) => Ok(lit(v, "decimal")),
            Tok::Dbl(v) => Ok(lit(v, "double")),
            Tok::Bool(b) => Ok(lit(b.to_string(), "boolean")),
            Tok::LBracket => self.bnode_property_list(),
            Tok::LParen => self.collection(),
            // 批 P / ADR-P2：object 位 `<<(` → tripleTerm；`<< ` → reifiedTriple（[17]）
            Tok::LtLt if self.star => {
                if matches!(self.peek()?, Tok::LParen) {
                    self.triple_term()
                } else {
                    self.reified_triple()
                }
            }
            _ => Err(self.err(format!("bad object: {t:?}"))),
        }
    }

    /// lang 标签的模式分流校验（批 P）：返回 (规范 tag, dir)。
    /// - 1.1 臂（star=false）：旧行为逐字——任意空段（含 `--`）即拒；
    /// - 1.2 臂（star=true）：split_lang_dir 归一拆分 + 基语言子标签 BCP47 良构
    ///   （每段 1~8 字符——ntriples-langdir-bad-4「cantbethislong」语义锚）。
    fn lang_tag_mode(&self, tag: &str) -> Result<(String, Option<crate::term::BaseDir>), RdfError> {
        if !self.star {
            if tag.split('-').any(|seg| seg.is_empty()) {
                return Err(self.err(format!("bad lang tag: @{tag}")));
            }
            return Ok((tag.to_string(), None));
        }
        let (base, dir) = crate::term::split_lang_dir(tag).map_err(|e| self.err(e))?;
        if base.is_empty()
            || base.split('-').any(|seg| {
                seg.is_empty() || seg.len() > 8 || !seg.chars().all(|c| c.is_ascii_alphanumeric())
            })
        {
            return Err(self.err(format!("bad lang tag (BCP47 well-formedness): @{tag}")));
        }
        Ok((base, dir))
    }

    /// 字符串字面量构造（object / rt_object / tt_object 共用）。
    /// RDF 1.2（star=true）明确禁止显式声明 `^^rdf:langString` 或 `^^rdf:dirLangString`
    /// （nt-ttl12-langdir-bad-3/5、trig12-base-bad-3/5）。
    fn build_str_literal(
        &mut self,
        lex: String,
        lang: Option<String>,
        dt: Option<Box<Tok>>,
    ) -> Result<Term, RdfError> {
        let datatype = match dt {
            Some(boxed) => Some(self.iri_of(*boxed)?),
            None => None,
        };
        if self.star {
            if let Some(ref d) = datatype {
                if d.0 == crate::term::RDF_LANG_STRING || d.0 == crate::term::RDF_DIR_LANG_STRING {
                    return Err(
                        self.err(format!("explicit datatype {} is forbidden in RDF 1.2", d.0))
                    );
                }
            }
        }
        let (lang, dir) = match lang {
            Some(tag) => {
                let (t, d) = self.lang_tag_mode(&tag)?;
                (Some(t), d)
            }
            None => (None, None),
        };
        Ok(Term::Literal(Literal {
            lexical: lex,
            // #债36：xsd:string 摄入归一为 simple literal（RDF 1.1 §3.3）
            datatype: crate::term::normalize_datatype(datatype),
            lang,
            dir,
        }))
    }

    pub(crate) fn verb(&mut self) -> Result<NamedNode, RdfError> {
        let t = self.next()?;
        if t == Tok::A {
            return Ok(NamedNode(
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_owned(),
            ));
        }
        self.iri_of(t)
    }

    pub(crate) fn predicate_object_list(
        &mut self,
        s: Term,
        out: &mut Vec<Result<Quad, RdfError>>,
    ) -> Result<(), RdfError> {
        loop {
            let p = self.verb()?;
            loop {
                let o = self.object()?;
                // 批 P / ADR-P4：annotation 序列挂接在每 object 之后（[13]）
                if self.star && matches!(self.peek()?, Tok::Tilde | Tok::AnnStart) {
                    self.annotation_seq(&s, &p, &o)?;
                }
                out.push(Ok(Quad {
                    g: self.cur_graph.clone(),
                    s: s.clone(),
                    p: p.clone(),
                    o,
                }));
                if matches!(self.peek()?, Tok::Comma) {
                    self.next()?;
                } else {
                    break;
                }
            }
            if matches!(self.peek()?, Tok::Semicolon) {
                self.next()?;
                // W3C 允许空 verb objectList（连续 ';' 或末尾 ';' 后直接结束符）；
                // 循环跳过连续 ';'，遇结束符（Dot/RBracket/RBrace/批 P 增 AnnEnd
                // ——annotation 块内收尾 `; |}`，annotation-03 语义锚）收尾
                while matches!(self.peek()?, Tok::Semicolon) {
                    self.next()?;
                }
                if matches!(
                    self.peek()?,
                    Tok::Dot | Tok::RBracket | Tok::RBrace | Tok::AnnEnd
                ) {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// annotation 序列（批 P / ADR-P4，[35] `annotation ::= (reifier | annotationBlock)*`）。
    /// 语义（eval 13 条语义锚）：`~` reifier 三形态（iri/bnode/裸 fresh）各产出一条
    /// `r rdf:reifies <<(s p o)>>`；annotationBlock 内容挂**最近一个** reifier
    /// （无则 fresh 并补产 reifies）；block 消费后置空（annotation-10：连块各自 fresh）。
    /// 嵌套 annotation（annotation-04）经 block 内 predicate_object_list 复用自然成立；
    /// 块嵌套计入 nest_depth 预算（深审 R5）。
    fn annotation_seq(&mut self, s: &Term, p: &NamedNode, o: &Term) -> Result<(), RdfError> {
        self.check_tt_allowed("annotation (~ / {| |})")?; // 批 T ADR-T6：Basic 拒
        let mut cur: Option<Term> = None;
        loop {
            match self.peek()? {
                Tok::Tilde => {
                    self.next()?;
                    let r = match self.peek()? {
                        Tok::IriRef(_)
                        | Tok::ExpandedIri(_)
                        | Tok::PNameNs(_)
                        | Tok::PNameLn(_, _) => {
                            let t = self.next()?;
                            Term::NamedNode(self.iri_of(t)?)
                        }
                        Tok::BNode(b) => {
                            let b = b.clone();
                            self.next()?;
                            self.scoped_bnode(&b)
                        }
                        _ => self.fresh_bnode(),
                    };
                    self.pending.push(Ok(Quad {
                        g: self.cur_graph.clone(),
                        s: r.clone(),
                        p: NamedNode(format!("{RDF}reifies")),
                        o: Term::Triple(std::sync::Arc::new(crate::triple_term::TripleTerm::new(
                            s.clone(),
                            p.clone(),
                            o.clone(),
                        ))),
                    }));
                    cur = Some(r);
                }
                Tok::AnnStart => {
                    self.next()?;
                    let r = match cur.take() {
                        Some(r) => r,
                        None => {
                            let r = self.fresh_bnode();
                            self.pending.push(Ok(Quad {
                                g: self.cur_graph.clone(),
                                s: r.clone(),
                                p: NamedNode(format!("{RDF}reifies")),
                                o: Term::Triple(std::sync::Arc::new(
                                    crate::triple_term::TripleTerm::new(
                                        s.clone(),
                                        p.clone(),
                                        o.clone(),
                                    ),
                                )),
                            }));
                            r
                        }
                    };
                    // 空块 `{| |}` 非法（[36] predicateObjectList 必填；bad-ann-1 语义锚）
                    if matches!(self.peek()?, Tok::AnnEnd) {
                        return Err(self.err("empty annotation block {| |}"));
                    }
                    self.nest_enter()?;
                    let mut inner = Vec::new();
                    let r2 = self.predicate_object_list(r, &mut inner);
                    self.nest_leave();
                    r2?;
                    self.pending.append(&mut inner);
                    self.expect(Tok::AnnEnd)?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// `[ po-list ]` 匿名 bnode 属性列表（已消费 '['）；嵌套三元组入 pending。
    /// 递归加深点①（深审 C-1）：`[` → 谓宾列表 → object/subject → 回本函数，
    /// 对称 inc/dec。
    fn bnode_property_list(&mut self) -> Result<Term, RdfError> {
        self.nest_enter()?;
        let r = self.bnode_property_list_body();
        self.nest_leave();
        r
    }

    fn bnode_property_list_body(&mut self) -> Result<Term, RdfError> {
        let b = self.fresh_bnode();
        if matches!(self.peek()?, Tok::RBracket) {
            self.next()?;
            return Ok(b);
        }
        let mut inner = Vec::new();
        self.predicate_object_list(b.clone(), &mut inner)?;
        self.expect(Tok::RBracket)?;
        self.pending.append(&mut inner);
        Ok(b)
    }

    /// `( item* )` 集合，展开为 rdf:first/rest 链；空集 → rdf:nil（已消费 '('）。
    /// 递归加深点②（深审 C-1）：集合元素经 object 回本函数（`((...))` 嵌套），
    /// 对称 inc/dec。
    fn collection(&mut self) -> Result<Term, RdfError> {
        self.nest_enter()?;
        let r = self.collection_body();
        self.nest_leave();
        r
    }

    fn collection_body(&mut self) -> Result<Term, RdfError> {
        let mut items = Vec::new();
        loop {
            if matches!(self.peek()?, Tok::RParen) {
                self.next()?;
                break;
            }
            items.push(self.object()?);
        }
        if items.is_empty() {
            return Ok(Term::NamedNode(NamedNode(format!("{RDF}nil"))));
        }
        let heads: Vec<Term> = (0..items.len()).map(|_| self.fresh_bnode()).collect();
        for (i, item) in items.iter().enumerate() {
            self.pending.push(Ok(Quad {
                g: self.cur_graph.clone(),
                s: heads[i].clone(),
                p: NamedNode(format!("{RDF}first")),
                o: item.clone(),
            }));
            let next = if i + 1 < items.len() {
                heads[i + 1].clone()
            } else {
                Term::NamedNode(NamedNode(format!("{RDF}nil")))
            };
            self.pending.push(Ok(Quad {
                g: self.cur_graph.clone(),
                s: heads[i].clone(),
                p: NamedNode(format!("{RDF}rest")),
                o: next,
            }));
        }
        Ok(heads[0].clone())
    }

    /// RDF 1.2 reifiedTriple（批 P / ADR-P2）：`<<` 已消费；解析 `rtSubject verb
    /// rtObject (~ reifier)? >>`（[29]）。term 值 = reifier（无 `~` 时 fresh bnode），
    /// 并向 pending 产出 `r rdf:reifies <<(s p o)>>`（rt-01~08 语义锚）。
    /// 嵌套深度沿用 qt_depth ≤8（递归点：rtSubject/rtObject 可含 reifiedTriple）。
    fn reified_triple(&mut self) -> Result<Term, RdfError> {
        self.check_tt_allowed("reified triple << >>")?; // 批 T ADR-T6：Basic 拒
        self.qt_enter()?;
        let r = self.reified_triple_body();
        self.qt_leave();
        r
    }

    fn reified_triple_body(&mut self) -> Result<Term, RdfError> {
        let s = self.rt_subject()?;
        let p = self.verb()?;
        let o = self.rt_object()?;
        let reifier = if matches!(self.peek()?, Tok::Tilde) {
            self.next()?;
            match self.peek()? {
                Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                    let t = self.next()?;
                    Term::NamedNode(self.iri_of(t)?)
                }
                Tok::BNode(b) => {
                    let b = b.clone();
                    self.next()?;
                    self.scoped_bnode(&b)
                }
                _ => self.fresh_bnode(), // `~` 裸形态（rt-07/08）
            }
        } else {
            self.fresh_bnode()
        };
        self.expect(Tok::GtGt)?;
        self.pending.push(Ok(Quad {
            g: self.cur_graph.clone(),
            s: reifier.clone(),
            p: NamedNode(format!("{RDF}reifies")),
            o: Term::Triple(std::sync::Arc::new(crate::triple_term::TripleTerm::new(
                s, p, o,
            ))),
        }));
        Ok(reifier)
    }

    /// RDF 1.2 tripleTerm（[32]）：`<<(` 已消费至 peek=LParen；产出 Term::Triple。
    /// ttSubject = iri|BlankNode；ttObject = iri|BlankNode|literal|tripleTerm（可嵌套）。
    fn triple_term(&mut self) -> Result<Term, RdfError> {
        self.check_tt_allowed("triple term <<( )>>")?; // 批 T ADR-T6：Basic 拒
        self.qt_enter()?;
        let r = self.triple_term_body();
        self.qt_leave();
        r
    }

    fn triple_term_body(&mut self) -> Result<Term, RdfError> {
        self.expect(Tok::LParen)?;
        let s = self.tt_subject()?;
        let p = self.verb()?;
        let o = self.tt_object()?;
        self.expect(Tok::RParen)?;
        self.expect(Tok::GtGt)?;
        Ok(Term::Triple(std::sync::Arc::new(
            crate::triple_term::TripleTerm::new(s, p, o),
        )))
    }

    /// reifiedTriple 主语位（[30]：iri|BlankNode|reifiedTriple）。
    /// 空 `[]` 按 bnode 收（bnode-03 语义锚），非空属性表拒（bad-07 语义锚）。
    fn rt_subject(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            Tok::LBracket => self.empty_bracket_bnode("reified triple subject"),
            Tok::LtLt => {
                if matches!(self.peek()?, Tok::LParen) {
                    Err(self.err("triple term not allowed as reified triple subject"))
                } else {
                    self.reified_triple()
                }
            }
            _ => Err(self.err(format!("bad reified triple subject: {t:?}"))),
        }
    }

    /// reifiedTriple 宾语位（[31]：iri|BlankNode|literal|tripleTerm|reifiedTriple）。
    /// collection 拒（bad-06 语义锚）；空 `[]` 同主语位裁决。
    fn rt_object(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            Tok::Str {
                lex,
                lang,
                dt,
                long: _,
            } => self.build_str_literal(lex, lang, dt),
            Tok::Int(v) => Ok(lit(v, "integer")),
            Tok::Dec(v) => Ok(lit(v, "decimal")),
            Tok::Dbl(v) => Ok(lit(v, "double")),
            Tok::Bool(b) => Ok(lit(b.to_string(), "boolean")),
            Tok::LBracket => self.empty_bracket_bnode("reified triple object"),
            Tok::LtLt => {
                if matches!(self.peek()?, Tok::LParen) {
                    self.triple_term()
                } else {
                    self.reified_triple()
                }
            }
            _ => Err(self.err(format!("bad reified triple object: {t:?}"))),
        }
    }

    /// tripleTerm 主语位（[33]：iri|BlankNode——字面量/嵌套项均拒，NT bad-06 同族）
    fn tt_subject(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            _ => Err(self.err(format!("bad triple term subject: {t:?}"))),
        }
    }

    /// tripleTerm 宾语位（[34]：iri|BlankNode|literal|tripleTerm）
    fn tt_object(&mut self) -> Result<Term, RdfError> {
        let t = self.next()?;
        match t {
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                Ok(Term::NamedNode(self.iri_of(t)?))
            }
            Tok::BNode(b) => Ok(self.scoped_bnode(&b)),
            Tok::Str {
                lex,
                lang,
                dt,
                long: _,
            } => self.build_str_literal(lex, lang, dt),
            Tok::Int(v) => Ok(lit(v, "integer")),
            Tok::Dec(v) => Ok(lit(v, "decimal")),
            Tok::Dbl(v) => Ok(lit(v, "double")),
            Tok::Bool(b) => Ok(lit(b.to_string(), "boolean")),
            Tok::LtLt if matches!(self.peek()?, Tok::LParen) => self.triple_term(),
            _ => Err(self.err(format!("bad triple term object: {t:?}"))),
        }
    }

    /// 空 `[]` → fresh bnode（已消费 '['）；非空属性表在 reified/tripleTerm 内部拒收
    ///（bad-06/07 语义锚：collection/bnodePropertyList 展开会携带额外三元组，
    /// 与「项内只许原子项」的 1.2 文法冲突）
    fn empty_bracket_bnode(&mut self, pos: &str) -> Result<Term, RdfError> {
        if matches!(self.peek()?, Tok::RBracket) {
            self.next()?;
            Ok(self.fresh_bnode())
        } else {
            Err(self.err(format!(
                "blank node property list not allowed in {pos} (RDF 1.2)"
            )))
        }
    }

    /// RDF 1.2 VERSION 指令（[6]/[9]）：`@version x '.'` / `VERSION x`；
    /// VersionSpecifier 只收短串两式（长串/数字/带标签字面量拒——version-bad-01~06）。
    /// 批 T ADR-T6（Debt #68）：值语义 fail-closed 白名单（"1.2"/"1.2-basic"）；
    /// "1.2-basic" profile 记录于文档态，后续 tripleTerm/reifiedTriple/annotation
    /// 构造一律拒（RDF 1.2 Basic = 无 triple term 子集）。指令按文档前部声明惯例
    /// 逐语句生效，后置声明不回溯已解析语句（v1 口径注记）。
    pub(crate) fn directive_version(&mut self) -> Result<(), RdfError> {
        let at_form = matches!(self.next()?, Tok::AtVersion);
        let v = match self.next()? {
            Tok::Str {
                long: false,
                lang: None,
                dt: None,
                lex,
            } => lex,
            t => return Err(self.err(format!("VERSION expects a short string literal, got {t:?}"))),
        };
        self.version_profile = Some(super::check_version_value(&v).ok_or_else(|| {
            self.err(format!(
                "unrecognized VERSION value \"{v}\" (expected \"1.2\" or \"1.2-basic\")"
            ))
        })?);
        if at_form {
            self.expect(Tok::Dot)?;
        }
        Ok(())
    }

    /// 批 T ADR-T6：Basic profile 下拒 triple term 系构造（fail-closed）
    fn check_tt_allowed(&self, what: &str) -> Result<(), RdfError> {
        if self.version_profile == Some(super::VersionProfile::Basic) {
            return Err(self.err(format!(
                "{what} not allowed in RDF 1.2 Basic (VERSION \"1.2-basic\")"
            )));
        }
        Ok(())
    }
}

fn lit(v: String, xsd: &str) -> Term {
    Term::Literal(Literal {
        lexical: v,
        datatype: Some(NamedNode(format!("{XSD}{xsd}"))),
        lang: None,
        dir: None,
    })
}
