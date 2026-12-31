//! TriG 序列化器（按图名分组：默认图裸行先行，命名图各一 `<g> { }` 块；
//! 同图 quad 聚在同一块内，图块按图名 IRI 排序——BTreeMap 保证输出确定）

use super::{ioerr, write_line, RdfSerializer};
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::Quad;
use std::collections::BTreeMap;

pub struct TriGSerializer;

impl RdfSerializer for TriGSerializer {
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
            scope.validate_quad(&q)?;
            match &q.g {
                None => default_graph.push(q),
                Some(g) => named.entry(g.0.clone()).or_default().push(q),
            }
        }
        for q in &default_graph {
            write_line(None, &q.s, &q.p, &q.o, w)?;
        }
        for (g, qs) in &named {
            writeln!(w, "<{g}> {{").map_err(ioerr)?;
            for q in qs {
                write_line(None, &q.s, &q.p, &q.o, w)?;
            }
            writeln!(w, "}}").map_err(ioerr)?;
        }
        Ok(())
    }
}
