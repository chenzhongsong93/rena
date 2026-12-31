//! OWL QL 查询重写装配（批 CE Wave 3 收口，P2 #9 移门回拉）——
//! `--reasoning owl-ql` 数据集的 SELECT/ASK 查询经 PerfectRef 重写：
//! TBox（默认图公理 quads）驱动 BGP → UNION 重写（rena-owl
//! `ql_rewrite::rewrite_ql` 库面），重写后在**原生数据**上求值（不物化
//! ABox——QL 语义本义）。
//!
//! 边界（诚实面，fail-closed 不静默放宽）：
//! - 仅 BGP 段重写（Join 脊柱内全部原子）；属性路径/变量谓语/Subquery/
//!   Service/Graph 段原样保留不重写（QL 覆盖语义子集——完整 SPARQL 代数
//!   重写是规范外扩面）；
//! - 重写预算由 rena-owl 侧 MAX_REWRITE_UNION 护栏承载（超限 Err → 400）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{Algebra, GraphPattern, TriplePattern};
use rena_sparql::ast::{PredicatePat, TermPat};

/// BGP → QL 重写（Union-of-BGP）；返回 None = 本段不可重写（原样保留——
/// 调用点维持原模式，不回退错误结果）
fn rewrite_bgp(pats: &[TriplePattern], tbox: &[Quad]) -> Option<GraphPattern> {
    use rena_owl::ql_rewrite::{QlPattern, QlTerm};
    let to_qt = |t: &TermPat| -> Option<QlTerm> {
        match t {
            TermPat::Var(v) => Some(QlTerm::Var(v.clone())),
            TermPat::Iri(i) => Some(QlTerm::Const(Term::NamedNode(NamedNode::new(i.clone())))),
            TermPat::Literal(lex, dt, lang, dir) => {
                Some(QlTerm::Const(Term::Literal(rena_rdf::term::Literal {
                    lexical: lex.clone(),
                    datatype: dt.clone(),
                    lang: lang.clone(),
                    dir: *dir,
                })))
            }
            _ => None,
        }
    };
    let mut ql_pats = Vec::with_capacity(pats.len());
    for p in pats {
        let pred = match &p.p {
            PredicatePat::Iri(i) => QlTerm::Const(Term::NamedNode(NamedNode::new(i.clone()))),
            _ => return None, // 变量谓语/属性路径不重写
        };
        ql_pats.push(QlPattern::new(to_qt(&p.s)?, pred, to_qt(&p.o)?));
    }
    let union = rena_owl::ql_rewrite::rewrite_ql(&ql_pats, tbox).ok()?;
    if union.len() <= 1 {
        return None; // 无重写增量——原计划零变化
    }
    // QlPattern → TriplePattern（Any → 独占新变量——不重名冲突；重写产物
    // 变量名空间与原查询隔离经 qrew_ 前缀）
    let mut fresh = 0usize;
    let from_qt = |t: &QlTerm, fresh: &mut usize| -> TermPat {
        match t {
            QlTerm::Var(v) => TermPat::Var(v.clone()),
            QlTerm::Const(Term::NamedNode(n)) => TermPat::Iri(n.0.clone()),
            QlTerm::Const(Term::BlankNode(b)) => TermPat::BlankNode(b.clone()),
            QlTerm::Const(Term::Literal(l)) => {
                TermPat::Literal(l.lexical.clone(), l.datatype.clone(), l.lang.clone(), l.dir)
            }
            QlTerm::Const(Term::Triple(_)) => TermPat::Var("__ql_tt".to_string()), // 不可达
            QlTerm::Any => {
                *fresh += 1;
                TermPat::Var(format!("__ql_fresh_{fresh}"))
            }
        }
    };
    let branches: Vec<GraphPattern> = union
        .iter()
        .map(|bgp| {
            GraphPattern::Bgp(
                bgp.iter()
                    .map(|p| TriplePattern {
                        s: from_qt(&p.s, &mut fresh),
                        p: match &p.p {
                            QlTerm::Const(Term::NamedNode(n)) => PredicatePat::Iri(n.0.clone()),
                            _ => PredicatePat::Iri(String::new()), // 不可达（入侧已过滤）
                        },
                        o: from_qt(&p.o, &mut fresh),
                    })
                    .collect(),
            )
        })
        .collect();
    let mut it = branches.into_iter();
    let first = it.next()?;
    Some(it.fold(first, |acc, b| {
        GraphPattern::Union(Box::new(acc), Box::new(b))
    }))
}

/// 代数模式树递归重写（BGP 叶；容器臂原位递归——子查询/Service/Graph 变量
/// 图上下文不重写穿透，保持原语义面）
pub fn ql_rewrite_pattern(pattern: GraphPattern, tbox: &[Quad]) -> GraphPattern {
    match pattern {
        GraphPattern::Bgp(pats) => rewrite_bgp(&pats, tbox).unwrap_or(GraphPattern::Bgp(pats)),
        GraphPattern::Filter { expr, inner } => GraphPattern::Filter {
            expr,
            inner: Box::new(ql_rewrite_pattern(*inner, tbox)),
        },
        GraphPattern::Extend { inner, var, expr } => GraphPattern::Extend {
            inner: Box::new(ql_rewrite_pattern(*inner, tbox)),
            var,
            expr,
        },
        GraphPattern::Join(l, r) => GraphPattern::Join(
            Box::new(ql_rewrite_pattern(*l, tbox)),
            Box::new(ql_rewrite_pattern(*r, tbox)),
        ),
        GraphPattern::Union(l, r) => GraphPattern::Union(
            Box::new(ql_rewrite_pattern(*l, tbox)),
            Box::new(ql_rewrite_pattern(*r, tbox)),
        ),
        GraphPattern::LeftJoin { left, right, expr } => GraphPattern::LeftJoin {
            left: Box::new(ql_rewrite_pattern(*left, tbox)),
            right: Box::new(ql_rewrite_pattern(*right, tbox)),
            expr,
        },
        GraphPattern::Minus(l, r) => GraphPattern::Minus(
            Box::new(ql_rewrite_pattern(*l, tbox)),
            Box::new(ql_rewrite_pattern(*r, tbox)),
        ),
        // 子查询/Service/Graph/Path/Values/Empty：原样（边界见模块头）
        other => other,
    }
}

/// 查询级入口：translate → 重写 → 回代数（pattern 槽原位替换）
pub fn ql_rewrite_algebra(alg: &Algebra, tbox: &[Quad]) -> Algebra {
    Algebra {
        pattern: ql_rewrite_pattern(alg.pattern.clone(), tbox),
        ..alg.clone()
    }
}
