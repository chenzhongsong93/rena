//! Turtle-star / N-Triples-star 序列化器（T7→批 P 升级）：Triple 变体输出
//! `<<( s p o )>>`（RDF 1.2 括号三元组项形态，ADR-P2），普通变体委托既有
//! `write_term`。仅默认图（命名图 v2）。
//!
//! 输出形态与 N-Triples 1.2 行式同构（`<<( ... )>>` object 位），可被
//! TurtleStarParser（RDF 1.2 通路）双向 roundtrip；NT 1.2 subject 位不收
//! triple term（bad-10 语义锚），subject 位含 Triple 的 quad 经本序列化器
//! 写出后 NT 1.2 读回会拒——序列化层不校验该约束（写读职责分离）。

use super::RdfSerializer;
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Quad, Term};

pub struct TurtleStarSerializer;

impl RdfSerializer for TurtleStarSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::Turtle
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
        let mut scope = super::BlankNodeScope::default();
        for q in quads {
            scope.validate_quad(&q)?;
            if q.g.is_some() {
                return Err(RdfError::Serialize(
                    "star serializer: named graphs unsupported in v1".into(),
                ));
            }
            write_star_term(&q.s, w)?;
            write!(w, " <{}> ", q.p.0).map_err(io)?;
            write_star_term(&q.o, w)?;
            writeln!(w, " .").map_err(io)?;
        }
        Ok(())
    }
}

/// Triple 变体输出 `<<( s p o )>>`（RDF 1.2 括号三元组项形态，批 P / ADR-P2——
/// 旧 CG 草案 `<<s p o>>` 写出形态移除：1.2 中 `<< >>` 是 reified triple 糖，
/// 用它写 Term::Triple 会在读回时被重化展开破坏 roundtrip），其余委托
/// `serializer::write_term`。
pub(crate) fn write_star_term(t: &Term, w: &mut dyn std::io::Write) -> Result<(), RdfError> {
    let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
    match t {
        Term::Triple(tt) => {
            write!(w, "<<( ").map_err(io)?;
            write_star_term(tt.s(), w)?;
            write!(w, " <{}> ", tt.p.0).map_err(io)?;
            write_star_term(tt.o(), w)?;
            write!(w, " )>>").map_err(io)
        }
        _ => super::write_term(t, w),
    }
}
