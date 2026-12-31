//! Turtle-star 解析器（T7）：复用 TurtleDoc 状态机，置 `star = true` 启用 `<< >>` 分支。
//!
//! 与 Turtle 1.1 的唯一差异：subject/object 位接受 quoted triple `<<s p o>>`，
//! 嵌套深度上限 8（防栈炸）。`{| |}` annotation 裁 v2，本批不实现。
//! 默认不 assert：被引用三元组不产生独立 quad。

use super::turtle::TurtleDoc;
use super::RdfParser;
use crate::error::RdfError;
use crate::term::Quad;

pub struct TurtleStarParser;

impl RdfParser for TurtleStarParser {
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
        doc.star = true;
        // 基址注入（批 J T5 M-4）：与 TurtleParser 同口径（空 IRI → 文档基址）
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
        // star 视为 Turtle 扩展档（Content-Type 仍为 text/turtle）
        super::RdfFormat::Turtle
    }
}
