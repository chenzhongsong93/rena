//! N-Triples 序列化器（无图名；遇图名报错——图名归 N-Quads）

use super::{write_line, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;

pub struct NTriplesSerializer;

impl RdfSerializer for NTriplesSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::NTriples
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
                    "N-Triples cannot serialize named graphs; use N-Quads".into(),
                ));
            }
            write_line(None, &q.s, &q.p, &q.o, w)?;
        }
        Ok(())
    }
}
