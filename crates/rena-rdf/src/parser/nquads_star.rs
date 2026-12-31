//! N-Quads 1.2 解析器（批 P / ADR-P3）：NT 1.2 全规则 + 可选第 4 位 IRI 图名。
//!
//! 复用 `ntriples_star::parse_nt12_line`（allow_graph=true）；bnode 图名与 1.1 一致
//! 不支持；图名位拒 tripleTerm/reified 形态（nquads12 负例族语义锚）。

use super::ntriples_star::{parse_nt12_line, parse_star_byte_chunk, StarLineStream};
use super::RdfParser;
use crate::error::RdfError;
use crate::term::Quad;
use std::io::BufRead;

pub struct NQuadsStarParser;

impl NQuadsStarParser {
    pub fn parse_stream<R: BufRead>(reader: R) -> impl Iterator<Item = Result<Quad, RdfError>> {
        Self::parse_stream_with_config(reader, super::next_bnode_session(), false)
    }

    pub fn parse_stream_with_config<R: BufRead>(
        reader: R,
        bnode_session: u64,
        version_basic: bool,
    ) -> impl Iterator<Item = Result<Quad, RdfError>> {
        StarLineStream::new(reader, true, bnode_session, version_basic)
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
            true,
            bnode_session,
            version_basic,
            on_quad,
        )
    }
}

impl RdfParser for NQuadsStarParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        let text = String::from_utf8_lossy(reader).into_owned();
        let session = super::next_bnode_session(); // 批 T ADR-T5：文档级会话
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        // 批 T ADR-T6：文档级 VERSION profile 预扫（非法值单错误项短路）
        let basic = match super::ntriples_star::prescan_version_basic(&lines) {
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
                    match parse_nt12_line(line, ln + 1, true, session, basic) {
                        Ok(Some(q)) => Some(Ok(q)),
                        Ok(None) => None, // VERSION 指令行
                        Err(e) => Some(Err(e)),
                    }
                })
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::NQuads
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}
