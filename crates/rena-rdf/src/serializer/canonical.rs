//! canonical 词法形态写器（v3 批 U2 / ADR-U2-1，Debt #67 清偿）。
//!
//! 口径 = vendored W3C RDF 1.2 c14n 双树（rdf-n-triples/c14n + rdf-n-quads/c14n
//! 各 41 条活动条目（upstream 各注释 lantag_with_subtag 一条；批 U 台账 43 为取证误计，以实测为准），`rdft:TestNTriples/NQuadsPositiveC14N）逐字实证规则集
//! （台账 docs/ledger/batchU-v3-direction-eval.md §1.1）：
//!
//! - C1  行式 `s p o [g] .` 单空格分隔、LF 行尾、注释摘除（摄入层天然）；
//! - C2  **文档序保持，不排序**（写器按调用方迭代序逐行直出）；
//! - C3  短转义 `\b \t \n \f \r \" \\`（RDF 1.2 ECHAR 含 \b \f）；
//! - C4  其余 C0(0x00-1F) + DEL(0x7F) + U+FFFE/U+FFFF → `\uXXXX` 大写 4 位；
//! - C5  其余全 raw UTF-8（含其它 plane 非字符位 …FFFD 等，套件实证不转义）；
//! - C6  xsd:string datatype 省略（摄入边界 normalize_datatype 已归一，
//!   本写器对显式 `^^xsd:string` 亦防御性省略）；
//! - C7  lang tag 整串 ASCII 小写（含 `--ltr`/`--rtl` 后缀——摄入保原文，
//!   canonical 呈现小写）；
//! - C8  IRI raw 直出（不转义）；
//! - C9  triple term `<<( s p o )>>` 垫单空格（与 write_star_term 同形）；
//! - C10 bnode 标签保持（裸/历史前缀统一为一个 `_:`, 校验词法；无 URDNA2015 重标定）。
//!
//! 与既有 `write_term` 的差集仅四件呈现臂（\b/\f 短转义、0x7F/FFFE/FFFF 转义、
//! lang 小写化）——默认写器行为不动（roundtrip 零退化红线），canonical 为独立变体。
//! 消费面：w3c_rdf12_suite c14n runner 臂（比对 = 行尾归一后逐字文本相等）。

use crate::error::RdfError;
use crate::term::{Quad, Term, XSD_STRING};

use super::ioerr;

/// quad 迭代 → canonical NT/NQ 行式文本（文档序 = 迭代序，g=Some 出四元组行）
pub fn write_quads_canonical<'a>(
    quads: impl Iterator<Item = &'a Quad>,
    w: &mut dyn std::io::Write,
) -> Result<(), RdfError> {
    let mut scope = super::BlankNodeScope::default();
    for q in quads {
        scope.validate_quad(q)?;
        write_term_canonical_validated(&q.s, w)?;
        write!(w, " <{}> ", q.p.0).map_err(ioerr)?;
        write_term_canonical_validated(&q.o, w)?;
        if let Some(g) = &q.g {
            write!(w, " <{}>", g.0).map_err(ioerr)?;
        }
        writeln!(w, " .").map_err(ioerr)?;
    }
    Ok(())
}

/// 便捷入口：quads → canonical String（runner/差分面消费形态）
pub fn quads_to_canonical_string(quads: &[Quad]) -> Result<String, RdfError> {
    let mut buf = Vec::new();
    write_quads_canonical(quads.iter(), &mut buf)?;
    String::from_utf8(buf).map_err(|e| RdfError::Serialize(e.to_string()))
}

/// term 级 canonical 词法（Triple 递归 `<<( ... )>>`——NT/NQ 1.2 c14n 面含
/// triple-term 用例；subject 位 Triple 的 NT 1.2 合法性约束由读侧保证，写侧不校验，
/// 与 write_star_term 职责分离口径一致）
pub fn write_term_canonical(t: &Term, w: &mut dyn std::io::Write) -> Result<(), RdfError> {
    super::BlankNodeScope::default().validate_term(t)?;
    write_term_canonical_validated(t, w)
}

fn write_term_canonical_validated(t: &Term, w: &mut dyn std::io::Write) -> Result<(), RdfError> {
    match t {
        Term::NamedNode(n) => write!(w, "<{}>", n.0).map_err(ioerr),
        Term::BlankNode(b) => super::write_blank_node(b, w),
        Term::Literal(l) => {
            write!(w, "\"").map_err(ioerr)?;
            for c in l.lexical.chars() {
                match c {
                    '"' => write!(w, "\\\"").map_err(ioerr)?,
                    '\\' => write!(w, "\\\\").map_err(ioerr)?,
                    '\u{08}' => write!(w, "\\b").map_err(ioerr)?,
                    '\t' => write!(w, "\\t").map_err(ioerr)?,
                    '\n' => write!(w, "\\n").map_err(ioerr)?,
                    '\u{0C}' => write!(w, "\\f").map_err(ioerr)?,
                    '\r' => write!(w, "\\r").map_err(ioerr)?,
                    c if (c as u32) < 0x20
                        || c as u32 == 0x7F
                        || c == '\u{FFFE}'
                        || c == '\u{FFFF}' =>
                    {
                        write!(w, "\\u{:04X}", c as u32).map_err(ioerr)?
                    }
                    c => write!(w, "{c}").map_err(ioerr)?,
                }
            }
            write!(w, "\"").map_err(ioerr)?;
            if let Some(lang) = &l.lang {
                // C7：lang 整串小写；dir 后缀经 BaseDir::as_str 本为小写
                write!(w, "@{}", lang.to_ascii_lowercase()).map_err(ioerr)?;
                if let Some(d) = &l.dir {
                    write!(w, "--{}", d.as_str()).map_err(ioerr)?;
                }
            } else if let Some(d) = &l.datatype {
                // C6：xsd:string 防御性省略（摄入边界已归一，双保险）
                if d.0 != XSD_STRING {
                    write!(w, "^^<{}>", d.0).map_err(ioerr)?;
                }
            }
            Ok(())
        }
        Term::Triple(tt) => {
            write!(w, "<<( ").map_err(ioerr)?;
            write_term_canonical_validated(tt.s(), w)?;
            write!(w, " <{}> ", tt.p.0).map_err(ioerr)?;
            write_term_canonical_validated(tt.o(), w)?;
            write!(w, " )>>").map_err(ioerr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{BaseDir, Literal, NamedNode};
    use crate::TripleTerm;

    fn lit(lexical: &str) -> Term {
        Term::Literal(Literal {
            lexical: lexical.into(),
            datatype: None,
            lang: None,
            dir: None,
        })
    }

    fn to_s(t: &Term) -> String {
        let mut buf = Vec::new();
        write_term_canonical(t, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    // C3 短转义七件：\b \t \n \f \r \" \\
    #[test]
    fn echar_short_escapes() {
        assert_eq!(
            to_s(&lit("\u{08}\t\n\u{0C}\r\"\\")),
            "\"\\b\\t\\n\\f\\r\\\"\\\\\""
        );
    }

    // C4 其余 C0 + DEL + U+FFFE/U+FFFF → \uXXXX 大写
    #[test]
    fn uchar_uppercase_escapes() {
        assert_eq!(
            to_s(&lit("\u{00}\u{0B}\u{1F}\u{7F}")),
            "\"\\u0000\\u000B\\u001F\\u007F\""
        );
        assert_eq!(to_s(&lit("\u{FFFE}\u{FFFF}")), "\"\\uFFFE\\uFFFF\"");
    }

    // C5 raw UTF-8 还原（含其它 plane …FFFD 非字符位不转义）
    #[test]
    fn raw_utf8_passthrough() {
        assert_eq!(
            to_s(&lit("裴澈f\u{FFFD}\u{10FFFD}")),
            "\"裴澈f\u{FFFD}\u{10FFFD}\""
        );
    }

    // C6 显式 xsd:string 省略（防御臂——摄入归一外的直构造面）
    #[test]
    fn xsd_string_omitted() {
        let t = Term::Literal(Literal {
            lexical: "s".into(),
            datatype: Some(NamedNode::new(XSD_STRING)),
            lang: None,
            dir: None,
        });
        assert_eq!(to_s(&t), "\"s\"");
        let d = Term::Literal(Literal {
            lexical: "1".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        });
        assert_eq!(
            to_s(&d),
            "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        );
    }

    // C7 lang 整串小写（含 --ltr 后缀）
    #[test]
    fn lang_lowercased() {
        let t = Term::Literal(Literal {
            lexical: "chat".into(),
            datatype: None,
            lang: Some("EN-GB".into()),
            dir: Some(BaseDir::Ltr),
        });
        assert_eq!(to_s(&t), "\"chat\"@en-gb--ltr");
    }

    // C9 triple term 垫空格 + 内层递归 canonical；C10 bnode 原样
    #[test]
    fn triple_term_padded_bnode_verbatim() {
        let tt = Term::Triple(
            TripleTerm::new(
                Term::NamedNode(NamedNode::new("http://example.com/s1")),
                NamedNode::new("http://example.com/p1"),
                Term::BlankNode("_:o1".into()),
            )
            .into(),
        );
        assert_eq!(
            to_s(&tt),
            "<<( <http://example.com/s1> <http://example.com/p1> _:o1 )>>"
        );
    }

    // C1/C2 行式单空格 + 文档序保持（不排序——字典序逆序输入实证）
    #[test]
    fn lines_document_order_preserved() {
        let quads = vec![
            Quad {
                g: None,
                s: Term::NamedNode(NamedNode::new("http://a.example/s2")),
                p: NamedNode::new("http://a.example/p"),
                o: lit("2"),
            },
            Quad {
                g: Some(NamedNode::new("http://a.example/g")),
                s: Term::NamedNode(NamedNode::new("http://a.example/s1")),
                p: NamedNode::new("http://a.example/p"),
                o: lit("1"),
            },
        ];
        let out = quads_to_canonical_string(&quads).unwrap();
        assert_eq!(
            out,
            "<http://a.example/s2> <http://a.example/p> \"2\" .\n\
             <http://a.example/s1> <http://a.example/p> \"1\" <http://a.example/g> .\n"
        );
    }
}
