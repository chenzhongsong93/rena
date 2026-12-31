//! TriG 1.2 (star) serializer supporting named graphs, RDF 1.2 triple terms, and base direction.

use super::turtle_star::write_star_term;
use super::{ioerr, validate_star_quad, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;
use std::collections::BTreeMap;

pub struct TriGStarSerializer;

fn write_star_triple_line(
    q: &Quad,
    indent: &str,
    w: &mut dyn std::io::Write,
) -> Result<(), RdfError> {
    write!(w, "{indent}").map_err(ioerr)?;
    write_star_term(&q.s, w)?;
    write!(w, " <{}> ", q.p.0).map_err(ioerr)?;
    write_star_term(&q.o, w)?;
    writeln!(w, " .").map_err(ioerr)
}

impl RdfSerializer for TriGStarSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::TriG
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let mut default_graph = Vec::new();
        let mut named: BTreeMap<String, Vec<Quad>> = BTreeMap::new();
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            validate_star_quad(&q)?;
            scope.validate_quad(&q)?;
            match &q.g {
                None => default_graph.push(q),
                Some(g) => named.entry(g.0.clone()).or_default().push(q),
            }
        }
        for q in &default_graph {
            write_star_triple_line(q, "", w)?;
        }
        for (g, qs) in &named {
            writeln!(w, "<{g}> {{").map_err(ioerr)?;
            for q in qs {
                write_star_triple_line(q, "  ", w)?;
            }
            writeln!(w, "}}").map_err(ioerr)?;
        }
        Ok(())
    }
}
