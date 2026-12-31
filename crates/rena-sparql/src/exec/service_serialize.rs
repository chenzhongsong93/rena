//! SERVICE inner 物理计划 → SPARQL 文本序列化（批 CE-A1，ADR-CE2；P3 #4
//! 移门回拉——SERVICE 真实联邦执行面的远端查询文本单源）。
//!
//! 子集（设计书 §0 P3 #4 行）：BGP（含 GRAPH <g> 包裹）/ FILTER / OPTIONAL
//! / UNION / VALUES / BIND / 子查询投影 / 嵌套 SERVICE（常量或变量端点）。
//! 其余形态（属性路径 PathScan、聚合 Group、DISTINCT/REDUCED/ORDER BY/
//! OFFSET·LIMIT、MINUS、属性函数族 KnnScan/KnnAnnScan/PprScan/ScoreScan/
//! ScorePipe/BestCandidateScan、BackfillGraphVar、Leapfrog、triple term /
//! reified / bnode 模式项、EXISTS/NOT EXISTS 表达式）**fail-closed Err**——
//! 不静默退化（SPQ-264 锁）。
//!
//! 项序列化经 rena-rdf canonical 词法形态写出器单源（`write_term_canonical`
//! ——C3 ECHAR/`\uXXXX` 大写转义、lang 小写、`<<( )>>` triple term 形态均
//! 合法 SPARQL 1.2 词法，回读经本仓 parser 语义等价）。
//!
//! 迭代化纪律（批 K ADR-K1 同型）：左深脊柱（Join-left/Union-left/
//! LeftJoin-left/Filter/Extend）显式栈收帧，右支递归有界（组嵌套经
//! parser MAX_PARSE_DEPTH 封顶）。

use crate::algebra::{Expr, GraphName, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::physical::PhysicalOp;
use rena_rdf::serializer::canonical::write_term_canonical;
use rena_rdf::term::{Literal, NamedNode, Term};

/// 不支持形态的 fail-closed 错误（单源——错误消息含「SERVICE 序列化」锚，
/// SPQ-264 断言面）
fn unsupported(what: &str) -> ExprError {
    ExprError::Value(format!(
        "SERVICE 序列化不支持 {what}（fail-closed：不静默退化为近似查询）"
    ))
}

/// Term 的 SPARQL 词法形态（canonical 写出器单源；io::Write 落 Vec<u8>
/// 恒成功，RdfError 防御性映射）
fn term_text(t: &Term) -> Result<String, ExprError> {
    let mut buf: Vec<u8> = Vec::new();
    write_term_canonical(t, &mut buf)
        .map_err(|e| ExprError::Value(format!("SERVICE 序列化项写出失败: {e}")))?;
    String::from_utf8(buf).map_err(|e| ExprError::Value(format!("SERVICE 序列化编码失败: {e}")))
}

/// IRI 的 `<...>` 词法形态（经 canonical 写出器——转义规则单源）
fn iri_text(iri: &str) -> Result<String, ExprError> {
    term_text(&Term::NamedNode(NamedNode::new(iri)))
}

/// 模式项序列化：变量/IRI/字面量在子集内；bnode/triple term/reified
/// fail-closed（bnode 模式项跨文档标签语义无法经文本保真）
fn term_pat_text(t: &TermPat) -> Result<String, ExprError> {
    match t {
        TermPat::Var(v) => Ok(format!("?{v}")),
        TermPat::Iri(i) => iri_text(i),
        TermPat::Literal(lex, dt, lang, dir) => term_text(&Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::BlankNode(_) => Err(unsupported("bnode 模式项")),
        _ => Err(unsupported("triple term / reified 模式项")),
    }
}

/// 谓语位序列化：常量 IRI 或变量谓语（parser 的 `PathExpr::Iri("?v")`
/// 占位编码）；真属性路径不在子集（PathScan 叶臂亦在叶分派处拦截）
fn pred_text(p: &PredicatePat) -> Result<String, ExprError> {
    match p {
        PredicatePat::Iri(i) => iri_text(i),
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => Ok(v.clone()),
        _ => Err(unsupported("属性路径谓语")),
    }
}

/// 表达式序列化（代数 Expr 子集；EXISTS/NOT EXISTS fail-closed——内嵌图
/// 模式的序列化面由查询文法 `[56] ExistsFunc` 的完整 GroupGraphPattern
/// 承担，超出本批子集裁决）
fn expr_text(e: &Expr) -> Result<String, ExprError> {
    Ok(match e {
        Expr::Variable(v) => format!("?{}", v.0),
        Expr::Term(t) => term_text(t)?,
        Expr::And(a, b) => format!("({} && {})", expr_text(a)?, expr_text(b)?),
        Expr::Or(a, b) => format!("({} || {})", expr_text(a)?, expr_text(b)?),
        Expr::Not(a) => format!("!({})", expr_text(a)?),
        Expr::Eq(a, b) => format!("({} = {})", expr_text(a)?, expr_text(b)?),
        Expr::Ne(a, b) => format!("({} != {})", expr_text(a)?, expr_text(b)?),
        Expr::Lt(a, b) => format!("({} < {})", expr_text(a)?, expr_text(b)?),
        Expr::Le(a, b) => format!("({} <= {})", expr_text(a)?, expr_text(b)?),
        Expr::Gt(a, b) => format!("({} > {})", expr_text(a)?, expr_text(b)?),
        Expr::Ge(a, b) => format!("({} >= {})", expr_text(a)?, expr_text(b)?),
        Expr::Add(a, b) => format!("({} + {})", expr_text(a)?, expr_text(b)?),
        Expr::Sub(a, b) => format!("({} - {})", expr_text(a)?, expr_text(b)?),
        Expr::Mul(a, b) => format!("({} * {})", expr_text(a)?, expr_text(b)?),
        Expr::Div(a, b) => format!("({} / {})", expr_text(a)?, expr_text(b)?),
        Expr::FunctionCall { iri, args } => {
            let name = iri.0.as_str();
            if name == "IN" || name == "NOT_IN" {
                // 中缀特殊形态：args[0] IN (rest...)——`IN(a,b)` 函数调用
                // 词法无法回读（parser 以关键字形态解析）
                let Some(first) = args.first() else {
                    return Err(unsupported("空参数 IN 表达式"));
                };
                let rest: Vec<String> =
                    args[1..].iter().map(expr_text).collect::<Result<_, _>>()?;
                let kw = if name == "IN" { "IN" } else { "NOT IN" };
                format!("({} {} ({}))", expr_text(first)?, kw, rest.join(", "))
            } else {
                let arg_text: Vec<String> = args.iter().map(expr_text).collect::<Result<_, _>>()?;
                if name.contains("://") {
                    // 扩展函数 IRI（rena:score 等）——`<iri>(args)` 泛型调用形态
                    format!("{}({})", iri_text(name)?, arg_text.join(", "))
                } else {
                    // 内建大写本地名（STR/REGEX/…）——关键字形态回读
                    format!("{name}({})", arg_text.join(", "))
                }
            }
        }
        Expr::Exists(_) | Expr::NotExists(_) => {
            return Err(unsupported("EXISTS / NOT EXISTS 表达式"))
        }
    })
}

/// inner 物理计划 → SPARQL 组模式文本（不含外层 SELECT 封套——封套由
/// service.rs 装配，VALUES 下推段同点注入）
pub(crate) fn serialize_body(op: &PhysicalOp) -> Result<String, ExprError> {
    enum Frame<'a> {
        Join(&'a PhysicalOp),
        Union(&'a PhysicalOp),
        LeftJoin(&'a PhysicalOp, Option<&'a Expr>),
        Filter(&'a Expr),
        Extend(&'a Variable, &'a Expr),
    }
    let mut frames: Vec<Frame> = Vec::new();
    let mut tail = op;
    loop {
        match tail {
            PhysicalOp::Join { left, right, .. } => {
                frames.push(Frame::Join(right));
                tail = left;
            }
            PhysicalOp::Union(l, r) => {
                frames.push(Frame::Union(r));
                tail = l;
            }
            PhysicalOp::LeftJoin {
                left, right, expr, ..
            } => {
                frames.push(Frame::LeftJoin(right, expr.as_ref()));
                tail = left;
            }
            PhysicalOp::Filter { input, expr, .. } => {
                frames.push(Frame::Filter(expr));
                tail = input;
            }
            PhysicalOp::Extend {
                input, var, expr, ..
            } => {
                frames.push(Frame::Extend(var, expr));
                tail = input;
            }
            _ => break,
        }
    }
    // 脊柱底叶臂（非脊柱节点；右支/内层递归有界——组嵌套 parser 封顶）
    let mut acc = serialize_leaf(tail)?;
    for f in frames.into_iter().rev() {
        acc = match f {
            Frame::Join(r) => format!("{acc} . {}", serialize_body(r)?),
            Frame::Union(r) => format!("{{ {acc} }} UNION {{ {} }}", serialize_body(r)?),
            Frame::LeftJoin(r, expr) => {
                // OPTIONAL 组内 FILTER 回读时仍归并进 LeftJoin 表达式槽
                //（SPARQL §18.2.2.8 收集语义），双向同构
                let mut s = format!("{acc} . OPTIONAL {{ {}", serialize_body(r)?);
                if let Some(e) = expr {
                    s.push_str(&format!(" FILTER({})", expr_text(e)?));
                }
                s.push_str(" }");
                s
            }
            Frame::Filter(e) => format!("{acc} . FILTER({})", expr_text(e)?),
            Frame::Extend(v, e) => format!("{acc} . BIND({} AS ?{})", expr_text(e)?, v.0),
        };
    }
    Ok(acc)
}

/// 脊柱底（非脊柱五形态）序列化：叶算子 + 非叶容器
fn serialize_leaf(op: &PhysicalOp) -> Result<String, ExprError> {
    match op {
        PhysicalOp::IndexScan { pattern, graph } => {
            let triple = format!(
                "{} {} {}",
                term_pat_text(&pattern.s)?,
                pred_text(&pattern.p)?,
                term_pat_text(&pattern.o)?
            );
            match graph {
                crate::algebra::GraphName::Default => Ok(triple),
                crate::algebra::GraphName::Named(g) => {
                    Ok(format!("GRAPH {} {{ {triple} }}", iri_text(g.0.as_str())?))
                }
                crate::algebra::GraphName::DefaultSource(_) => {
                    Err(unsupported("本地默认读图重映射不得外发为 GRAPH 子句"))
                }
                _ => Err(unsupported("变量图上下文（GRAPH ?g / Enumerate）")),
            }
        }
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            constraints,
            residual,
            ..
        } => {
            let triple = format!(
                "{} {} {}",
                term_pat_text(&pattern.s)?,
                pred_text(&pattern.p)?,
                term_pat_text(&pattern.o)?
            );
            let base = match graph {
                crate::algebra::GraphName::Default => triple,
                crate::algebra::GraphName::Named(g) => {
                    format!("GRAPH {} {{ {triple} }}", iri_text(g.0.as_str())?)
                }
                crate::algebra::GraphName::DefaultSource(_) => {
                    return Err(unsupported("本地默认读图重映射不得外发为 GRAPH 子句"));
                }
                _ => return Err(unsupported("变量图上下文（GRAPH ?g / Enumerate）")),
            };
            let mut parts = Vec::with_capacity(constraints.len() + usize::from(residual.is_some()));
            for c in constraints {
                parts.push(expr_text(&c.expr)?);
            }
            if let Some(res) = residual {
                parts.push(expr_text(res)?);
            }
            if parts.is_empty() {
                Ok(base)
            } else {
                Ok(format!("{base} . FILTER({})", parts.join(" && ")))
            }
        }
        PhysicalOp::Values { vars, rows } => {
            let mut s = String::from("VALUES (");
            for v in vars {
                s.push_str(&format!("?{} ", v.0));
            }
            s.push_str(") {");
            for row in rows {
                s.push_str(" (");
                for cell in row {
                    match cell {
                        Some(t) => s.push_str(&term_text(t)?),
                        None => s.push_str("UNDEF"),
                    }
                    s.push(' ');
                }
                s.push(')');
            }
            s.push_str(" }");
            Ok(s)
        }
        PhysicalOp::Service {
            silent,
            endpoint,
            inner,
        } => {
            let ep = match endpoint {
                TermPat::Iri(i) => iri_text(i)?,
                TermPat::Var(v) => format!("?{v}"),
                _ => return Err(unsupported("非常量/变量端点形态")),
            };
            let body = serialize_body(inner)?;
            if *silent {
                Ok(format!("SERVICE SILENT {ep} {{ {body} }}"))
            } else {
                Ok(format!("SERVICE {ep} {{ {body} }}"))
            }
        }
        PhysicalOp::Project { input, projection } => {
            let vars: Vec<String> = projection.iter().map(|v| format!("?{}", v.0)).collect();
            Ok(format!(
                "{{ SELECT {} WHERE {{ {} }} }}",
                vars.join(" "),
                serialize_body(input)?
            ))
        }
        PhysicalOp::GraphNames { graph } => match graph {
            GraphName::Named(name) => Ok(format!("GRAPH {} {{}}", iri_text(&name.0)?)),
            GraphName::Variable(var) => Ok(format!("GRAPH ?{} {{}}", var.0)),
            _ => Err(unsupported("empty graph enumeration context")),
        },
        PhysicalOp::Empty => Ok(String::new()),
        PhysicalOp::PathScan { .. } => Err(unsupported("属性路径（PathScan）")),
        PhysicalOp::Group { .. } => Err(unsupported("聚合（Group）")),
        PhysicalOp::Distinct(_) => Err(unsupported("DISTINCT")),
        PhysicalOp::Reduced(_) => Err(unsupported("REDUCED")),
        PhysicalOp::OrderBy { .. } => Err(unsupported("ORDER BY")),
        PhysicalOp::Slice { .. } => Err(unsupported("OFFSET/LIMIT")),
        PhysicalOp::Minus { .. } => Err(unsupported("MINUS")),
        PhysicalOp::SemiJoin { .. } | PhysicalOp::AntiJoin { .. } => Err(unsupported(
            "SemiJoin / AntiJoin 算子不支持联邦 SERVICE 序列化",
        )),
        PhysicalOp::KnnScan { .. }
        | PhysicalOp::KnnAnnScan { .. }
        | PhysicalOp::PprScan { .. }
        | PhysicalOp::PprPipe { .. }
        | PhysicalOp::ScoreScan { .. }
        | PhysicalOp::ScorePipe { .. }
        | PhysicalOp::BestCandidateScan { .. } => Err(unsupported(
            "属性函数算子（rena:knn/knn_ann/ppr/score/bestCandidate）",
        )),
        PhysicalOp::BackfillGraphVar { .. } => Err(unsupported("图变量回填算子")),
        PhysicalOp::ForEachGraph { .. } => Err(unsupported("GRAPH 逐图子算子")),
        PhysicalOp::Leapfrog { .. } => Err(unsupported("WCOJ Leapfrog 算子")),
        // 脊柱五形态（Join/LeftJoin/Union/Filter/Extend）经 serialize_body
        // 收帧——防御臂（serialize_body 右支递归不经本函数直达；不可达）
        PhysicalOp::Join { .. }
        | PhysicalOp::LeftJoin { .. }
        | PhysicalOp::Union(..)
        | PhysicalOp::Filter { .. }
        | PhysicalOp::Extend { .. } => serialize_body(op),
    }
}

#[cfg(test)]
mod default_source_tests {
    use super::*;
    use crate::{
        algebra::translate_update_where, ast::DatasetClause, exec::physical::plan,
        parser::parse_query,
    };

    // WITH remaps only local default reads; SERVICE keeps its own remote default.
    #[test]
    fn with_default_source_does_not_escape_into_service_body() {
        let query = parse_query("SELECT * WHERE { SERVICE <urn:remote> { ?s ?p ?o } }").unwrap();
        let algebra =
            translate_update_where(&query.pattern, &DatasetClause::default(), Some("urn:local"))
                .unwrap();
        let PhysicalOp::Service { inner, .. } = plan(&algebra.pattern).unwrap() else {
            panic!("SERVICE plan expected")
        };
        let body = serialize_body(&inner).unwrap();
        assert!(!body.contains("urn:local"));
        assert!(!body.contains("GRAPH"));
        assert!(body.contains("?s ?p ?o"));
    }

    // A misplaced local source must fail closed rather than becoming remote GRAPH.
    #[test]
    fn local_default_source_is_not_serialized_as_explicit_remote_graph() {
        let query = parse_query("SELECT * WHERE { ?s ?p ?o }").unwrap();
        let algebra =
            translate_update_where(&query.pattern, &DatasetClause::default(), Some("urn:local"))
                .unwrap();
        let plan = plan(&algebra.pattern).unwrap();
        assert!(serialize_body(&plan).is_err());
    }
}
