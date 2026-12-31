//! N-Triples 解析器（RDF 1.1 全规格行式：严格转义/IRI 字符集/bnode label/lang tag，无图名）

use super::line::Cursor;
use super::RdfParser;
use crate::error::RdfError;
use crate::term::Quad;
use std::io::BufRead;

pub struct NTriplesParser;

pub(crate) struct PlainLineStream<R> {
    reader: R,
    buf: Vec<u8>,
    line_no: usize,
    allow_graph: bool,
    session: u64,
    failed: bool,
}

impl<R: BufRead> PlainLineStream<R> {
    pub(crate) fn new(reader: R, allow_graph: bool, session: u64) -> Self {
        Self {
            reader,
            buf: Vec::with_capacity(512),
            line_no: 0,
            allow_graph,
            session,
            failed: false,
        }
    }
}

impl<R: BufRead> Iterator for PlainLineStream<R> {
    type Item = Result<Quad, RdfError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            self.buf.clear();
            match self.reader.read_until(b'\n', &mut self.buf) {
                Ok(0) => return None,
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
                            self.failed = true;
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
                    let res = parse_nt_line(line, self.line_no, self.allow_graph, self.session);
                    if res.is_err() {
                        self.failed = true;
                    }
                    return Some(res);
                }
                Err(e) => {
                    self.failed = true;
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

pub(crate) fn parse_plain_byte_chunk<F, E>(
    chunk: &[u8],
    start_line: usize,
    allow_graph: bool,
    bnode_session: u64,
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
        let q = parse_nt_line(line, ln, allow_graph, bnode_session).map_err(E::from)?;
        on_quad(q)?;
    }
    Ok(())
}

impl NTriplesParser {
    /// 恒定单行缓冲逐行流式解析 N-Triples 1.1。
    pub fn parse_stream<R: BufRead>(reader: R) -> impl Iterator<Item = Result<Quad, RdfError>> {
        Self::parse_stream_with_session(reader, super::next_bnode_session())
    }

    pub fn parse_stream_with_session<R: BufRead>(
        reader: R,
        bnode_session: u64,
    ) -> impl Iterator<Item = Result<Quad, RdfError>> {
        PlainLineStream::new(reader, false, bnode_session)
    }

    /// 对按 `\n` 严格切分的字节分块执行零整文件复制解析（共享文档级 `bnode_session`）。
    pub fn parse_byte_chunk<F, E>(
        chunk: &[u8],
        start_line: usize,
        bnode_session: u64,
        on_quad: F,
    ) -> Result<(), E>
    where
        F: FnMut(Quad) -> Result<(), E>,
        E: From<RdfError>,
    {
        parse_plain_byte_chunk(chunk, start_line, false, bnode_session, on_quad)
    }
}

impl RdfParser for NTriplesParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let session = super::next_bnode_session(); // 批 T ADR-T5：文档级会话
        Box::new(lines.into_iter().enumerate().filter_map(move |(ln, line)| {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                return None;
            }
            Some(parse_nt_line(&line, ln + 1, false, session))
        }))
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::NTriples
    }
}

/// 行式 triple/quad 共用：allow_graph=false 时第 4 位为错；bnode 图名 v1 不支持
pub(crate) fn parse_nt_line(
    line: &str,
    ln: usize,
    allow_graph: bool,
    bnode_session: u64,
) -> Result<Quad, RdfError> {
    let mut c = Cursor::new(line, ln);
    c.bnode_session = bnode_session;
    let s = c.subject_term()?;
    c.require_sep()?;
    let p = c.predicate()?;
    c.require_sep()?;
    let o = c.object_term()?;
    // 对象后必须先有空白分隔（或直接到 '.'），再判断是否存在第 4 位图名
    let had_sep = c.s[c.i..].starts_with([' ', '\t']);
    c.skip_ws();
    let g = if c.at_end() || c.peek_is('.') {
        None
    } else {
        if !allow_graph {
            return Err(RdfError::Parse {
                line: ln,
                col: c.i,
                kind: "graph term not allowed in N-Triples".into(),
            });
        }
        if !had_sep {
            return Err(RdfError::Parse {
                line: ln,
                col: c.i,
                kind: "expected whitespace".into(),
            });
        }
        let g = if c.peek_is('<') {
            Some(c.iri()?)
        } else {
            match c.bnode()? {
                crate::term::Term::BlankNode(_) => {
                    return Err(RdfError::Parse {
                        line: ln,
                        col: c.i,
                        kind: "bnode graph name unsupported in v1".into(),
                    })
                }
                _ => unreachable!(),
            }
        };
        c.skip_ws();
        g
    };
    c.expect_dot()?;
    Ok(Quad { g, s, p, o })
}
