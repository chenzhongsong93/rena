//! RDFa 对偶序列化器（roundtrip 专用形态，批 C T6）
//!
//! 决策 D3：RDFa 序列化不在 P1 范围；本序列化器仅为解析器对偶形态，支撑 roundtrip 测试——
//! 按主语分组（NamedNode 主语），IRI 宾语用 `rel+resource`，字面量用 `property+content`，
//! 输出极简 XHTML+RDFa 片段，再解析后与原 quad 集同构。
//! 限制（v1）：bnode 主语/宾语、命名图不支持（报错）。

use super::RdfSerializer;
use crate::error::RdfError;
use crate::parser::RdfFormat;
use crate::term::{Quad, Term};
use std::collections::BTreeMap;

pub struct RdfaSerializer;

impl RdfSerializer for RdfaSerializer {
    fn format(&self) -> RdfFormat {
        RdfFormat::RdfA
    }

    fn serialize(
        &self,
        quads: &mut dyn Iterator<Item = Quad>,
        w: &mut dyn std::io::Write,
    ) -> Result<(), RdfError> {
        let io = |e: std::io::Error| RdfError::Serialize(e.to_string());
        // 按主语分组（保持 BTreeMap 稳定顺序，roundtrip 同构）
        let mut by_subject: BTreeMap<String, Vec<Quad>> = BTreeMap::new();
        for q in quads {
            if q.g.is_some() {
                return Err(RdfError::Serialize(
                    "RDFa serializer: named graphs unsupported".into(),
                ));
            }
            match &q.s {
                Term::NamedNode(n) => by_subject.entry(n.0.clone()).or_default().push(q),
                _ => {
                    return Err(RdfError::Serialize(
                        "RDFa serializer: bnode subject unsupported in v1".into(),
                    ))
                }
            }
        }
        writeln!(w, "<html><body>").map_err(io)?;
        for (s, qs) in &by_subject {
            writeln!(w, "<div about=\"{}\">", esc(s)).map_err(io)?;
            for q in qs {
                match &q.o {
                    Term::NamedNode(o) => writeln!(
                        w,
                        "  <a rel=\"{}\" resource=\"{}\"></a>",
                        esc(&q.p.0),
                        esc(&o.0)
                    )
                    .map_err(io)?,
                    Term::Literal(l) => {
                        let lang = l
                            .lang
                            .as_ref()
                            .map(|l| format!(" lang=\"{l}\""))
                            .unwrap_or_default();
                        let dt = l
                            .datatype
                            .as_ref()
                            .map(|d| format!(" datatype=\"{}\"", esc(&d.0)))
                            .unwrap_or_default();
                        writeln!(
                            w,
                            "  <span property=\"{}\" content=\"{}\"{}{}></span>",
                            esc(&q.p.0),
                            esc(&l.lexical),
                            lang,
                            dt
                        )
                        .map_err(io)?;
                    }
                    Term::BlankNode(_) => {
                        return Err(RdfError::Serialize(
                            "RDFa serializer: bnode object unsupported in v1".into(),
                        ))
                    }
                    Term::Triple(_) => {
                        return Err(RdfError::Serialize(
                            "triple term requires Turtle-star/NT-star serializer".into(),
                        ))
                    }
                }
            }
            writeln!(w, "</div>").map_err(io)?;
        }
        writeln!(w, "</body></html>").map_err(io)?;
        Ok(())
    }
}

/// XHTML 属性值转义（XML 五个预定义实体：&、<、>、"、'）
///
/// 修复批 C T6 审查 B：原 esc() 不转义 `>`，当 IRI/字面量含 `>` 时序列化输出为
/// `resource="...&lt;y>..."`，其中字面 `>` 被解析器 scan 的 `find('>')` 误判为标签闭合，
/// 导致属性值中途截断、roundtrip 失真。补 `>`→`&gt;` 转义后，与解析器 unescape_minimal
/// 的 `&gt;→>` 对称；同时 `&apos;` 一并补齐，与最小反转义集完全对齐。
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
