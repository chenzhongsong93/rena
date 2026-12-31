//! N-Quads 1.2 (star) serializer supporting RDF 1.2 triple terms and directional literals.

use super::turtle_star::write_star_term;
use super::RdfSerializer;
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Quad, Term};

pub struct NQuadsStarSerializer;

fn contains_triple_in_subject(term: &Term, in_subject_pos: bool) -> bool {
    match term {
        Term::Triple(_) if in_subject_pos => true,
        Term::Triple(tt) => {
            contains_triple_in_subject(tt.s(), true) || contains_triple_in_subject(tt.o(), false)
        }
        _ => false,
    }
}

impl RdfSerializer for NQuadsStarSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::NQuads
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            if contains_triple_in_subject(&q.s, true) || contains_triple_in_subject(&q.o, false) {
                return Err(RdfError::Serialize(
                    "RDF 1.2 N-Quads forbids triple terms in subject position".into(),
                ));
            }
            scope.validate_quad(&q)?;
            write_star_term(&q.s, w)?;
            write!(w, " <{}> ", q.p.0).map_err(io)?;
            write_star_term(&q.o, w)?;
            if let Some(g) = &q.g {
                write!(w, " <{}>", g.0).map_err(io)?;
            }
            writeln!(w, " .").map_err(io)?;
        }
        Ok(())
    }
}
