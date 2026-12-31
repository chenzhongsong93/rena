//! N-Triples 1.2 解析器（批 P / ADR-P2：由 RDF-star CG 草案行式升级为 RDF 1.2 TR 形态）。
//!
//! 与 N-Triples 1.1 的差异（RDF 1.2 N-Triples 文法 + 套件语义锚）：
//! - object 位接受 tripleTerm `<<( s p o )>>`（可嵌套，深度 ≤8；内部项间空白**可选**——
//!   ntriples12-syntax-02/03 无空白形态）；subject/predicate 位拒 tripleTerm
//!   （bad-05/06/07/08/10）；
//! - **非括号 `<< >>` reified 形态全位拒收**（bad-reified-1/2/3/4 + bad-syntax-09——
//!   NT 1.2 无 reifiedTriple 产生式，CG 草案旧形态不再接受）；
//! - `{| |}` annotation 语法拒收（bnode-bad-annotated-1/2——annotation 是 Turtle 面）；
//! - dir 语言标签 `@en--ltr/--rtl`（literal_12：方向小写唯一 + BCP47 子标签 ≤8 +
//!   `^^rdf:langString`/`^^rdf:dirLangString` 显式拒——langdir 负例五条）；
//! - `VERSION "1.2"` 指令（ntriplesDoc statement 位；套件无用例——单测锁自补）。
//!
//! 复用 line.rs Cursor 词法（1.1 词法逐字不动）。

use super::line::Cursor;
use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Quad, Term};
use crate::triple_term::TripleTerm;
use std::io::BufRead;
use std::sync::Arc;

pub struct NTriplesStarParser;

fn term_contains_triple(t: &Term) -> bool {
    matches!(t, Term::Triple(_))
}

pub(crate) struct StarLineStream<R> {
    reader: R,
    buf: Vec<u8>,
    line_no: usize,
    allow_graph: bool,
    session: u64,
    version_basic: bool,
    saw_triple_term: bool,
    last_basic_line: usize,
    done: bool,
}

impl<R: BufRead> StarLineStream<R> {
    pub(crate) fn new(reader: R, allow_graph: bool, session: u64, version_basic: bool) -> Self {
        Self {
            reader,
            buf: Vec::with_capacity(512),
            line_no: 0,
            allow_graph,
            session,
            version_basic,
            saw_triple_term: false,
            last_basic_line: 0,
            done: false,
        }
    }
}

impl<R: BufRead> Iterator for StarLineStream<R> {
    type Item = Result<Quad, RdfError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            self.buf.clear();
            match self.reader.read_until(b'\n', &mut self.buf) {
                Ok(0) => {
                    self.done = true;
                    if self.version_basic && self.saw_triple_term {
                        return Some(Err(RdfError::Parse {
                            line: self.last_basic_line.max(1),
                            col: 0,
                            kind:
                                "triple term not allowed in RDF 1.2 Basic (VERSION \"1.2-basic\")"
                                    .into(),
                        }));
                    }
                    return None;
                }
                Ok(_) => {
                    self.line_no += 1;
                    let mut raw = self.buf.as_slice();
                    if raw.ends_with(b"\n") {
                        raw = &raw[..raw.len() - 1];
                    }
                    if raw.ends_with(b"\r") {
                        raw = &raw[..raw.len() - 1];
                    }
                    let line = match std::str::from_utf8(raw) {
                        Ok(s) => s,
                        Err(e) => {
                            self.done = true;
                            return Some(Err(RdfError::Parse {
                                line: self.line_no,
                                col: e.valid_up_to(),
                                kind: "invalid UTF-8 in line input".into(),
                            }));
                        }
                    };
                    let t = line.trim();
                    if t.is_empty() || t.starts_with('#') {
                        continue;
                    }
                    if let Some(basic_res) = try_parse_version_directive(line, self.line_no) {
                        match basic_res {
                            Ok(b) => {
                                self.version_basic = b;
                                if b {
                                    self.last_basic_line = self.line_no;
                                }
                                continue;
                            }
                            Err(e) => {
                                self.done = true;
                                return Some(Err(e));
                            }
                        }
                    }
                    match parse_nt12_line(
                        line,
                        self.line_no,
                        self.allow_graph,
                        self.session,
                        self.version_basic,
                    ) {
                        Ok(Some(q)) => {
                            if term_contains_triple(&q.s) || term_contains_triple(&q.o) {
                                self.saw_triple_term = true;
                            }
                            return Some(Ok(q));
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            self.done = true;
                            return Some(Err(e));
                        }
                    }
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(RdfError::Parse {
                        line: self.line_no + 1,
                        col: 0,
                        kind: format!("I/O read error: {e}"),
                    }));
                }
            }
        }
    }
}

pub(crate) fn parse_star_byte_chunk<F, E>(
    chunk: &[u8],
    start_line: usize,
    allow_graph: bool,
    bnode_session: u64,
    version_basic: bool,
    mut on_quad: F,
) -> Result<(), E>
where
    F: FnMut(Quad) -> Result<(), E>,
    E: From<RdfError>,
{
    for (idx, mut raw) in chunk.split(|&b| b == b'\n').enumerate() {
        if raw.ends_with(b"\r") {
            raw = &raw[..raw.len() - 1];
        }
        let ln = start_line + idx;
        let line = std::str::from_utf8(raw).map_err(|e| {
            E::from(RdfError::Parse {
                line: ln,
                col: e.valid_up_to(),
                kind: "invalid UTF-8 in line input".into(),
            })
        })?;
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(q) =
            parse_nt12_line(line, ln, allow_graph, bnode_session, version_basic).map_err(E::from)?
        {
            on_quad(q)?;
        }
    }
    Ok(())
}

impl NTriplesStarParser {
    pub fn parse_stream<R: BufRead>(reader: R) -> impl Iterator<Item = Result<Quad, RdfError>> {
        Self::parse_stream_with_config(reader, super::next_bnode_session(), false)
    }

    pub fn parse_stream_with_config<R: BufRead>(
        reader: R,
        bnode_session: u64,
        version_basic: bool,
    ) -> impl Iterator<Item = Result<Quad, RdfError>> {
        StarLineStream::new(reader, false, bnode_session, version_basic)
    }

    pub fn parse_byte_chunk<F, E>(
        chunk: &[u8],
        start_line: usize,
        bnode_session: u64,
        version_basic: bool,
        on_quad: F,
    ) -> Result<(), E>
    where
        F: FnMut(Quad) -> Result<(), E>,
        E: From<RdfError>,
    {
        parse_star_byte_chunk(
            chunk,
            start_line,
            false,
            bnode_session,
            version_basic,
            on_quad,
        )
    }
}

impl RdfParser for NTriplesStarParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let session = super::next_bnode_session(); // 批 T ADR-T5：文档级会话
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        // 批 T ADR-T6：文档级 VERSION profile 预扫（非法值单错误项短路）
        let basic = match prescan_version_basic(&lines) {
            Ok(b) => b,
            Err(e) => return Box::new(vec![Err(e)].into_iter()),
        };
        Box::new(
            lines
                .iter()
                .enumerate()
                .filter_map(move |(ln, line)| {
                    let t = line.trim();
                    if t.is_empty() || t.starts_with('#') {
                        return None;
                    }
                    // VERSION 指令行不产出 quad（Ok(None) 跳过，不视为错误）
                    match parse_nt12_line(line, ln + 1, false, session, basic) {
                        Ok(Some(q)) => Some(Ok(q)),
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    }
                })
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }

    fn format(&self) -> super::RdfFormat {
        // NT 1.2 的 Content-Type 仍为 application/n-triples（扩展档口径同前）
        super::RdfFormat::NTriples
    }
}

/// RDF 1.2 行式 triple/statement 共用：allow_graph=true 时接受第 4 位 IRI 图名
///（N-Quads 1.2 通路；bnode 图名与 1.1 一致不支持）。
///
/// `VERSION "1.2"` 指令行（statement 位，versionDirective）：仅大写 VERSION +
/// 双引号短串（versionSpecifier ::= STRING_LITERAL_QUOTE）；本行不产出 quad。
/// 批 T ADR-T6：值语义白名单 fail-closed（"1.2"/"1.2-basic"），basic profile
/// 由文档级预扫穿入（version_basic=true 时拒 tripleTerm 构造）。
pub(crate) fn parse_nt12_line(
    line: &str,
    ln: usize,
    allow_graph: bool,
    bnode_session: u64,
    version_basic: bool,
) -> Result<Option<Quad>, RdfError> {
    let mut c = Cursor::new(line, ln);
    c.bnode_session = bnode_session;
    c.version_basic = version_basic;
    c.skip_ws_pub();
    // VERSION 指令（大小写敏感，词边界 = 空白）
    if c.rest_starts_with("VERSION")
        && c.rest()["VERSION".len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch == ' ' || ch == '\t')
    {
        c.consume("VERSION");
        c.require_sep()?;
        let raw = version_string(&mut c)?;
        check_version(&c, &raw)?;
        c.skip_ws_pub();
        if c.at_end() || c.peek_is('#') {
            return Ok(None); // 指令行不产出 quad
        }
        return Err(c.err_pub("trailing garbage after VERSION directive"));
    }
    // 项间空白 1.2 口径：可选（IRIREF 自定界——ntriples12-syntax-02/03 无空白正例；
    // 1.1 的 require_sep 强制口径在 NTriplesParser 逐字保留，零漂移）
    let s = nt12_subject(&mut c)?;
    c.skip_ws_pub();
    let p = c.predicate()?;
    c.skip_ws_pub();
    let o = nt12_object(&mut c, 0)?;
    // 1.2 口径：对象与图名间空白亦可选（nquads12-02 `)>><g>` 无空白正例）
    c.skip_ws_pub();
    let g = if c.at_end() || c.peek_is('.') {
        None
    } else {
        if !allow_graph {
            return Err(c.err_pub("graph term not allowed in N-Triples"));
        }
        if c.peek_is('<') {
            // 图名位拒 tripleTerm/reified 形态：`<<` 起首一律拒（iri() 也会拒，此处给精确文案）
            if c.rest_starts_with("<<") {
                return Err(c.err_pub("triple term not allowed as graph name"));
            }
            Some(c.iri()?)
        } else {
            return Err(c.err_pub("bnode graph name unsupported"));
        }
    };
    c.expect_dot()?;
    Ok(Some(Quad { g, s, p, o }))
}

/// VERSION 指令的版本串：仅双引号短串；返回**未解码词法**（批 T ADR-T6：
/// 值语义白名单校验由 check_version 做——含转义的版本串永不命中白名单，安全方向）。
fn version_string(c: &mut Cursor) -> Result<String, RdfError> {
    if c.bump_pub() != Some('"') {
        return Err(c.err_pub("VERSION expects a double-quoted string"));
    }
    let mut raw = String::new();
    loop {
        let ch = c
            .bump_pub()
            .ok_or_else(|| c.err_pub("unclosed version string"))?;
        match ch {
            '"' => return Ok(raw),
            '\\' => {
                raw.push(ch);
                // 转义序列按字面量规则消费（\u/\U 解码由 unicode_escape 承担）
                let e = c.bump_pub().ok_or_else(|| c.err_pub("bad escape"))?;
                match e {
                    't' | 'b' | 'n' | 'r' | 'f' | '"' | '\'' | '\\' => raw.push(e),
                    'u' | 'U' => {
                        c.back_one();
                        c.unicode_escape_pub()?;
                        raw.push(e);
                    }
                    _ => return Err(c.err_pub("illegal escape in version string")),
                }
            }
            '\n' | '\r' => return Err(c.err_pub("raw newline in version string")),
            _ => raw.push(ch),
        }
    }
}

/// VERSION 值白名单校验（ADR-T6 fail-closed 单源包装）
fn check_version(c: &Cursor, raw: &str) -> Result<(), RdfError> {
    super::check_version_value(raw).map(|_| ()).ok_or_else(|| {
        c.err_pub(format!(
            "unrecognized VERSION value \"{raw}\" (expected \"1.2\" or \"1.2-basic\")"
        ))
    })
}

pub(super) fn try_parse_version_directive(line: &str, ln: usize) -> Option<Result<bool, RdfError>> {
    let mut c = Cursor::new(line, ln);
    c.skip_ws_pub();
    if c.rest_starts_with("VERSION")
        && c.rest()["VERSION".len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch == ' ' || ch == '\t')
    {
        c.consume("VERSION");
        if let Err(e) = c.require_sep() {
            return Some(Err(e));
        }
        let raw = match version_string(&mut c) {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        if let Err(e) = check_version(&c, &raw) {
            return Some(Err(e));
        }
        c.skip_ws_pub();
        if !(c.at_end() || c.peek_is('#')) {
            return Some(Err(c.err_pub("trailing garbage after VERSION directive")));
        }
        return Some(Ok(
            super::check_version_value(&raw) == Some(super::VersionProfile::Basic)
        ));
    }
    None
}

/// 文档级流式 `VERSION` 预扫（常量内存单行复用）：返回最终 profile 是否 `"1.2-basic"`。
pub fn prescan_version_basic_reader<R: BufRead>(mut reader: R) -> Result<bool, RdfError> {
    let mut basic = false;
    let mut buf = Vec::with_capacity(512);
    let mut ln = 0usize;
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| RdfError::Parse {
                line: ln + 1,
                col: 0,
                kind: format!("I/O read error: {e}"),
            })?;
        if n == 0 {
            break;
        }
        ln += 1;
        let mut raw = buf.as_slice();
        if raw.ends_with(b"\n") {
            raw = &raw[..raw.len() - 1];
        }
        if raw.ends_with(b"\r") {
            raw = &raw[..raw.len() - 1];
        }
        let line = std::str::from_utf8(raw).map_err(|e| RdfError::Parse {
            line: ln,
            col: e.valid_up_to(),
            kind: "invalid UTF-8 in line input".into(),
        })?;
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(res) = try_parse_version_directive(line, ln) {
            basic = res?;
        }
    }
    Ok(basic)
}

/// 文档级 VERSION profile 预扫（ADR-T6）：true = "1.2-basic"（拒 tripleTerm）。
/// 多个 VERSION 行后者覆盖前者（接受面不变）；非法值在行位报错。
pub(crate) fn prescan_version_basic(lines: &[String]) -> Result<bool, RdfError> {
    let mut basic = false;
    for (ln, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let mut c = Cursor::new(line, ln + 1);
        if c.rest_starts_with("VERSION")
            && c.rest()["VERSION".len()..]
                .chars()
                .next()
                .is_some_and(|ch| ch == ' ' || ch == '\t')
        {
            c.consume("VERSION");
            c.require_sep()?;
            let raw = version_string(&mut c)?;
            check_version(&c, &raw)?;
            basic = super::check_version_value(&raw) == Some(super::VersionProfile::Basic);
        }
    }
    Ok(basic)
}

/// NT 1.2 subject（[7]：IRIREF|BLANK_NODE_LABEL）——tripleTerm/reified 形态全拒
fn nt12_subject(c: &mut Cursor) -> Result<Term, RdfError> {
    c.skip_ws_pub();
    if c.rest_starts_with("<<") {
        return Err(c.err_pub("triple term not allowed as subject in N-Triples 1.2"));
    }
    c.subject_term()
}

/// NT 1.2 object（[9]：IRIREF|BLANK_NODE_LABEL|literal|tripleTerm）。
/// `<<(` → tripleTerm；`<<` 非括号 → 拒（bad-syntax-09：NT 1.2 无 reifiedTriple）。
fn nt12_object(c: &mut Cursor, depth: u8) -> Result<Term, RdfError> {
    c.skip_ws_pub();
    if c.rest_starts_with("<<") {
        if !c.rest_starts_with("<<(") {
            return Err(c.err_pub(
                "reified triple << >> not allowed in N-Triples 1.2 (use <<( )>> triple term)",
            ));
        }
        return nt12_triple_term(c, depth);
    }
    c.skip_ws_pub();
    match c.peek_char() {
        Some('<') => Ok(Term::NamedNode(c.iri()?)),
        Some('"') => c.literal_12(),
        Some('_') => c.bnode(),
        _ => Err(c.err_pub("bad object term")),
    }
}

/// tripleTerm（[11]）：`<<(` subject predicate object `)>>`；内部项间空白可选
///（syntax-02/03 无空白语义锚）；object 位可嵌套 tripleTerm（深度 ≤8 防栈炸）。
fn nt12_triple_term(c: &mut Cursor, depth: u8) -> Result<Term, RdfError> {
    // 批 T ADR-T6：RDF 1.2 Basic profile 拒 tripleTerm 构造
    if c.version_basic {
        return Err(c.err_pub("triple term not allowed in RDF 1.2 Basic (VERSION \"1.2-basic\")"));
    }
    let next_depth = depth
        .checked_add(1)
        .ok_or_else(|| c.err_pub("triple term nesting overflow"))?;
    if next_depth > 8 {
        return Err(c.err_pub("triple term nesting > 8"));
    }
    c.consume("<<(");
    let s = nt12_subject(c)?;
    let p = {
        c.skip_ws_pub();
        // 内部 predicate 拒 tripleTerm：`<<` 起首由 iri() 拒绝（此处精确文案）
        if c.rest_starts_with("<<") {
            return Err(c.err_pub("triple term not allowed as predicate"));
        }
        c.predicate()?
    };
    let o = nt12_object(c, next_depth)?;
    c.skip_ws_pub();
    if !c.rest_starts_with(")>>") {
        return Err(c.err_pub("expected )>>"));
    }
    c.consume(")>>");
    Ok(Term::Triple(Arc::new(TripleTerm::new(s, p, o))))
}
