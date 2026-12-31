//! Issue `#145`: `VALUES` 与单目 `FILTER IN` 跨算子分发辅助模块（全迭代，`<= 600` 行）。

use super::analysis::{
    expr_free_vars, expr_is_pure_deterministic, expr_lang_case_insensitive_safe,
    guaranteed_bound_vars, is_null_rejecting, is_property_function_iri, pattern_has_static_error,
    term_is_exact_same_term_eq_safe, visible_vars,
};
use super::MAX_EXPAND_ROWS;
use crate::algebra::{Expr, GraphName, GraphPattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::exec::physical::{expr_may_raise_static_error, term_same_term};
use rena_rdf::term::Term;
use std::collections::HashSet;

#[inline]
pub(super) fn wrap_semi(l: GraphPattern, r: GraphPattern, anti: bool) -> GraphPattern {
    if anti {
        GraphPattern::AntiJoin {
            left: Box::new(l),
            right: Box::new(r),
        }
    } else {
        GraphPattern::SemiJoin {
            left: Box::new(l),
            right: Box::new(r),
        }
    }
}

#[inline]
fn can_push_values_left(
    vset: &HashSet<String>,
    left: &GraphPattern,
    right: &GraphPattern,
    expr: Option<&Expr>,
) -> bool {
    if pattern_has_static_error(right)
        || expr.is_some_and(expr_may_raise_static_error)
        || vset.is_disjoint(&visible_vars(left))
    {
        return false;
    }
    let (vis_r, gb_l) = (visible_vars(right), guaranteed_bound_vars(left));
    vset.iter()
        .filter(|vn| vis_r.contains(*vn))
        .all(|vn| gb_l.contains(vn))
}

#[inline]
pub(super) fn graph_allows_vars(graph: &GraphName, vset: &HashSet<String>) -> bool {
    match graph {
        GraphName::Variable(gv) => !vset.contains(&gv.0),
        GraphName::Enumerate { backfill } => backfill.as_ref().is_none_or(|h| !vset.contains(&h.0)),
        GraphName::Named(_) | GraphName::DefaultSource(_) | GraphName::Default => true,
    }
}

pub(super) fn split_safe_conjuncts(expr: Expr, out: &mut Vec<Expr>) -> bool {
    let (mut stack, mut split_any) = (vec![expr], false);
    while let Some(cur) = stack.pop() {
        if let Expr::And(a, b) = cur {
            let b_safe = !expr_may_raise_static_error(&b)
                || matches!(&*b, Expr::Exists(s) | Expr::NotExists(s) if !pattern_has_static_error(s));
            if !expr_may_raise_static_error(&a) && b_safe {
                stack.push(*b);
                stack.push(*a);
                split_any = true;
                continue;
            }
            out.push(Expr::And(a, b));
        } else {
            out.push(cur);
        }
    }
    split_any
}

#[inline]
pub(super) fn branch_null_rejected(
    e: &Expr,
    fv: &HashSet<String>,
    branch: &GraphPattern,
    vis_b: &HashSet<String>,
) -> bool {
    !expr_may_raise_static_error(e)
        && !pattern_has_static_error(branch)
        && fv
            .iter()
            .any(|vn| !vis_b.contains(vn) && is_null_rejecting(e, &Variable(vn.clone())))
}

#[inline]
pub(super) fn join_filter_push_sides(
    e: &Expr,
    fv: &HashSet<String>,
    l: &GraphPattern,
    r: &GraphPattern,
) -> (bool, bool) {
    let (vis_l, vis_r) = (visible_vars(l), visible_vars(r));
    let can_l = fv.is_subset(&vis_l)
        && (fv.is_disjoint(&vis_r)
            || (fv.is_subset(&guaranteed_bound_vars(l)) && expr_lang_case_insensitive_safe(e)))
        && !pattern_has_static_error(r);
    let can_r = !can_l
        && fv.is_subset(&vis_r)
        && (fv.is_disjoint(&vis_l)
            || (fv.is_subset(&guaranteed_bound_vars(r)) && expr_lang_case_insensitive_safe(e)))
        && !pattern_has_static_error(l);
    (can_l, can_r)
}

fn is_single_o_leftjoin_bgp(p: &GraphPattern, var_name: &str) -> bool {
    let mut cur = p;
    let pats = loop {
        match cur {
            GraphPattern::Bgp(pats) => break pats,
            GraphPattern::LeftJoin { left, .. } => cur = left,
            _ => return false,
        }
    };
    let (mut count, mut ok) = (0usize, false);
    for tp in pats {
        let sm = matches!(&tp.s, TermPat::Var(s) if s == var_name);
        let om = matches!(&tp.o, TermPat::Var(o) if o == var_name);
        if sm && om {
            return false;
        }
        if sm || om {
            count += 1;
            ok = om && matches!(&tp.p, PredicatePat::Iri(i) if !is_property_function_iri(i));
        }
    }
    count == 1 && ok
}

pub(super) type ValuesTable = (Vec<Variable>, Vec<Vec<Option<Term>>>);

pub(super) fn try_filter_in_to_values(expr: &Expr, inner: &GraphPattern) -> Option<ValuesTable> {
    let Expr::FunctionCall { iri, args } = expr else {
        return None;
    };
    if iri.0 != "IN" || args.is_empty() {
        return None;
    }
    let Expr::Variable(v) = &args[0] else {
        return None;
    };
    if args.len() == 1 {
        return (!pattern_has_static_error(inner)).then(|| (vec![v.clone()], Vec::new()));
    }
    if args.len() - 1 > MAX_EXPAND_ROWS
        || is_single_o_leftjoin_bgp(inner, &v.0)
        || !guaranteed_bound_vars(inner).contains(&v.0)
    {
        return None;
    }
    let mut dedup: Vec<Term> = Vec::with_capacity(args.len() - 1);
    for a in &args[1..] {
        let Expr::Term(t) = a else { return None };
        if !term_is_exact_same_term_eq_safe(t) {
            return None;
        }
        if !dedup.iter().any(|x| term_same_term(x, t)) {
            dedup.push(t.clone());
        }
    }
    Some((
        vec![v.clone()],
        dedup.into_iter().map(|t| vec![Some(t)]).collect(),
    ))
}

pub(super) fn push_values_into(
    vars: Vec<Variable>,
    rows: Vec<Vec<Option<Term>>>,
    target: GraphPattern,
    budget: &mut usize,
    changed: &mut bool,
) -> GraphPattern {
    if rows.is_empty() && !pattern_has_static_error(&target) {
        *changed = true;
        return GraphPattern::Values {
            vars,
            rows: Vec::new(),
        };
    }
    if rows.len() > MAX_EXPAND_ROWS {
        return GraphPattern::Join(
            Box::new(GraphPattern::Values { vars, rows }),
            Box::new(target),
        );
    }
    enum VWork {
        Push(Vec<Variable>, Vec<Vec<Option<Term>>>, GraphPattern),
        Union2,
        LeftJoinR(GraphPattern, Option<Expr>),
        SemiJoinR(GraphPattern, bool),
        Graph(GraphName),
        Filter(Expr),
    }
    let vset: HashSet<String> = vars.iter().map(|v| v.0.clone()).collect();
    let (mut work, mut out) = (vec![VWork::Push(vars, rows, target)], Vec::new());
    while let Some(w) = work.pop() {
        match w {
            VWork::Push(vs, rs, p) => match p {
                GraphPattern::Empty => {
                    *changed = true;
                    out.push(GraphPattern::Values { vars: vs, rows: rs });
                }
                GraphPattern::Union(l, r)
                    if *budget >= 2
                        && (!vset.is_disjoint(&visible_vars(&l))
                            || !vset.is_disjoint(&visible_vars(&r))) =>
                {
                    *budget -= 2;
                    *changed = true;
                    work.push(VWork::Union2);
                    work.push(VWork::Push(vs.clone(), rs.clone(), *r));
                    work.push(VWork::Push(vs, rs, *l));
                }
                GraphPattern::LeftJoin { left, right, expr }
                    if can_push_values_left(&vset, &left, &right, expr.as_ref()) =>
                {
                    *changed = true;
                    work.push(VWork::LeftJoinR(*right, expr));
                    work.push(VWork::Push(vs, rs, *left));
                }
                GraphPattern::SemiJoin { left, right }
                    if can_push_values_left(&vset, &left, &right, None) =>
                {
                    *changed = true;
                    work.push(VWork::SemiJoinR(*right, false));
                    work.push(VWork::Push(vs, rs, *left));
                }
                GraphPattern::AntiJoin { left, right }
                    if can_push_values_left(&vset, &left, &right, None) =>
                {
                    *changed = true;
                    work.push(VWork::SemiJoinR(*right, true));
                    work.push(VWork::Push(vs, rs, *left));
                }
                GraphPattern::Graph { graph, inner } if graph_allows_vars(&graph, &vset) => {
                    *changed = true;
                    work.push(VWork::Graph(graph));
                    work.push(VWork::Push(vs, rs, *inner));
                }
                GraphPattern::Filter { expr, inner }
                    if expr_is_pure_deterministic(&expr)
                        && expr_free_vars(&expr).is_disjoint(&vset) =>
                {
                    *changed = true;
                    work.push(VWork::Filter(expr));
                    work.push(VWork::Push(vs, rs, *inner));
                }
                other => out.push(GraphPattern::Join(
                    Box::new(GraphPattern::Values { vars: vs, rows: rs }),
                    Box::new(other),
                )),
            },
            VWork::Union2 => {
                let (r, l) = (out.pop().expect("vur"), out.pop().expect("vul"));
                out.push(GraphPattern::Union(Box::new(l), Box::new(r)));
            }
            VWork::LeftJoinR(r, expr) => {
                let l = out.pop().expect("vljl");
                out.push(GraphPattern::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                });
            }
            VWork::SemiJoinR(r, anti) => {
                let l = out.pop().expect("vsjl");
                out.push(wrap_semi(l, r, anti));
            }
            VWork::Graph(graph) => {
                let i = out.pop().expect("vgi");
                out.push(GraphPattern::Graph {
                    graph,
                    inner: Box::new(i),
                });
            }
            VWork::Filter(expr) => {
                let i = out.pop().expect("vfi");
                out.push(GraphPattern::Filter {
                    expr,
                    inner: Box::new(i),
                });
            }
        }
    }
    out.pop().expect("push_values_into root")
}
