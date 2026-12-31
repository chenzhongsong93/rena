//! Issue `#145`: 代数重写静态前提分析器（全迭代工作栈实现，免疫万层链爆栈）。
//!
//! 严格遵循 Spec Kit T2 安全不变量：
//! - 所有图模式遍历使用显式堆分配栈，绝不依赖调用栈递归；
//! - `must_error_when_unbound` 与 `is_null_rejecting` 双态分离，封堵 `1 IN (1, ?r)` 与 `!(?a=1 && ?r=2)` 误归约；
//! - `visible_vars` 对 `Bgp` 属性函数显式纳入 `RENA_KNN_SCORE_VAR` / `RENA_PPR_SCORE_VAR` 与 `?seedVar`，`SemiJoin`/`AntiJoin` 严格仅返回左支变量（I-4）；
//! - `pattern_has_static_error` 对 `Bgp` 内隐藏复杂 `PredicatePat::Path`（`translate.rs:294`）与属性函数 IRI 保守返回 `true`。

pub(crate) use super::analysis_expr::*;
use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, ReifiedTrail, TermPat};
use crate::exec::physical::{
    agg_may_raise_static_error, expr_may_raise_static_error, RENA_BEST_CANDIDATE, RENA_KNN,
    RENA_KNN_ANN, RENA_KNN_SCORE_VAR, RENA_SCORE,
};
use crate::exec::ppr::{parse_ppr_arg_spec, PprSeedSpec, RENA_PPR, RENA_PPR_SCORE_VAR};
use std::collections::HashSet;

#[inline]
pub(crate) fn is_property_function_iri(iri: &str) -> bool {
    matches!(
        iri,
        RENA_KNN | RENA_KNN_ANN | RENA_SCORE | RENA_BEST_CANDIDATE | RENA_PPR
    )
}

/// 仅放行不含属性函数 IRI 与复杂 `PredicatePat::Path`（允许简单变量谓词 `PathExpr::Iri("?...")`）。
pub(crate) fn bgp_is_simple_triples_only(pats: &[TriplePattern]) -> bool {
    pats.iter().all(|tp| match &tp.p {
        PredicatePat::Iri(iri) => !is_property_function_iri(iri),
        PredicatePat::Path(PathExpr::Iri(s)) => s.starts_with('?'),
        PredicatePat::Path(_) => false,
    })
}

pub(crate) fn collect_term_pat_vars(tp: &TermPat, out: &mut HashSet<String>) {
    let mut stack = vec![tp];
    while let Some(cur) = stack.pop() {
        match cur {
            TermPat::Var(v) => {
                out.insert(v.clone());
            }
            TermPat::TripleTerm(tt) => {
                stack.push(&tt.s);
                stack.push(&tt.p);
                stack.push(&tt.o);
            }
            TermPat::Reified(rf) => {
                stack.push(&rf.s);
                stack.push(&rf.p);
                stack.push(&rf.o);
                for trail in &rf.trail {
                    match trail {
                        ReifiedTrail::Reifier(r) => stack.push(r),
                        ReifiedTrail::Block(pats) => {
                            for bp in pats {
                                stack.push(&bp.s);
                                if let PredicatePat::Path(PathExpr::Iri(v)) = &bp.p {
                                    if let Some(name) = v.strip_prefix('?') {
                                        out.insert(name.to_string());
                                    }
                                }
                                stack.push(&bp.o);
                            }
                        }
                    }
                }
            }
            TermPat::Iri(_) | TermPat::Literal(..) | TermPat::BlankNode(_) => {}
        }
    }
}

pub(crate) fn collect_path_expr_vars(pe: &PathExpr, out: &mut HashSet<String>) {
    let mut stack = vec![pe];
    while let Some(cur) = stack.pop() {
        match cur {
            PathExpr::Iri(s) => {
                if let Some(name) = s.strip_prefix('?') {
                    out.insert(name.to_string());
                }
            }
            PathExpr::Inverse(i)
            | PathExpr::ZeroOrOne(i)
            | PathExpr::ZeroOrMore(i)
            | PathExpr::OneOrMore(i) => stack.push(i),
            PathExpr::Sequence(l, r) | PathExpr::Alternative(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            PathExpr::Negated { .. } => {}
        }
    }
}

pub(crate) fn collect_triple_pat_vars(tp: &TriplePattern, out: &mut HashSet<String>) {
    collect_term_pat_vars(&tp.s, out);
    collect_term_pat_vars(&tp.o, out);
    match &tp.p {
        PredicatePat::Iri(iri) if is_property_function_iri(iri) => {
            out.insert(RENA_KNN_SCORE_VAR.to_string());
            if iri == RENA_PPR {
                out.insert(RENA_PPR_SCORE_VAR.to_string());
                if let TermPat::Literal(lex, None, None, None) = &tp.o {
                    if let Some((PprSeedSpec::Var(sv), _, _)) = parse_ppr_arg_spec(lex) {
                        out.insert(sv);
                    }
                }
            }
        }
        PredicatePat::Iri(_) => {}
        PredicatePat::Path(pe) => collect_path_expr_vars(pe, out),
    }
}

/// 迭代收集代数节点外部可见变量集（严守 `Project`/`Group`/`Minus`/`SemiJoin`/`AntiJoin` 边界）。
pub(crate) fn visible_vars(root: &GraphPattern) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Bgp(pats) => pats
                .iter()
                .for_each(|tp| collect_triple_pat_vars(tp, &mut out)),
            GraphPattern::Path {
                subject,
                path,
                object,
            } => {
                collect_term_pat_vars(subject, &mut out);
                collect_path_expr_vars(path, &mut out);
                collect_term_pat_vars(object, &mut out);
            }
            GraphPattern::Values { vars, .. } => vars.iter().for_each(|v| {
                out.insert(v.0.clone());
            }),
            GraphPattern::Empty => {}
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. } => stack.push(inner),
            GraphPattern::Extend { inner, var, .. } => {
                out.insert(var.0.clone());
                stack.push(inner);
            }
            GraphPattern::Graph { graph, inner } => {
                match graph {
                    GraphName::Variable(v) => {
                        out.insert(v.0.clone());
                    }
                    GraphName::Enumerate { backfill: Some(h) } => {
                        out.insert(h.0.clone());
                    }
                    _ => {}
                }
                stack.push(inner);
            }
            GraphPattern::Service {
                endpoint, inner, ..
            } => {
                collect_term_pat_vars(endpoint, &mut out);
                stack.push(inner);
            }
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::LeftJoin {
                left: l, right: r, ..
            } => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::Minus(left, _)
            | GraphPattern::SemiJoin { left, .. }
            | GraphPattern::AntiJoin { left, .. } => {
                stack.push(left);
            }
            GraphPattern::Project { inner, projection }
            | GraphPattern::Subquery {
                algebra: inner,
                projection,
            } => {
                if projection.iter().any(|v| v.0 == "*") {
                    stack.push(inner);
                } else {
                    projection.iter().for_each(|v| {
                        out.insert(v.0.clone());
                    });
                }
            }
            GraphPattern::Group {
                group_vars,
                aggregations,
                ..
            } => {
                group_vars.iter().for_each(|v| {
                    out.insert(v.0.clone());
                });
                aggregations.iter().for_each(|(v, _)| {
                    out.insert(v.0.clone());
                });
            }
        }
    }
    out
}

/// 迭代计算代数节点必定绑定变量集合。
pub(crate) fn guaranteed_bound_vars(root: &GraphPattern) -> HashSet<String> {
    enum BWork<'a> {
        Down(&'a GraphPattern),
        Union2,
        Intersect2,
        AddStr(String),
        Restrict(&'a [Variable]),
    }
    let mut work: Vec<BWork<'_>> = vec![BWork::Down(root)];
    let mut res: Vec<HashSet<String>> = Vec::new();
    while let Some(item) = work.pop() {
        match item {
            BWork::Down(node) => match node {
                GraphPattern::Bgp(pats) => {
                    let mut set = HashSet::new();
                    for pat in pats {
                        if matches!(&pat.p, PredicatePat::Iri(i) if is_property_function_iri(i)) {
                            continue;
                        }
                        if let TermPat::Var(v) = &pat.s {
                            set.insert(v.clone());
                        }
                        if let TermPat::Var(v) = &pat.o {
                            set.insert(v.clone());
                        }
                        if let PredicatePat::Path(PathExpr::Iri(v)) = &pat.p {
                            if let Some(pvar) = v.strip_prefix('?') {
                                set.insert(pvar.to_string());
                            }
                        }
                    }
                    res.push(set);
                }
                GraphPattern::Path {
                    subject, object, ..
                } => {
                    let mut set = HashSet::new();
                    if let TermPat::Var(v) = subject {
                        set.insert(v.clone());
                    }
                    if let TermPat::Var(v) = object {
                        set.insert(v.clone());
                    }
                    res.push(set);
                }
                GraphPattern::Values { vars, rows } => {
                    let mut set = HashSet::new();
                    if !rows.is_empty() {
                        for (i, v) in vars.iter().enumerate() {
                            if rows
                                .iter()
                                .all(|row| row.get(i).and_then(|o| o.as_ref()).is_some())
                            {
                                set.insert(v.0.clone());
                            }
                        }
                    }
                    res.push(set);
                }
                GraphPattern::Graph { graph, inner } => {
                    match graph {
                        GraphName::Variable(v) => work.push(BWork::AddStr(v.0.clone())),
                        GraphName::Enumerate { backfill: Some(h) } => {
                            work.push(BWork::AddStr(h.0.clone()))
                        }
                        _ => {}
                    }
                    work.push(BWork::Down(inner));
                }
                GraphPattern::Join(l, r) => {
                    work.push(BWork::Union2);
                    work.push(BWork::Down(r));
                    work.push(BWork::Down(l));
                }
                GraphPattern::Union(l, r) => {
                    work.push(BWork::Intersect2);
                    work.push(BWork::Down(r));
                    work.push(BWork::Down(l));
                }
                GraphPattern::LeftJoin { left, .. }
                | GraphPattern::Minus(left, _)
                | GraphPattern::SemiJoin { left, .. }
                | GraphPattern::AntiJoin { left, .. }
                | GraphPattern::Filter { inner: left, .. }
                | GraphPattern::Distinct(left)
                | GraphPattern::Reduced(left)
                | GraphPattern::OrderBy { inner: left, .. }
                | GraphPattern::Slice { inner: left, .. } => work.push(BWork::Down(left)),
                GraphPattern::Extend { inner, var, expr } => {
                    if let Expr::Term(_) = expr {
                        work.push(BWork::AddStr(var.0.clone()));
                    }
                    work.push(BWork::Down(inner));
                }
                GraphPattern::Project { inner, projection }
                | GraphPattern::Subquery {
                    algebra: inner,
                    projection,
                } => {
                    if !projection.iter().any(|v| v.0 == "*") {
                        work.push(BWork::Restrict(projection));
                    }
                    work.push(BWork::Down(inner));
                }
                GraphPattern::Group {
                    inner, group_vars, ..
                } => {
                    work.push(BWork::Restrict(group_vars));
                    work.push(BWork::Down(inner));
                }
                GraphPattern::Service { .. } | GraphPattern::Empty => res.push(HashSet::new()),
            },
            BWork::Union2 => {
                let r = res.pop().expect("bound union right");
                let l = res.last_mut().expect("bound union left");
                l.extend(r);
            }
            BWork::Intersect2 => {
                let r = res.pop().expect("bound intersect right");
                let l = res.last_mut().expect("bound intersect left");
                l.retain(|v| r.contains(v));
            }
            BWork::AddStr(v) => {
                if let Some(top) = res.last_mut() {
                    top.insert(v);
                }
            }
            BWork::Restrict(proj) => {
                let keep: HashSet<&str> = proj.iter().map(|v| v.0.as_str()).collect();
                if let Some(top) = res.last_mut() {
                    top.retain(|v| keep.contains(v.as_str()));
                }
            }
        }
    }
    res.pop().expect("guaranteed_bound_vars root")
}

pub(crate) fn pattern_has_static_error(root: &GraphPattern) -> bool {
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Service { .. } | GraphPattern::Path { .. } => return true,
            GraphPattern::Bgp(pats) if !bgp_is_simple_triples_only(pats) => return true,
            GraphPattern::Bgp(_) | GraphPattern::Values { .. } | GraphPattern::Empty => {}
            GraphPattern::Filter { expr, inner } | GraphPattern::Extend { expr, inner, .. } => {
                if expr_may_raise_static_error(expr) {
                    return true;
                }
                stack.push(inner);
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                if expr.as_ref().is_some_and(expr_may_raise_static_error) {
                    return true;
                }
                stack.push(left);
                stack.push(right);
            }
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::Minus(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::Group {
                inner,
                aggregations,
                ..
            } => {
                if aggregations
                    .iter()
                    .any(|(_, a)| agg_may_raise_static_error(a))
                {
                    return true;
                }
                stack.push(inner);
            }
            GraphPattern::OrderBy { inner, conditions } => {
                if conditions
                    .iter()
                    .any(|(e, _)| expr_may_raise_static_error(e))
                {
                    return true;
                }
                stack.push(inner);
            }
            GraphPattern::Graph { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Subquery { algebra: inner, .. } => stack.push(inner),
        }
    }
    false
}

pub(crate) fn node_count(root: &GraphPattern) -> usize {
    let (mut count, mut stack) = (0usize, vec![root]);
    while let Some(cur) = stack.pop() {
        count += 1;
        match cur {
            GraphPattern::Bgp(_)
            | GraphPattern::Path { .. }
            | GraphPattern::Values { .. }
            | GraphPattern::Empty => {}
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Group { inner, .. }
            | GraphPattern::Service { inner, .. }
            | GraphPattern::Subquery { algebra: inner, .. } => stack.push(inner),
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::Minus(l, r)
            | GraphPattern::LeftJoin {
                left: l, right: r, ..
            }
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(l);
                stack.push(r);
            }
        }
    }
    count
}
