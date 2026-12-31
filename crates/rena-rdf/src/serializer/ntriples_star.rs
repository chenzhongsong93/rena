//! N-Triples 1.2 (star) serializer supporting RDF 1.2 triple terms and directional literals.

use super::turtle_star::write_star_term;
use super::{ioerr, validate_star_quad, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;

pub struct NTriplesStarSerializer;

impl RdfSerializer for NTriplesStarSerializer {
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
            if q.g.is_some() {
                return Err(RdfError::Serialize(
                    "RDF 1.2 N-Triples cannot serialize named graphs; use N-Quads".into(),
                ));
            }
            validate_star_quad(&q)?;
            scope.validate_quad(&q)?;
            write_star_term(&q.s, w)?;
            write!(w, " <{}> ", q.p.0).map_err(ioerr)?;
            write_star_term(&q.o, w)?;
            writeln!(w, " .").map_err(ioerr)?;
        }
        Ok(())
    }
}
