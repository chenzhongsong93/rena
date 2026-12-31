//! TriG 解析器（RDF 1.1 TriG：`GRAPH <g> { }` 显式关键字 + `<g> { }` 简写两式、
//! 默认图语句与图块混排、同图名多块追加、空图块）
//!
//! 复用 `TurtleDoc` 状态机：图块只是包一层 `cur_graph` 上下文，块内语句与
//! Turtle 语句级处理完全一致。bnode 图名 v1 不支持（与 T1 N-Quads 一致报错）。

use super::lexer::Tok;
use super::turtle::TurtleDoc;
use super::{RdfFormat, RdfParser};
use crate::error::RdfError;
use crate::term::{NamedNode, Quad, Term};

pub struct TriGParser;

/// TriG 1.2 解析器（批 P / ADR-P3）：TurtleDoc star 通路（RDF 1.2 全语法面——
/// reifiedTriple/tripleTerm/annotation/VERSION/@dir）+ 图块结构。
/// 1.1 TriGParser 逐字不动（star=false，1.1 套件零退化铁线）。
pub struct TriGStarParser;

impl TriGParser {
    /// 解析 TriG 1.1 并同时收集显式声明的全部具名图（含空图 `GRAPH <g> {}`）。
    pub fn parse_with_declared_graphs(
        reader: &[u8],
        base: Option<&str>,
    ) -> (Vec<NamedNode>, Vec<Result<Quad, RdfError>>) {
        parse_trig_inner(reader, base, false)
    }
}

impl TriGStarParser {
    /// 解析 TriG 1.2 并同时收集显式声明的全部具名图（含空图 `GRAPH <g> {}`）。
    pub fn parse_with_declared_graphs(
        reader: &[u8],
        base: Option<&str>,
    ) -> (Vec<NamedNode>, Vec<Result<Quad, RdfError>>) {
        parse_trig_inner(reader, base, true)
    }
}

fn parse_trig_inner(
    reader: &[u8],
    base: Option<&str>,
    star: bool,
) -> (Vec<NamedNode>, Vec<Result<Quad, RdfError>>) {
    let text = match std::str::from_utf8(reader) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(reader),
    };
    let mut doc = TurtleDoc::new(&text);
    doc.star = star;
    if let Some(b) = base {
        doc.base = Some(b.to_string());
    }
    let mut out = Vec::with_capacity((reader.len() / 56).max(16));
    let mut declared = Vec::new();
    if let Err(e) = run_trig(&mut doc, &mut out, Some(&mut declared)) {
        out.push(Err(e));
    }
    (declared, out)
}

impl RdfParser for TriGParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse_with_base(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        Box::new(parse_trig_inner(reader, base, false).1.into_iter())
    }

    fn format(&self) -> RdfFormat {
        RdfFormat::TriG
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}

impl RdfParser for TriGStarParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        self.parse_with_base(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        Box::new(parse_trig_inner(reader, base, true).1.into_iter())
    }

    fn format(&self) -> RdfFormat {
        RdfFormat::TriG
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}

/// TriG 文档主循环：在 Turtle 语句级之上加图块分支
fn run_trig(
    doc: &mut TurtleDoc,
    out: &mut Vec<Result<Quad, RdfError>>,
    mut declared_graphs: Option<&mut Vec<NamedNode>>,
) -> Result<(), RdfError> {
    loop {
        match doc.peek()? {
            Tok::Eof => return Ok(()),
            // 显式图块：GRAPH iri { triples }
            Tok::GraphKw => {
                doc.next()?;
                let t = doc.next()?;
                let g = doc.iri_of(t)?;
                if let Some(ref mut dg) = declared_graphs {
                    dg.push(g.clone());
                }
                doc.expect(Tok::LBrace)?;
                graph_block(doc, g, out)?;
            }
            // 裸 `{ triples }`：默认图图块（无图名头，W3C trig-syntax-struct-06 等）
            Tok::LBrace => {
                doc.next()?;
                default_graph_block(doc, out)?;
            }
            Tok::IriRef(_) | Tok::ExpandedIri(_) | Tok::PNameNs(_) | Tok::PNameLn(_, _) => {
                // 前瞻：iri 后跟 '{' 为简写图块，否则是默认图 triples 语句
                let t = doc.next()?;
                if matches!(doc.peek()?, Tok::LBrace) {
                    doc.next()?;
                    let g = doc.iri_of(t)?;
                    if let Some(ref mut dg) = declared_graphs {
                        dg.push(g.clone());
                    }
                    graph_block(doc, g, out)?;
                } else {
                    let s = Term::NamedNode(doc.iri_of(t)?);
                    doc.predicate_object_list(s, out)?;
                    doc.expect(Tok::Dot)?;
                    doc.flush(out);
                }
            }
            // 默认图语句（bnode/集合主语、指令等）走 Turtle 语句级处理；
            // bnode 图名 `_:g { }` 也在此落入 subject→verb 校验并报错（v1 不支持）
            _ => doc.one_statement(out)?,
        }
    }
}

/// `{ triples }` 默认图图块体（已消费 '{'）：块内 quad 落默认图（cur_graph=None），遇 '}' 收尾。
/// 块内语句的末尾 '.' 在 '}' 前可省略（W3C trig-syntax-struct-04/06）。
fn default_graph_block(
    doc: &mut TurtleDoc,
    out: &mut Vec<Result<Quad, RdfError>>,
) -> Result<(), RdfError> {
    doc.cur_graph = None;
    loop {
        if matches!(doc.peek()?, Tok::RBrace) {
            doc.next()?;
            break;
        }
        graph_statement(doc, out)?;
    }
    Ok(())
}

/// `{ triples }` 图块体（已消费 '{'）：块内 quad 全部落当前图，遇 '}' 收尾。
/// 块内语句的末尾 '.' 在 '}' 前可省略（W3C trig-syntax-struct-04/06）。
fn graph_block(
    doc: &mut TurtleDoc,
    g: NamedNode,
    out: &mut Vec<Result<Quad, RdfError>>,
) -> Result<(), RdfError> {
    doc.cur_graph = Some(g);
    loop {
        if matches!(doc.peek()?, Tok::RBrace) {
            doc.next()?;
            break;
        }
        graph_statement(doc, out)?;
    }
    doc.cur_graph = None;
    Ok(())
}

/// 图块内单条 triples；指令只允许在文档顶层，末尾 '.' 只在 '}' 前可省略。
/// 复用 TurtleDoc 的 subject/predicate_object_list，但终止符接受 '.' 或 '}'（不消费 '}'）。
fn graph_statement(
    doc: &mut TurtleDoc,
    out: &mut Vec<Result<Quad, RdfError>>,
) -> Result<(), RdfError> {
    use super::lexer::Tok;
    let star = doc.star;
    match doc.peek()? {
        Tok::AtPrefix | Tok::PrefixKw | Tok::AtBase | Tok::BaseKw => {
            Err(doc.err("directives are not allowed inside graph blocks"))
        }
        // 批 P：TriG 1.2 图块内 VERSION 指令（statement 含 directive 面）
        Tok::AtVersion | Tok::VersionKw if star => doc.directive_version(),
        _ => {
            // blankNodePropertyList（`[ ... ]`）主语时 predicateObjectList 可选
            // （Turtle [6]，图块内同规则；`[ ... ] }` 收尾合法——批 F T5 修复同族）。
            // 集合主语（`( ... )`）不可省——`( 1 2 3 ) .` 应报错
            // （trig-syntax-bad-list-01/02；批 F T5 评审 Minor 1 收紧 LParen 过度接受）。
            let optional_po = matches!(doc.peek()?, Tok::LBracket)
                // 批 P：reifiedTriple 主语 po-list 可省（trig12-syntax-basic-04
                // `<<:s :p :o>> .` 图块内裸语句形态）
                || (star && matches!(doc.peek()?, Tok::LtLt));
            let s = doc.subject()?;
            if !optional_po || !matches!(doc.peek()?, Tok::Dot | Tok::RBrace) {
                doc.predicate_object_list(s, out)?;
            }
            // triplesBlock 的分隔符必须是 '.'；只有最后一个 triples 可直接接 '}'。
            match doc.peek()? {
                Tok::Dot => {
                    doc.next()?;
                }
                Tok::RBrace => {}
                _ => return Err(doc.err("expected '.' or '}' after graph triples")),
            }
            doc.flush(out);
            Ok(())
        }
    }
}
