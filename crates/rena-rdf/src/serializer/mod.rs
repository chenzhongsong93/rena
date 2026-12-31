//! RdfSerializer trait + 格式实现（决策 D4：io::Write 输出；QuadRef 借用形态留 v2 性能轮）

// 批 AM（ADR-AM3）：star 族/行族/canonical 序列化器恒编入（核心面，无 gate）。
pub mod canonical;
pub mod nquads;
pub mod nquads_star;
pub mod ntriples;
pub mod ntriples_star;
pub mod trig;
pub mod trig_star;
pub mod turtle;
pub mod turtle_star;

pub use ntriples_star::NTriplesStarSerializer;
pub use trig_star::TriGStarSerializer;

// 批 AM（ADR-AM3）：jsonld/rdfxml/rdfa 三格式序列化器 feature gate 化——
// 与 parser 侧同名 feature 成对开闭（default 全开，既有消费方零感知）。
#[cfg(feature = "format-jsonld")]
pub mod jsonld;
#[cfg(feature = "format-rdfa")]
pub mod rdfa;
#[cfg(feature = "format-rdfxml")]
pub mod rdfxml;

use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Literal, NamedNode, Quad, Term};

/// 与 RdfParser 对称的序列化 trait：格式标识 + 流式写出到 io::Write
pub trait RdfSerializer: Send + Sync {
    fn format(&self) -> RdfFormat;
    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        writer: &mut dyn std::io::Write,
    ) -> Result<(), RdfError>;
}

pub(crate) fn ioerr(e: std::io::Error) -> RdfError {
    RdfError::Serialize(e.to_string())
}

/// 递归检测 RDF Term 是否包含 RDF 1.2 `TripleTerm`（`G1` 导出格式协商前置门禁）。
pub fn term_contains_triple(term: &Term) -> bool {
    let mut stack = vec![term];
    while let Some(cur) = stack.pop() {
        if let Term::Triple(tt) = cur {
            let _ = tt;
            return true;
        }
    }
    false
}

/// 递归检测 RDF Quad 是否包含 RDF 1.2 `TripleTerm`。
pub fn quad_contains_triple(quad: &Quad) -> bool {
    term_contains_triple(&quad.s) || term_contains_triple(&quad.o)
}

/// 对不支持 RDF 1.2 `TripleTerm` 的全图序列化格式（`jsonld` / `yamlld` / `toon`）执行 Fail-Closed 拦截。
pub fn ensure_no_triple_terms_for_format<'a>(
    quads: impl IntoIterator<Item = &'a Quad>,
    format_name: &str,
) -> Result<(), RdfError> {
    if quads.into_iter().any(quad_contains_triple) {
        return Err(RdfError::TripleTermFormatUnsupported(
            format_name.to_string(),
        ));
    }
    Ok(())
}

/// term → N-Triples 词法（各序列化器共用；控制字符/引号/反斜杠转义，非 ASCII 直出 UTF-8）
pub(crate) fn write_term(t: &Term, w: &mut dyn std::io::Write) -> Result<(), RdfError> {
    match t {
        Term::NamedNode(n) => write!(w, "<{}>", n.0).map_err(ioerr),
        Term::BlankNode(b) => write_blank_node(b, w),
        Term::Literal(Literal {
            lexical,
            datatype,
            lang,
            dir,
        }) => {
            write!(w, "\"").map_err(ioerr)?;
            for c in lexical.chars() {
                match c {
                    '"' => write!(w, "\\\"").map_err(ioerr)?,
                    '\\' => write!(w, "\\\\").map_err(ioerr)?,
                    '\n' => write!(w, "\\n").map_err(ioerr)?,
                    '\r' => write!(w, "\\r").map_err(ioerr)?,
                    '\t' => write!(w, "\\t").map_err(ioerr)?,
                    c if (c as u32) < 0x20 => write!(w, "\\u{:04X}", c as u32).map_err(ioerr)?,
                    c => write!(w, "{c}").map_err(ioerr)?,
                }
            }
            write!(w, "\"").map_err(ioerr)?;
            if let Some(l) = lang {
                write!(w, "@{l}").map_err(ioerr)?;
                // RDF 1.2 base direction 后缀（批 P / ADR-P1）；canonical 不变式：
                // dir 置位 ⇒ lang 必置位（摄入边界 split_lang_dir 成对产出）
                if let Some(d) = dir {
                    write!(w, "--{}", d.as_str()).map_err(ioerr)?;
                }
            } else {
                debug_assert!(dir.is_none(), "dir 置位须伴 lang（canonical 不变式）");
                if let Some(d) = datatype {
                    write!(w, "^^<{}>", d.0).map_err(ioerr)?;
                }
            }
            Ok(())
        }
        // 非 star 序列化器（NT/NQ/Turtle/TriG/RDF/XML/JSON-LD/RDFa）遇 Triple 返回 Err，
        // 防止静默截断；star 输出经 turtle_star::write_star_term，不走本函数此分支
        Term::Triple(_) => Err(RdfError::Serialize(
            "triple term requires Turtle-star/NT-star serializer".into(),
        )),
    }
}

/// RDF 1.1 BLANK_NODE_LABEL：内部裸标签与历史 `_:label` 共用同一词法身份。
/// 非法标签拒绝，不能把空白/控制字符写成其它 RDF token。
pub(crate) fn blank_node_label(value: &str) -> Result<&str, RdfError> {
    let label = value.strip_prefix("_:").unwrap_or(value);
    let mut chars = label.chars();
    let valid_first = chars
        .next()
        .is_some_and(|c| pn_chars_base(c) || c == '_' || c.is_ascii_digit());
    if !valid_first || label.ends_with('.') || !chars.all(|c| pn_chars(c) || c == '.') {
        return Err(RdfError::Serialize("invalid blank node label".into()));
    }
    Ok(label)
}

pub(crate) fn write_blank_node(value: &str, w: &mut dyn std::io::Write) -> Result<(), RdfError> {
    write!(w, "_:{}", blank_node_label(value)?).map_err(ioerr)
}

/// 单次响应的 blank 词法身份目录。只记录标签，不预收集整个 quad 流。
/// 原始 `b` 和 `_:b` 在 Term::Eq 中不同，不能默默合并成同一输出节点。
#[derive(Default)]
pub(crate) struct BlankNodeScope(std::collections::HashMap<String, bool>);

impl BlankNodeScope {
    pub(crate) fn validate_quad(&mut self, quad: &Quad) -> Result<(), RdfError> {
        self.validate_term(&quad.s)?;
        self.validate_term(&quad.o)
    }

    pub(crate) fn validate_term(&mut self, term: &Term) -> Result<(), RdfError> {
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            match term {
                Term::BlankNode(raw) => {
                    let label = blank_node_label(raw)?;
                    let prefixed = raw.starts_with("_:");
                    match self.0.entry(label.to_owned()) {
                        std::collections::hash_map::Entry::Occupied(entry)
                            if *entry.get() != prefixed =>
                        {
                            return Err(RdfError::Serialize(
                                "blank node prefix normalization collision".into(),
                            ));
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(prefixed);
                        }
                        _ => {}
                    }
                }
                Term::Triple(triple) => {
                    pending.push(triple.s());
                    pending.push(triple.o());
                }
                _ => {}
            }
        }
        Ok(())
    }
}

// W3C PN_CHARS_BASE 的 Unicode 范围，不用 is_alphabetic 的近似集合。
fn pn_chars_base(c: char) -> bool {
    matches!(c,
        'A'..='Z' | 'a'..='z' | '\u{00C0}'..='\u{00D6}' | '\u{00D8}'..='\u{00F6}'
        | '\u{00F8}'..='\u{02FF}' | '\u{0370}'..='\u{037D}' | '\u{037F}'..='\u{1FFF}'
        | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}'
        | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
        | '\u{10000}'..='\u{EFFFF}')
}

fn pn_chars(c: char) -> bool {
    pn_chars_base(c)
        || c.is_ascii_digit()
        || matches!(c, '_' | '-' | '\u{00B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}')
}

/// 校验 RDF 1.2 结构约束（NTriplesStarSerializer / TriGStarSerializer 共用）：
/// - 主语位置（顶层或 `Term::Triple` 内部主语）拒绝 `Term::Triple` 与 `Term::Literal`；
/// - 含方向标签 `dir` 的字面量必须配非空 `lang`；非空语言标签才合法；
/// - 禁止显式 `^^rdf:langString` / `^^rdf:dirLangString` 类型字面量（RDF 1.2 §3）。
pub(crate) fn validate_star_term(term: &Term, subject_pos: bool) -> Result<(), RdfError> {
    match term {
        Term::Triple(_) if subject_pos => Err(RdfError::Serialize(
            "RDF 1.2 forbids triple terms in subject position".into(),
        )),
        Term::Literal(_) if subject_pos => Err(RdfError::Serialize(
            "RDF 1.2 forbids literals in subject position".into(),
        )),
        Term::Literal(l) => {
            if matches!(l.lang.as_deref(), Some("")) {
                return Err(RdfError::Serialize(
                    "RDF 1.2 language tag must not be empty".into(),
                ));
            }
            if l.dir.is_some() && l.lang.is_none() {
                return Err(RdfError::Serialize(
                    "RDF 1.2 directional literal requires non-empty language tag".into(),
                ));
            }
            if l.lang.is_none()
                && l.datatype.as_ref().is_some_and(|d| {
                    d.0 == crate::term::RDF_LANG_STRING || d.0 == crate::term::RDF_DIR_LANG_STRING
                })
            {
                return Err(RdfError::Serialize(
                    "RDF 1.2 forbids explicit rdf:langString/rdf:dirLangString datatype".into(),
                ));
            }
            Ok(())
        }
        Term::Triple(tt) => {
            validate_star_term(tt.s(), true)?;
            validate_star_term(tt.o(), false)
        }
        _ => Ok(()),
    }
}

pub(crate) fn validate_star_quad(quad: &Quad) -> Result<(), RdfError> {
    validate_star_term(&quad.s, true)?;
    validate_star_term(&quad.o, false)
}

/// 逐行 `s p o [g] .` 形态（NT/NQ/Turtle 三个序列化器共用的最小合法输出）
pub(crate) fn write_line(
    g: Option<&NamedNode>,
    s: &Term,
    p: &NamedNode,
    o: &Term,
    w: &mut dyn std::io::Write,
) -> Result<(), RdfError> {
    write_term(s, w)?;
    write!(w, " <{}> ", p.0).map_err(ioerr)?;
    write_term(o, w)?;
    if let Some(g) = g {
        write!(w, " <{}>", g.0).map_err(ioerr)?;
    }
    writeln!(w, " .").map_err(ioerr)
}
