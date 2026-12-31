//! N-Quads 序列化器（保留第 4 位图名）

use super::{write_line, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;

pub struct NQuadsSerializer;

impl RdfSerializer for NQuadsSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::NQuads
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            scope.validate_quad(&q)?;
            write_line(q.g.as_ref(), &q.s, &q.p, &q.o, w)?;
        }
        Ok(())
    }
}
