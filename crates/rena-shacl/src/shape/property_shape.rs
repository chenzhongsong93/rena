//! PropertyShape 的 path 表达式（六式；详设 §2.2.3 + SHACL 1.1 §2.3 补全）

use super::{objects, rdf_nn, sh, term_key, walk_list};
use crate::error::ShaclError;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};

/// SHACL path 表达式（六式全集；详设只列三种，以 SHACL 1.1 §2.3 + 套件 path/ 13 条为准补全）
#[derive(Debug, Clone, PartialEq)]
pub enum PathExpr {
    /// 谓语 path（IRI）
    Predicate(NamedNode),
    /// sh:inversePath
    Inverse(Box<PathExpr>),
    /// RDF 列表（sequence）
    Sequence(Vec<PathExpr>),
    /// sh:alternativePath（列表）
    Alternative(Vec<PathExpr>),
    /// sh:zeroOrMorePath
    ZeroOrMore(Box<PathExpr>),
    /// sh:oneOrMorePath
    OneOrMore(Box<PathExpr>),
    /// sh:zeroOrOnePath
    ZeroOrOne(Box<PathExpr>),
}

/// path → 规范化串（T4 json resultPath 绑定 / T5 期望报告 resultPath 比对共用，ADR-F3/F6）
pub fn path_canonical(p: &PathExpr) -> String {
    match p {
        PathExpr::Predicate(n) => format!("<{}>", n.0),
        PathExpr::Inverse(i) => format!("INV({})", path_canonical(i)),
        PathExpr::Sequence(v) => format!(
            "SEQ({})",
            v.iter().map(path_canonical).collect::<Vec<_>>().join(",")
        ),
        PathExpr::Alternative(v) => format!(
            "ALT({})",
            v.iter().map(path_canonical).collect::<Vec<_>>().join(",")
        ),
        PathExpr::ZeroOrMore(i) => format!("STAR({})", path_canonical(i)),
        PathExpr::OneOrMore(i) => format!("PLUS({})", path_canonical(i)),
        PathExpr::ZeroOrOne(i) => format!("OPT({})", path_canonical(i)),
    }
}

/// path 节点解析（IRI → Predicate；bnode → 结构分派）。
/// strange path 优先级：rdf:first 列表 > inversePath 经 path-strange-001/002 实证；
/// 更深层（inversePath > alternativePath > zeroOrMore/oneOrMore/zeroOrOne）为 spec 语法
/// 规则推断，套件无 approved 用例背书（I8）；多谓语并存取最高优先级 + WARN。
pub(crate) fn parse_path(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
    warnings: &mut Vec<String>,
    visited: &mut HashSet<String>,
) -> Result<PathExpr, ShaclError> {
    match t {
        Term::NamedNode(n) => Ok(PathExpr::Predicate(n.clone())),
        Term::BlankNode(_) => {
            // 自引用 path bnode（如 _:b sh:inversePath _:b）防环：成环 → MalformedShape（非栈溢出）。
            // visited 为递归栈语义（返回即移除）——同一 bnode 被列表多处引用是 DAG 非环
            // （path-complex-002 的 `( _:pinv _:pinv )` approved 实证，批 F T5 首跑修复）
            if !visited.insert(term_key(t)) {
                return Err(ShaclError::MalformedShape(format!(
                    "path 表达式成环: {}",
                    term_key(t)
                )));
            }
            let r = parse_path_bnode(by_subject, t, warnings, visited);
            visited.remove(&term_key(t));
            r
        }
        _ => Err(ShaclError::MalformedShape(format!(
            "sh:path 值须为 IRI 或 path bnode: {}",
            term_key(t)
        ))),
    }
}

/// path bnode 结构分派（visited 入栈由调用方负责）
fn parse_path_bnode(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
    warnings: &mut Vec<String>,
    visited: &mut HashSet<String>,
) -> Result<PathExpr, ShaclError> {
    {
        let sq = by_subject.get(&term_key(t)).ok_or_else(|| {
            ShaclError::MalformedShape(format!("path bnode 无结构: {}", term_key(t)))
        })?;
        let mut found: Vec<&str> = Vec::new();
        for pred in [
            "inversePath",
            "alternativePath",
            "zeroOrMorePath",
            "oneOrMorePath",
            "zeroOrOnePath",
        ] {
            if !objects(sq, &sh(pred)).is_empty() {
                found.push(pred);
            }
        }
        let is_list = !objects(sq, &rdf_nn("first")).is_empty();
        if is_list {
            if !found.is_empty() {
                warnings.push(format!(
                    "strange path 多谓语并存取列表优先（WARN）: {} + {:?}",
                    term_key(t),
                    found
                ));
            }
            let members = walk_list(by_subject, t)?;
            if members.is_empty() {
                return Err(ShaclError::MalformedShape("空 sequence path".into()));
            }
            return Ok(PathExpr::Sequence(
                members
                    .iter()
                    .map(|m| parse_path(by_subject, m, warnings, visited))
                    .collect::<Result<Vec<_>, _>>()?,
            ));
        }
        if found.len() > 1 {
            warnings.push(format!(
                "strange path 多谓语并存取最高优先级（WARN）: {} {:?}",
                term_key(t),
                found
            ));
        }
        let first = found.first().copied();
        match first {
            Some("inversePath") => Ok(PathExpr::Inverse(Box::new(parse_path(
                by_subject,
                &objects(sq, &sh("inversePath"))[0],
                warnings,
                visited,
            )?))),
            Some("alternativePath") => {
                let members = walk_list(by_subject, &objects(sq, &sh("alternativePath"))[0])?;
                Ok(PathExpr::Alternative(
                    members
                        .iter()
                        .map(|m| parse_path(by_subject, m, warnings, visited))
                        .collect::<Result<Vec<_>, _>>()?,
                ))
            }
            Some("zeroOrMorePath") => Ok(PathExpr::ZeroOrMore(Box::new(parse_path(
                by_subject,
                &objects(sq, &sh("zeroOrMorePath"))[0],
                warnings,
                visited,
            )?))),
            Some("oneOrMorePath") => Ok(PathExpr::OneOrMore(Box::new(parse_path(
                by_subject,
                &objects(sq, &sh("oneOrMorePath"))[0],
                warnings,
                visited,
            )?))),
            Some("zeroOrOnePath") => Ok(PathExpr::ZeroOrOne(Box::new(parse_path(
                by_subject,
                &objects(sq, &sh("zeroOrOnePath"))[0],
                warnings,
                visited,
            )?))),
            _ => Err(ShaclError::MalformedShape(format!(
                "path bnode 无可识别路径谓语: {}",
                term_key(t)
            ))),
        }
    }
}
