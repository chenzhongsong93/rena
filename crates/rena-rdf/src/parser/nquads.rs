//! N-Quads 解析器（N-Triples 全规格 + 可选第 4 位 IRI 图名；bnode 图名 v1 不支持）

use super::ntriples::{parse_nt_line, parse_plain_byte_chunk, PlainLineStream};
use super::RdfParser;
use crate::error::RdfError;
use crate::term::Quad;
use std::io::BufRead;

pub struct NQuadsParser;

impl NQuadsParser {
    /// 恒定单行缓冲逐行流式解析 N-Quads 1.1。
    pub fn parse_stream<R: BufRead>(reader: R) -> impl Iterator<Item = Result<Quad, RdfError>> {
        Self::parse_stream_with_session(reader, super::next_bnode_session())
    }

    pub fn parse_stream_with_session<R: BufRead>(
        reader: R,
        bnode_session: u64,
    ) -> impl Iterator<Item = Result<Quad, RdfError>> {
        PlainLineStream::new(reader, true, bnode_session)
    }

    /// 对按 `\n` 严格切分的字节分块执行零整文件复制解析。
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
        parse_plain_byte_chunk(chunk, start_line, true, bnode_session, on_quad)
    }
}

impl RdfParser for NQuadsParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let session = super::next_bnode_session(); // 批 T ADR-T5：文档级会话
        Box::new(lines.into_iter().enumerate().filter_map(move |(ln, line)| {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                return None;
            }
            Some(parse_nt_line(&line, ln + 1, true, session))
        }))
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::NQuads
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}
