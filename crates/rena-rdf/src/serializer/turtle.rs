//! Turtle 序列化器（P1 最小合法输出：全 IRI `<>` 逐行形态即合法 Turtle；
//! 前缀缩写/`;` 聚合美化留批 H 人类可读轮；遇图名报错——图名归 NQ/TriG）

use super::{write_line, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;

pub struct TurtleSerializer;

impl RdfSerializer for TurtleSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::Turtle
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            scope.validate_quad(&q)?;
            if q.g.is_some() {
                return Err(RdfError::Serialize(
                    "Turtle cannot serialize named graphs; use TriG".into(),
                ));
            }
            write_line(None, &q.s, &q.p, &q.o, w)?;
        }
        Ok(())
    }
}
