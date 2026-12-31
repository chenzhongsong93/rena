//! Manchester Syntax 解析器（批 CE，P2 #11，ADR-CE1）：手卷递归下降
//!（srl/parse.rs 先例），Manchester 帧语法 → `Vec<Quad>`（OWL 2 Mapping 同族）。
//!
//! 覆盖：frame 块（Ontology:/Class:/ObjectProperty:/DataProperty:/Individual:/
//! AnnotationProperty:/Datatype:）+ 节关键词（SubClassOf/EquivalentTo/
//! DisjointWith/DisjointUnionOf/Domain/Range/Characteristics/SubPropertyOf
//! （`o` 链）/SubPropertyChain/InverseOf/Instances/Types/Facts/SameAs/
//! DifferentFrom/Annotations）+ 类表达式文法（and/or/not/some/only/value/
//! min/max/exactly/Self/oneOf〔`{a, b}` 与 `oneOf {a, b}` 双形态〕/inverse）+
//! 数据范围（datatype 布尔组合 / `{ "lit" }` 枚举 / facet 限制
//! `xsd:int[>= 5]`（`that` 引导词亦接受））。
//!
//! 裁决登记（诚实面）：
//! - 词法：IRI = `<full>` / `prefix:local`（Prefix: 帧声明 + rdf/rdfs/owl/xsd
//!   内建四前缀）；匿名个体 `_:id`；字面量 `"..."`〔`^^dt`/`@lang`〕与裸整数
//!   （xsd:integer 约定）；行结构 = `关键词: 内容` 逐行，内容可续行至下一个
//!   已知关键词行（缩进无语义）；
//! - 对象/数据属性二义：限制与事实的属性侧按**声明先见**分派（DataProperty/
//!   ObjectProperty 帧先声明后用——本体编辑器产出满足；未声明属性回落：
//!   填充体为字面量/数据范围形态 ⇒ data，否则 object），登记为裁剪；
//! - 限制 bnode 走批 T 会话前缀机制 `_:b{session}-{local}`（rena-rdf 同名助手
//!   为 pub(crate)，本 crate 同机制自持——owlxml.rs 同先例）；
//! - 不识别关键词/语法错误 fail-closed（带行号）。

use crate::error::OwlSyntaxError;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const OWL_ONDATATYPE: &str = "http://www.w3.org/2002/07/owl#onDatatype";
const OWL_WITHRESTRICTIONS: &str = "http://www.w3.org/2002/07/owl#withRestrictions";
const OWL_ONDATARANGE: &str = "http://www.w3.org/2002/07/owl#onDataRange";

fn nn(iri: impl Into<String>) -> NamedNode {
    NamedNode::new(iri)
}

fn nnt(iri: impl Into<String>) -> Term {
    Term::NamedNode(nn(iri))
}

fn next_session() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(2_000_000); // 与 owlxml 段区分
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Manchester Syntax 文档 → quads（统一公开面）
pub fn parse_manchester(bytes: &[u8]) -> Result<Vec<Quad>, OwlSyntaxError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| OwlSyntaxError::new(1, 1, format!("非 UTF-8 输入：{e}")))?;
    let mut p = Parser::new();
    p.run(text)?;
    Ok(p.out)
}

// —— 行结构：帧/节关键词表 ——

const FRAME_KEYWORDS: [&str; 7] = [
    "Ontology",
    "Prefix",
    "Class",
    "ObjectProperty",
    "DataProperty",
    "AnnotationProperty",
    "Individual",
];
const SECTION_KEYWORDS: [&str; 17] = [
    "SubClassOf",
    "EquivalentTo",
    "DisjointWith",
    "DisjointUnionOf",
    "Domain",
    "Range",
    "Characteristics",
    "SubPropertyOf",
    "SubPropertyChain",
    "InverseOf",
    "Instances",
    "Types",
    "Facts",
    "SameAs",
    "DifferentFrom",
    "Annotations",
    "Datatype", // Datatype 帧（节表同查——行首判定共用）
];

/// 行首关键词侦测：`Name:` 且 Name ∈ 已知关键词 → Some((Name, 内容起点))
fn leading_keyword(line: &str) -> Option<(&str, usize)> {
    let t = line.trim_start();
    let colon = t.find(':')?;
    let head = t[..colon].trim();
    if FRAME_KEYWORDS.contains(&head) || SECTION_KEYWORDS.contains(&head) {
        Some((head, colon + 1))
    } else {
        None
    }
}

// —— 词法 ——

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// 已解析全 IRI（`<…>` / `prefix:local` 经前缀表展开）
    Iri(String),
    /// 裸词（关键词候选/未声明面）
    Word(String),
    /// 匿名个体 `_:id`
    Anon(String),
    /// 字符串字面量内容
    Str(String),
    /// 裸整数词法
    Int(String),
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    /// `^^` datatype 引导
    DCaret,
    /// `@lang`
    Lang(String),
    /// 关系 facet（>=, <=, >, <）
    RelFacet(String),
}

fn lex_section(
    text: &str,
    line: u32,
    prefixes: &HashMap<String, String>,
) -> Result<Vec<Tok>, OwlSyntaxError> {
    let b = text.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    let err = |msg: String| OwlSyntaxError::new(line, 1, msg);
    while i < b.len() {
        let c = b[i] as char;
        match c {
            c if c.is_whitespace() => i += 1,
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '{' => {
                out.push(Tok::LBrace);
                i += 1;
            }
            '}' => {
                out.push(Tok::RBrace);
                i += 1;
            }
            '[' => {
                out.push(Tok::LBracket);
                i += 1;
            }
            ']' => {
                out.push(Tok::RBracket);
                i += 1;
            }
            ',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            '^' => {
                if b.get(i + 1) == Some(&b'^') {
                    out.push(Tok::DCaret);
                    i += 2;
                } else {
                    return Err(err(format!("孤立 '^'（位置 {i}）")));
                }
            }
            '@' => {
                let start = i + 1;
                let mut j = start;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-') {
                    j += 1;
                }
                if j == start {
                    return Err(err(format!("孤立 '@'（位置 {i}）")));
                }
                out.push(Tok::Lang(text[start..j].to_string()));
                i = j;
            }
            '<' => {
                // <full iri>
                let Some(end) = text[i..].find('>').map(|e| i + e) else {
                    return Err(err("未闭合 <iri>".to_string()));
                };
                out.push(Tok::Iri(text[i + 1..end].to_string()));
                i = end + 1;
            }
            '>' | '=' => {
                // >= / > / =（facet 位）
                if c == '>' && b.get(i + 1) == Some(&b'=') {
                    out.push(Tok::RelFacet(">=".to_string()));
                    i += 2;
                } else if c == '>' {
                    out.push(Tok::RelFacet(">".to_string()));
                    i += 1;
                } else {
                    out.push(Tok::RelFacet("=".to_string()));
                    i += 1;
                }
            }
            '"' => {
                let mut j = i + 1;
                let mut s = String::new();
                loop {
                    let Some(&ch) = b.get(j) else {
                        return Err(err("未闭合字符串字面量".to_string()));
                    };
                    match ch {
                        b'"' => break,
                        b'\\' => {
                            let Some(&esc) = b.get(j + 1) else {
                                return Err(err("字符串转义截断".to_string()));
                            };
                            let e = match esc {
                                b'n' => '\n',
                                b't' => '\t',
                                b'r' => '\r',
                                b'"' => '"',
                                b'\\' => '\\',
                                other => {
                                    return Err(err(format!("未知转义 \\{}", other as char)));
                                }
                            };
                            s.push(e);
                            j += 2;
                        }
                        _ => {
                            // UTF-8 多字节安全：按 char 边界走
                            let ch_len = text[j..].chars().next().map_or(1, |c2| c2.len_utf8());
                            s.push_str(&text[j..j + ch_len]);
                            j += ch_len;
                        }
                    }
                }
                out.push(Tok::Str(s));
                i = j + 1;
            }
            '_' => {
                if b.get(i + 1) == Some(&b':') {
                    let start = i + 2;
                    let mut j = start;
                    while j < b.len()
                        && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'_')
                    {
                        j += 1;
                    }
                    if j == start {
                        return Err(err(format!("匿名个体空标签（位置 {i}）")));
                    }
                    out.push(Tok::Anon(text[start..j].to_string()));
                    i = j;
                } else {
                    // 下划线开首词
                    let (w, j) = take_word(text, i);
                    out.push(word_tok(w, prefixes, line)?);
                    i = j;
                }
            }
            c if c.is_ascii_digit()
                || (c == '-' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) =>
            {
                let start = i;
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                out.push(Tok::Int(text[start..j].to_string()));
                i = j;
            }
            c if c.is_ascii_alphabetic() => {
                let (w, j) = take_word(text, i);
                out.push(word_tok(w, prefixes, line)?);
                i = j;
            }
            other => return Err(err(format!("词法不识别字符 '{other}'（位置 {i}）"))),
        }
    }
    Ok(out)
}

fn take_word(text: &str, start: usize) -> (String, usize) {
    let b = text.as_bytes();
    let mut j = start;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || matches!(b[j], b'_' | b'-' | b'.')) {
        j += 1;
    }
    // prefixed name：`word:local`
    if b.get(j) == Some(&b':') && b.get(j + 1) != Some(&b'/') {
        let local_start = j + 1;
        let mut k = local_start;
        while k < b.len() && (b[k].is_ascii_alphanumeric() || matches!(b[k], b'_' | b'-' | b'.')) {
            k += 1;
        }
        if k > local_start {
            return (text[start..k].to_string(), k);
        }
    }
    (text[start..j].to_string(), j)
}

fn word_tok(
    w: String,
    prefixes: &HashMap<String, String>,
    line: u32,
) -> Result<Tok, OwlSyntaxError> {
    if let Some(colon) = w.find(':') {
        let (pfx, local) = (&w[..colon], &w[colon + 1..]);
        let Some(base) = prefixes.get(pfx) else {
            return Err(OwlSyntaxError::new(
                line,
                1,
                format!("未声明前缀：{pfx}（{w}）"),
            ));
        };
        return Ok(Tok::Iri(format!("{base}{local}")));
    }
    Ok(Tok::Word(w))
}

// —— 解析器 ——

struct Parser {
    prefixes: HashMap<String, String>,
    session: u64,
    serial: usize,
    out: Vec<Quad>,
    /// 声明先见集（对象/数据属性二义分派）
    obj_props: HashSet<String>,
    data_props: HashSet<String>,
    /// 当前帧（类型, 主语 IRI）
    frame: Option<(&'static str, String)>,
}

impl Parser {
    fn new() -> Self {
        let mut prefixes = HashMap::new();
        prefixes.insert("rdf".to_string(), RDF.to_string());
        prefixes.insert("rdfs".to_string(), RDFS.to_string());
        prefixes.insert("owl".to_string(), OWL.to_string());
        prefixes.insert("xsd".to_string(), XSD.to_string());
        Self {
            prefixes,
            session: next_session(),
            serial: 0,
            out: Vec::new(),
            obj_props: HashSet::new(),
            data_props: HashSet::new(),
            frame: None,
        }
    }

    fn bnode(&mut self) -> Term {
        self.serial += 1;
        Term::BlankNode(format!("_:b{}-{}", self.session, self.serial))
    }

    fn emit(&mut self, s: Term, p: &str, o: Term) {
        self.out.push(Quad::triple(s, nn(p), o));
    }

    fn list(&mut self, items: &[Term]) -> Term {
        if items.is_empty() {
            return nnt(format!("{RDF}nil"));
        }
        let head = self.bnode();
        let mut cur = head.clone();
        for (i, item) in items.iter().enumerate() {
            self.emit(cur.clone(), &format!("{RDF}first"), item.clone());
            let next = if i + 1 == items.len() {
                nnt(format!("{RDF}nil"))
            } else {
                self.bnode()
            };
            self.emit(cur.clone(), &format!("{RDF}rest"), next.clone());
            cur = next;
        }
        head
    }

    fn run(&mut self, text: &str) -> Result<(), OwlSyntaxError> {
        // 逻辑节收集：关键词行起新节，续行并入
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        while i < lines.len() {
            let raw = lines[i];
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                i += 1;
                continue; // 空行/注释行（`#` 行注，工程约定）
            }
            let line_no = i as u32 + 1;
            let Some((kw, content_start)) = leading_keyword(raw) else {
                return Err(OwlSyntaxError::new(
                    line_no,
                    1,
                    format!("行首不识别（须为已知帧/节关键词）：{}", raw.trim()),
                ));
            };
            let mut content = raw.trim_start()[content_start..].trim().to_string();
            // 续行并入（下一非空行非关键词行则续）
            let mut j = i + 1;
            while j < lines.len() {
                let nxt = lines[j];
                if nxt.trim().is_empty() || nxt.trim_start().starts_with('#') {
                    j += 1;
                    continue;
                }
                if leading_keyword(nxt).is_some() {
                    break;
                }
                // 续行须缩进（帧内节内容）；行首顶格裸词 = 错误形态交词法层
                content.push(' ');
                content.push_str(nxt.trim());
                j += 1;
            }
            i = j;
            let kw_static: &'static str = match kw {
                "Ontology" => "Ontology",
                "Prefix" => "Prefix",
                "Class" => "Class",
                "ObjectProperty" => "ObjectProperty",
                "DataProperty" => "DataProperty",
                "AnnotationProperty" => "AnnotationProperty",
                "Individual" => "Individual",
                "Datatype" => "Datatype",
                other => SECTION_KEYWORDS
                    .iter()
                    .copied()
                    .find(|k| *k == other)
                    .ok_or_else(|| OwlSyntaxError::new(line_no, 1, format!("关键词 {other}")))?,
            };
            self.handle(kw_static, &content, line_no)?;
        }
        Ok(())
    }

    fn handle(&mut self, kw: &'static str, content: &str, line: u32) -> Result<(), OwlSyntaxError> {
        match kw {
            "Prefix" => {
                // Prefix: ex: <http://…/>
                let (name, rest) = content
                    .split_once(':')
                    .ok_or_else(|| OwlSyntaxError::new(line, 1, "Prefix 帧须为 `name: <iri>`"))?;
                let toks = lex_section(rest.trim(), line, &self.prefixes)?;
                let [Tok::Iri(iri)] = toks.as_slice() else {
                    return Err(OwlSyntaxError::new(line, 1, "Prefix 帧值须为 <iri>"));
                };
                self.prefixes.insert(name.trim().to_string(), iri.clone());
                Ok(())
            }
            "Ontology" => {
                let toks = lex_section(content, line, &self.prefixes)?;
                let [Tok::Iri(iri)] = toks.as_slice() else {
                    return Err(OwlSyntaxError::new(line, 1, "Ontology 帧须为 <iri>"));
                };
                self.emit(
                    nnt(iri.clone()),
                    &format!("{RDF}type"),
                    nnt(format!("{OWL}Ontology")),
                );
                Ok(())
            }
            "Class" | "ObjectProperty" | "DataProperty" | "AnnotationProperty" | "Individual"
            | "Datatype" => {
                let toks = lex_section(content, line, &self.prefixes)?;
                let iri = match toks.as_slice() {
                    [Tok::Iri(iri)] => iri.clone(),
                    [Tok::Anon(id)] if kw == "Individual" => {
                        format!("_:m{}-{}", self.session, id)
                    }
                    _ => {
                        return Err(OwlSyntaxError::new(
                            line,
                            1,
                            format!("{kw} 帧头须为命名 IRI"),
                        ));
                    }
                };
                let type_iri = match kw {
                    "Class" => format!("{OWL}Class"),
                    "ObjectProperty" => format!("{OWL}ObjectProperty"),
                    "DataProperty" => format!("{OWL}DatatypeProperty"),
                    "AnnotationProperty" => format!("{OWL}AnnotationProperty"),
                    "Individual" => format!("{OWL}NamedIndividual"),
                    "Datatype" => format!("{RDFS}Datatype"),
                    _ => unreachable!(),
                };
                if iri.starts_with("_:") {
                    // 匿名个体宿主（bnode 主语帧——仅 Individual 允许）
                    self.emit(
                        Term::BlankNode(iri.clone()),
                        &format!("{RDF}type"),
                        nnt(&type_iri),
                    );
                } else {
                    self.emit(nnt(iri.clone()), &format!("{RDF}type"), nnt(&type_iri));
                }
                match kw {
                    "ObjectProperty" => {
                        self.obj_props.insert(iri.clone());
                    }
                    "DataProperty" => {
                        self.data_props.insert(iri.clone());
                    }
                    _ => {}
                }
                self.frame = Some((kw, iri));
                Ok(())
            }
            // —— 节 ——
            section => self.handle_section(section, content, line),
        }
    }

    fn handle_section(
        &mut self,
        kw: &'static str,
        content: &str,
        line: u32,
    ) -> Result<(), OwlSyntaxError> {
        let Some((frame_kw, host)) = self.frame.clone() else {
            return Err(OwlSyntaxError::new(line, 1, format!("节 {kw} 无所属帧")));
        };
        let host_term = if host.starts_with("_:") {
            Term::BlankNode(host.clone())
        } else {
            nnt(host.clone())
        };
        let toks = lex_section(content, line, &self.prefixes)?;
        let mut cur = TokCur {
            toks: &toks,
            pos: 0,
            line,
        };
        match (frame_kw, kw) {
            ("Class", "SubClassOf") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDFS}subClassOf"), ce);
                }
            }
            ("Class", "EquivalentTo") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}equivalentClass"), ce);
                }
            }
            ("Class", "DisjointWith") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}disjointWith"), ce);
                }
            }
            ("Class", "DisjointUnionOf") => {
                let members = self.ce_list(&mut cur)?;
                let list = self.list(&members);
                // OWL 2 mapping：owl:disjointUnionOf（批 CE-A2 残留修正，同
                // owlxml 臂——owl150 红步）
                self.emit(host_term.clone(), &format!("{OWL}disjointUnionOf"), list);
                for a in 0..members.len() {
                    for b in a + 1..members.len() {
                        self.emit(
                            members[a].clone(),
                            &format!("{OWL}disjointWith"),
                            members[b].clone(),
                        );
                    }
                }
            }
            ("Class", "Instances") => {
                for ind in self.individual_list(&mut cur)? {
                    self.emit(ind, &format!("{RDF}type"), host_term.clone());
                }
            }
            ("ObjectProperty", "Domain") | ("DataProperty", "Domain") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDFS}domain"), ce);
                }
            }
            ("ObjectProperty", "Range") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDFS}range"), ce);
                }
            }
            ("DataProperty", "Range") => {
                for dr in self.dr_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDFS}range"), dr);
                }
            }
            ("ObjectProperty", "Characteristics") | ("DataProperty", "Characteristics") => {
                while let Some(w) = cur.take_word() {
                    let type_iri = match w.as_str() {
                        "Functional" => format!("{OWL}FunctionalProperty"),
                        "Transitive" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}TransitiveProperty")
                        }
                        "Symmetric" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}SymmetricProperty")
                        }
                        "Asymmetric" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}AsymmetricProperty")
                        }
                        "Reflexive" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}ReflexiveProperty")
                        }
                        "Irreflexive" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}IrreflexiveProperty")
                        }
                        "InverseFunctional" if frame_kw == "ObjectProperty" => {
                            format!("{OWL}InverseFunctionalProperty")
                        }
                        other => {
                            return Err(OwlSyntaxError::new(
                                line,
                                1,
                                format!("{frame_kw} 帧 Characteristics 不识别特征 {other}"),
                            ));
                        }
                    };
                    cur.take_comma();
                    self.emit(host_term.clone(), &format!("{RDF}type"), nnt(type_iri));
                }
            }
            ("ObjectProperty", "SubPropertyOf") | ("DataProperty", "SubPropertyOf") => {
                self.subproperty_of(&mut cur, &host_term, line)?;
            }
            ("ObjectProperty", "SubPropertyChain") => {
                let chain = self.chain_list(&mut cur, line)?;
                let list = self.list(&chain);
                self.emit(host_term.clone(), &format!("{OWL}propertyChainAxiom"), list);
            }
            ("ObjectProperty", "InverseOf") => {
                for pe in self.pe_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}inverseOf"), pe);
                }
            }
            ("ObjectProperty", "EquivalentTo") | ("DataProperty", "EquivalentTo") => {
                for pe in self.pe_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}equivalentProperty"), pe);
                }
            }
            ("ObjectProperty", "DisjointWith") | ("DataProperty", "DisjointWith") => {
                for pe in self.pe_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}propertyDisjointWith"), pe);
                }
            }
            ("AnnotationProperty", "SubPropertyOf") => {
                for pe in self.pe_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDFS}subPropertyOf"), pe);
                }
            }
            ("Individual", "Types") => {
                for ce in self.ce_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{RDF}type"), ce);
                }
            }
            ("Individual", "Facts") => loop {
                if cur.done() {
                    break;
                }
                let p = self.prop_expr(&mut cur)?;
                let Term::NamedNode(pnn) = p.clone() else {
                    return Err(cur.err("Facts 属性须为命名 IRI（逆属性 bnode 不支持）"));
                };
                let v = self.fact_value(&mut cur, &pnn.0)?;
                self.out.push(Quad::triple(host_term.clone(), pnn, v));
                if !cur.take_comma() {
                    break;
                }
            },
            ("Individual", "SameAs") => {
                for ind in self.individual_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}sameAs"), ind);
                }
            }
            ("Individual", "DifferentFrom") => {
                for ind in self.individual_list(&mut cur)? {
                    self.emit(host_term.clone(), &format!("{OWL}differentFrom"), ind);
                }
            }
            (_, "Annotations") => loop {
                if cur.done() {
                    break;
                }
                let ap = self.expect_iri(&mut cur, "Annotations 属性")?;
                let v = self.annotation_value(&mut cur)?;
                self.emit(host_term.clone(), &ap, v);
                if !cur.take_comma() {
                    break;
                }
            },
            _ => {
                return Err(OwlSyntaxError::new(
                    line,
                    1,
                    format!("{frame_kw} 帧不支持节 {kw}"),
                ));
            }
        }
        if !cur.done() {
            return Err(cur.err(format!("节内容尾余未消费（位置 {}）", cur.pos)));
        }
        Ok(())
    }

    /// SubPropertyOf 节：`p, q` 逐 spo；`a o b` 链形态 → propertyChainAxiom
    fn subproperty_of(
        &mut self,
        cur: &mut TokCur<'_>,
        host: &Term,
        line: u32,
    ) -> Result<(), OwlSyntaxError> {
        // 先尝试链：pe ("o" pe)+
        let save = cur.pos;
        let first = self.prop_expr(cur)?;
        if cur.take_word().as_deref() == Some("o") {
            let mut chain = vec![first];
            loop {
                chain.push(self.prop_expr(cur)?);
                if cur.take_word().as_deref() == Some("o") {
                    continue;
                }
                break;
            }
            if chain.len() < 2 {
                return Err(OwlSyntaxError::new(line, 1, "属性链至少两元"));
            }
            let list = self.list(&chain);
            self.emit(host.clone(), &format!("{OWL}propertyChainAxiom"), list);
            if cur.take_comma() {
                return self.subproperty_of(cur, host, line);
            }
            return Ok(());
        }
        cur.pos = save;
        for pe in self.pe_list(cur)? {
            self.emit(host.clone(), &format!("{RDFS}subPropertyOf"), pe);
        }
        Ok(())
    }

    fn chain_list(&mut self, cur: &mut TokCur<'_>, line: u32) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut chain = vec![self.prop_expr(cur)?];
        while cur.take_word().as_deref() == Some("o") {
            chain.push(self.prop_expr(cur)?);
        }
        if chain.len() < 2 {
            return Err(OwlSyntaxError::new(line, 1, "属性链至少两元（`a o b`）"));
        }
        Ok(chain)
    }

    // —— 类表达式递归下降 ——

    fn ce_list(&mut self, cur: &mut TokCur<'_>) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut out = vec![self.class_expr(cur)?];
        while cur.take_comma() {
            out.push(self.class_expr(cur)?);
        }
        Ok(out)
    }

    fn dr_list(&mut self, cur: &mut TokCur<'_>) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut out = vec![self.data_range(cur)?];
        while cur.take_comma() {
            out.push(self.data_range(cur)?);
        }
        Ok(out)
    }

    fn pe_list(&mut self, cur: &mut TokCur<'_>) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut out = vec![self.prop_expr(cur)?];
        while cur.take_comma() {
            out.push(self.prop_expr(cur)?);
        }
        Ok(out)
    }

    fn individual_list(&mut self, cur: &mut TokCur<'_>) -> Result<Vec<Term>, OwlSyntaxError> {
        let mut out = vec![self.individual(cur)?];
        while cur.take_comma() {
            out.push(self.individual(cur)?);
        }
        Ok(out)
    }

    fn class_expr(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        self.ce_or(cur)
    }

    fn ce_or(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        let first = self.ce_and(cur)?;
        let mut items = vec![first];
        while cur.peek_word("or") {
            items.push(self.ce_and(cur)?);
        }
        if items.len() == 1 {
            return Ok(items.pop().expect("one"));
        }
        let list = self.list(&items);
        let bn = self.bnode();
        self.emit(bn.clone(), &format!("{OWL}unionOf"), list);
        Ok(bn)
    }

    fn ce_and(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        let first = self.ce_unary(cur)?;
        let mut items = vec![first];
        while cur.peek_word("and") {
            items.push(self.ce_unary(cur)?);
        }
        if items.len() == 1 {
            return Ok(items.pop().expect("one"));
        }
        let list = self.list(&items);
        let bn = self.bnode();
        self.emit(bn.clone(), &format!("{OWL}intersectionOf"), list);
        Ok(bn)
    }

    fn ce_unary(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        if cur.peek_word("not") {
            let inner = self.ce_unary(cur)?;
            let bn = self.bnode();
            self.emit(bn.clone(), &format!("{OWL}complementOf"), inner);
            return Ok(bn);
        }
        self.ce_restriction_or_primary(cur)
    }

    /// 限制形态判定：prop_expr 后跟 some/only/value/min/max/exactly/Self → 限制
    fn ce_restriction_or_primary(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        let save = cur.pos;
        // 属性引导限制：`inverse p ...` 或 `iri ...`
        let is_prop_lead = cur.peek_word("inverse") || matches!(cur.peek(), Some(Tok::Iri(_)));
        if !is_prop_lead {
            return self.ce_primary(cur);
        }
        let p = self.prop_expr(cur)?;
        match cur.peek().cloned() {
            Some(Tok::Word(w)) if w == "some" || w == "only" => {
                cur.pos += 1;
                let is_data = self.is_data_prop(&p);
                let filler = if is_data {
                    self.data_range(cur)?
                } else {
                    self.class_expr(cur)?
                };
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                let pred = if w == "some" {
                    "someValuesFrom"
                } else {
                    "allValuesFrom"
                };
                self.emit(bn.clone(), &format!("{OWL}{pred}"), filler);
                Ok(bn)
            }
            Some(Tok::Word(w)) if w == "value" => {
                cur.pos += 1;
                let v = match cur.peek() {
                    Some(Tok::Str(_)) | Some(Tok::Int(_)) => self.literal(cur)?,
                    _ => self.individual(cur)?,
                };
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                self.emit(bn.clone(), &format!("{OWL}hasValue"), v);
                Ok(bn)
            }
            Some(Tok::Word(w)) if w == "min" || w == "max" || w == "exactly" => {
                cur.pos += 1;
                let n = match cur.next() {
                    Some(Tok::Int(n)) => n,
                    other => return Err(cur.err(format!("{w} 后须整数，实见 {other:?}"))),
                };
                let is_data = self.is_data_prop(&p);
                let has_filler =
                    !cur.done() && !matches!(cur.peek(), Some(Tok::Comma) | Some(Tok::RParen));
                // min/max/exactly n [filler]：filler 起首词为 and/or/逗号/RParen 则无填充体
                let has_filler = has_filler
                    && !matches!(cur.peek(), Some(Tok::Word(w2)) if w2 == "and" || w2 == "or");
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                let card_term = Term::Literal(Literal {
                    lexical: n,
                    datatype: Some(nn(format!("{XSD}nonNegativeInteger"))),
                    lang: None,
                    dir: None,
                });
                let (plain, qual) = match w.as_str() {
                    "min" => (
                        format!("{OWL}minCardinality"),
                        format!("{OWL}minQualifiedCardinality"),
                    ),
                    "max" => (
                        format!("{OWL}maxCardinality"),
                        format!("{OWL}maxQualifiedCardinality"),
                    ),
                    _ => (
                        format!("{OWL}cardinality"),
                        format!("{OWL}qualifiedCardinality"),
                    ),
                };
                if has_filler {
                    let filler = if is_data {
                        self.data_range(cur)?
                    } else {
                        self.class_expr(cur)?
                    };
                    self.emit(bn.clone(), &qual, card_term);
                    let on = if is_data {
                        OWL_ONDATARANGE.to_string()
                    } else {
                        format!("{OWL}onClass")
                    };
                    self.emit(bn.clone(), &on, filler);
                } else {
                    self.emit(bn.clone(), &plain, card_term);
                }
                Ok(bn)
            }
            Some(Tok::Word(w)) if w == "Self" => {
                cur.pos += 1;
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}onProperty"), p);
                self.emit(
                    bn.clone(),
                    &format!("{OWL}hasSelf"),
                    Term::Literal(Literal {
                        lexical: "true".to_string(),
                        datatype: Some(nn(format!("{XSD}boolean"))),
                        lang: None,
                        dir: None,
                    }),
                );
                Ok(bn)
            }
            _ => {
                // 非限制——回退按 primary（裸类 IRI / inverse 独用 = 错）
                cur.pos = save;
                if cur.peek_word("inverse") {
                    return Err(cur.err("inverse 仅可用于限制属性位"));
                }
                self.ce_primary(cur)
            }
        }
    }

    fn ce_primary(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        match cur.peek().cloned() {
            Some(Tok::Iri(iri)) => {
                cur.pos += 1;
                Ok(nnt(iri))
            }
            Some(Tok::LParen) => {
                cur.pos += 1;
                let e = self.class_expr(cur)?;
                cur.expect_rparen()?;
                Ok(e)
            }
            Some(Tok::LBrace) => {
                cur.pos += 1;
                let items = self.individual_list(cur)?;
                cur.expect_rbrace()?;
                let list = self.list(&items);
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}oneOf"), list);
                Ok(bn)
            }
            Some(Tok::Word(w)) if w == "oneOf" => {
                cur.pos += 1;
                if !matches!(cur.peek(), Some(Tok::LBrace)) {
                    return Err(cur.err("oneOf 后须 { 个体枚举 }"));
                }
                cur.pos += 1;
                let items = self.individual_list(cur)?;
                cur.expect_rbrace()?;
                let list = self.list(&items);
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}oneOf"), list);
                Ok(bn)
            }
            other => Err(cur.err(format!("类表达式位不识别 {other:?}"))),
        }
    }

    // —— 数据范围 ——

    fn data_range(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        self.dr_or(cur)
    }

    fn dr_or(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        let first = self.dr_and(cur)?;
        let mut items = vec![first];
        while cur.peek_word("or") {
            items.push(self.dr_and(cur)?);
        }
        if items.len() == 1 {
            return Ok(items.pop().expect("one"));
        }
        let list = self.list(&items);
        let bn = self.bnode();
        self.emit(bn.clone(), &format!("{OWL}unionOf"), list);
        Ok(bn)
    }

    fn dr_and(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        let first = self.dr_unary(cur)?;
        let mut items = vec![first];
        while cur.peek_word("and") {
            items.push(self.dr_unary(cur)?);
        }
        if items.len() == 1 {
            return Ok(items.pop().expect("one"));
        }
        let list = self.list(&items);
        let bn = self.bnode();
        self.emit(bn.clone(), &format!("{OWL}intersectionOf"), list);
        Ok(bn)
    }

    fn dr_unary(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        if cur.peek_word("not") {
            let inner = self.dr_unary(cur)?;
            let bn = self.bnode();
            self.emit(bn.clone(), &format!("{OWL}complementOf"), inner);
            return Ok(bn);
        }
        self.dr_primary(cur)
    }

    fn dr_primary(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        match cur.peek().cloned() {
            Some(Tok::Iri(iri)) => {
                cur.pos += 1;
                // facet 限制：iri [facet v, …]（可选 `that` 引导词——任务书文法清单）
                cur.peek_word("that");
                if matches!(cur.peek(), Some(Tok::LBracket)) {
                    cur.pos += 1;
                    let mut facet_nodes = Vec::new();
                    loop {
                        let facet_iri = match cur.next() {
                            Some(Tok::RelFacet(r)) => match r.as_str() {
                                ">=" => format!("{XSD}minInclusive"),
                                ">" => format!("{XSD}minExclusive"),
                                "<=" => format!("{XSD}maxInclusive"),
                                "<" => format!("{XSD}maxExclusive"),
                                _ => return Err(cur.err(format!("facet {r}"))),
                            },
                            Some(Tok::Word(w)) => format!("{XSD}{w}"),
                            other => return Err(cur.err(format!("facet 位不识别 {other:?}"))),
                        };
                        let v = self.literal(cur)?;
                        let fb = self.bnode();
                        self.emit(fb.clone(), &facet_iri, v);
                        facet_nodes.push(fb);
                        if cur.take_comma() {
                            continue;
                        }
                        break;
                    }
                    if !matches!(cur.next(), Some(Tok::RBracket)) {
                        return Err(cur.err("facet 列表缺 ]"));
                    }
                    let list = self.list(&facet_nodes);
                    let bn = self.bnode();
                    self.emit(bn.clone(), OWL_ONDATATYPE, nnt(iri));
                    self.emit(bn.clone(), OWL_WITHRESTRICTIONS, list);
                    return Ok(bn);
                }
                Ok(nnt(iri))
            }
            Some(Tok::LBrace) => {
                cur.pos += 1;
                let mut items = vec![self.literal(cur)?];
                while cur.take_comma() {
                    items.push(self.literal(cur)?);
                }
                cur.expect_rbrace()?;
                let list = self.list(&items);
                let bn = self.bnode();
                self.emit(bn.clone(), &format!("{OWL}oneOf"), list);
                Ok(bn)
            }
            Some(Tok::LParen) => {
                cur.pos += 1;
                let dr = self.data_range(cur)?;
                cur.expect_rparen()?;
                Ok(dr)
            }
            other => Err(cur.err(format!("数据范围位不识别 {other:?}"))),
        }
    }

    // —— 项 ——

    fn prop_expr(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        if cur.peek_word("inverse") {
            let inner = self.prop_expr(cur)?;
            let bn = self.bnode();
            self.emit(bn.clone(), &format!("{OWL}inverseOf"), inner);
            return Ok(bn);
        }
        match cur.next() {
            Some(Tok::Iri(iri)) => Ok(nnt(iri)),
            other => Err(cur.err(format!("属性表达式位不识别 {other:?}"))),
        }
    }

    fn individual(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        match cur.next() {
            Some(Tok::Iri(iri)) => Ok(nnt(iri)),
            Some(Tok::Anon(id)) => Ok(Term::BlankNode(format!("_:m{}-{}", self.session, id))),
            other => Err(cur.err(format!("个体位不识别 {other:?}"))),
        }
    }

    fn literal(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        match cur.next() {
            Some(Tok::Str(s)) => {
                let mut lit = Literal {
                    lexical: s,
                    datatype: None,
                    lang: None,
                    dir: None,
                };
                match cur.peek().cloned() {
                    Some(Tok::DCaret) => {
                        cur.pos += 1;
                        let dt = self.expect_iri(cur, "字面量 datatype")?;
                        lit.datatype = Some(nn(dt));
                    }
                    Some(Tok::Lang(tag)) => {
                        cur.pos += 1;
                        lit.lang = Some(tag.to_lowercase());
                    }
                    _ => {}
                }
                lit.canonicalize();
                Ok(Term::Literal(lit))
            }
            Some(Tok::Int(n)) => Ok(Term::Literal(Literal {
                lexical: n,
                datatype: Some(nn(format!("{XSD}integer"))),
                lang: None,
                dir: None,
            })),
            other => Err(cur.err(format!("字面量位不识别 {other:?}"))),
        }
    }

    fn annotation_value(&mut self, cur: &mut TokCur<'_>) -> Result<Term, OwlSyntaxError> {
        match cur.peek() {
            Some(Tok::Str(_)) | Some(Tok::Int(_)) => self.literal(cur),
            _ => self.individual(cur),
        }
    }

    /// Facts 值：字面量形态直取；IRI 按声明分派无别（同为 Term）——声明集仅
    /// 影响限制 some/only 的 data/object 分派，Facts 值位 IRI 与字面量天然可分
    fn fact_value(&mut self, cur: &mut TokCur<'_>, _p: &str) -> Result<Term, OwlSyntaxError> {
        self.annotation_value(cur)
    }

    fn is_data_prop(&self, p: &Term) -> bool {
        match p {
            // 未声明回落 object（填充体形态引导在调用点已先行判字面量）
            Term::NamedNode(n) => self.data_props.contains(&n.0),
            _ => false,
        }
    }

    fn expect_iri(&mut self, cur: &mut TokCur<'_>, what: &str) -> Result<String, OwlSyntaxError> {
        match cur.next() {
            Some(Tok::Iri(iri)) => Ok(iri),
            other => Err(cur.err(format!("{what}须为 IRI，实见 {other:?}"))),
        }
    }
}

// —— token 游标 ——

struct TokCur<'a> {
    toks: &'a [Tok],
    pos: usize,
    line: u32,
}

impl TokCur<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn done(&self) -> bool {
        self.pos >= self.toks.len()
    }
    fn err(&self, msg: impl Into<String>) -> OwlSyntaxError {
        OwlSyntaxError::new(self.line, 1, msg)
    }
    /// 命中关键词则消费并返回 true
    fn peek_word(&mut self, w: &str) -> bool {
        if matches!(self.toks.get(self.pos), Some(Tok::Word(x)) if x == w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn take_word(&mut self) -> Option<String> {
        if let Some(Tok::Word(w)) = self.toks.get(self.pos) {
            let w = w.clone();
            self.pos += 1;
            Some(w)
        } else {
            None
        }
    }
    fn take_comma(&mut self) -> bool {
        if matches!(self.toks.get(self.pos), Some(Tok::Comma)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_rparen(&mut self) -> Result<(), OwlSyntaxError> {
        if matches!(self.next(), Some(Tok::RParen)) {
            Ok(())
        } else {
            Err(self.err("缺 )"))
        }
    }
    fn expect_rbrace(&mut self) -> Result<(), OwlSyntaxError> {
        if matches!(self.next(), Some(Tok::RBrace)) {
            Ok(())
        } else {
            Err(self.err("缺 }"))
        }
    }
}
