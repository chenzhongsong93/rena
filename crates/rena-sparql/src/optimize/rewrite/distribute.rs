//! Issue `#145`: `FILTER` / `VALUES` / `IN` 跨算子代数分发与安全 `LeftJoin` 归约 pass（迭代无递归，`<= 600` 行）。

use super::analysis::{
    expr_ast_size, expr_free_vars, expr_group_lang_case_insensitive_safe,
    expr_is_pure_deterministic, expr_lang_case_insensitive_safe, guaranteed_bound_vars,
    is_null_rejecting, pattern_has_static_error, visible_vars,
};
use super::distribute_values::{
    branch_null_rejected, graph_allows_vars, join_filter_push_sides, push_values_into,
    split_safe_conjuncts, try_filter_in_to_values, wrap_semi,
};
use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, Variable};
use crate::ast::TermPat;
use crate::exec::physical::{agg_may_raise_static_error, expr_may_raise_static_error};
use std::collections::HashSet;

pub(crate) fn run(
    root: GraphPattern,
    _graph: &GraphName,
    mut budget: usize,
) -> (GraphPattern, bool) {
    enum Work {
        Down(GraphPattern),
        Filter,
        Join,
        Union,
        Minus,
        SemiJoin(bool),
        LeftJoin,
        Graph(GraphName),
        Extend(Variable),
        Project(Vec<Variable>),
        Distinct,
        Reduced,
        OrderBy(Vec<(Expr, bool)>),
        Slice(usize, Option<usize>),
        Group(Vec<Variable>, Vec<(Variable, AggExpr)>),
        Subquery(Vec<Variable>),
        Service(bool, TermPat),
    }
    let (mut stack, mut vals) = (vec![Work::Down(root)], Vec::new());
    let (mut exprs, mut opt_exprs, mut changed) = (Vec::new(), Vec::new(), false);
    while let Some(w) = stack.pop() {
        match w {
            Work::Down(node) => match node {
                GraphPattern::Filter { expr, inner } => {
                    exprs.push(expr);
                    stack.push(Work::Filter);
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Join(l, r) => {
                    stack.push(Work::Join);
                    stack.push(Work::Down(*r));
                    stack.push(Work::Down(*l));
                }
                GraphPattern::Union(l, r) => {
                    stack.push(Work::Union);
                    stack.push(Work::Down(*r));
                    stack.push(Work::Down(*l));
                }
                GraphPattern::Minus(l, r) => {
                    stack.push(Work::Minus);
                    stack.push(Work::Down(*r));
                    stack.push(Work::Down(*l));
                }
                GraphPattern::SemiJoin { left, right } => {
                    stack.push(Work::SemiJoin(false));
                    stack.push(Work::Down(*right));
                    stack.push(Work::Down(*left));
                }
                GraphPattern::AntiJoin { left, right } => {
                    stack.push(Work::SemiJoin(true));
                    stack.push(Work::Down(*right));
                    stack.push(Work::Down(*left));
                }
                GraphPattern::LeftJoin { left, right, expr } => {
                    opt_exprs.push(expr);
                    stack.push(Work::LeftJoin);
                    stack.push(Work::Down(*right));
                    stack.push(Work::Down(*left));
                }
                GraphPattern::Graph { graph, inner } => {
                    stack.push(Work::Graph(graph));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Extend { inner, var, expr } => {
                    exprs.push(expr);
                    stack.push(Work::Extend(var));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Project { inner, projection } => {
                    stack.push(Work::Project(projection));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Distinct(i) => {
                    stack.push(Work::Distinct);
                    stack.push(Work::Down(*i));
                }
                GraphPattern::Reduced(i) => {
                    stack.push(Work::Reduced);
                    stack.push(Work::Down(*i));
                }
                GraphPattern::OrderBy { inner, conditions } => {
                    stack.push(Work::OrderBy(conditions));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Slice {
                    inner,
                    start,
                    length,
                } => {
                    stack.push(Work::Slice(start, length));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Group {
                    inner,
                    group_vars,
                    aggregations,
                } => {
                    stack.push(Work::Group(group_vars, aggregations));
                    stack.push(Work::Down(*inner));
                }
                GraphPattern::Subquery {
                    algebra,
                    projection,
                } => {
                    stack.push(Work::Subquery(projection));
                    stack.push(Work::Down(*algebra));
                }
                GraphPattern::Service {
                    silent,
                    endpoint,
                    inner,
                } => {
                    stack.push(Work::Service(silent, endpoint));
                    stack.push(Work::Down(*inner));
                }
                leaf @ (GraphPattern::Bgp(_)
                | GraphPattern::Path { .. }
                | GraphPattern::Values { .. }
                | GraphPattern::Empty) => vals.push(leaf),
            },
            Work::Filter => {
                let (e, i) = (exprs.pop().expect("e"), vals.pop().expect("i"));
                vals.push(distribute_filter(e, i, &mut budget, &mut changed));
            }
            Work::Join => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                vals.push(match (l, r) {
                    (GraphPattern::Values { vars, rows }, other)
                    | (other, GraphPattern::Values { vars, rows }) => {
                        push_values_into(vars, rows, other, &mut budget, &mut changed)
                    }
                    (l, r) => GraphPattern::Join(Box::new(l), Box::new(r)),
                });
            }
            Work::Union => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                vals.push(GraphPattern::Union(Box::new(l), Box::new(r)));
            }
            Work::Minus => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                vals.push(GraphPattern::Minus(Box::new(l), Box::new(r)));
            }
            Work::SemiJoin(anti) => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                vals.push(wrap_semi(l, r, anti));
            }
            Work::LeftJoin => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                let e = opt_exprs.pop().expect("lj expr");
                vals.push(GraphPattern::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr: e,
                });
            }
            Work::Graph(g) => {
                let i = vals.pop().expect("g inner");
                vals.push(GraphPattern::Graph {
                    graph: g,
                    inner: Box::new(i),
                });
            }
            Work::Extend(var) => {
                let (e, i) = (exprs.pop().expect("ext e"), vals.pop().expect("ext i"));
                vals.push(GraphPattern::Extend {
                    inner: Box::new(i),
                    var,
                    expr: e,
                });
            }
            Work::Project(projection) => {
                let i = vals.pop().expect("proj i");
                vals.push(GraphPattern::Project {
                    inner: Box::new(i),
                    projection,
                });
            }
            Work::Distinct => {
                let i = vals.pop().expect("d");
                vals.push(GraphPattern::Distinct(Box::new(i)));
            }
            Work::Reduced => {
                let i = vals.pop().expect("r");
                vals.push(GraphPattern::Reduced(Box::new(i)));
            }
            Work::OrderBy(conditions) => {
                let i = vals.pop().expect("ord i");
                vals.push(GraphPattern::OrderBy {
                    inner: Box::new(i),
                    conditions,
                });
            }
            Work::Slice(start, length) => {
                let i = vals.pop().expect("sl i");
                vals.push(GraphPattern::Slice {
                    inner: Box::new(i),
                    start,
                    length,
                });
            }
            Work::Group(group_vars, aggregations) => {
                let i = vals.pop().expect("grp i");
                vals.push(GraphPattern::Group {
                    inner: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            Work::Subquery(projection) => {
                let a = vals.pop().expect("sq a");
                vals.push(GraphPattern::Subquery {
                    algebra: Box::new(a),
                    projection,
                });
            }
            Work::Service(silent, endpoint) => {
                let i = vals.pop().expect("svc i");
                vals.push(GraphPattern::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
        }
    }
    (vals.pop().expect("distribute root"), changed)
}

fn distribute_filter(
    expr: Expr,
    mut cur: GraphPattern,
    budget: &mut usize,
    changed: &mut bool,
) -> GraphPattern {
    let mut conjuncts = Vec::new();
    if split_safe_conjuncts(expr, &mut conjuncts) {
        *changed = true;
    }
    for conj in conjuncts {
        cur = push_single_filter(conj, cur, budget, changed);
    }
    cur
}

fn push_single_filter(
    expr: Expr,
    root: GraphPattern,
    budget: &mut usize,
    changed: &mut bool,
) -> GraphPattern {
    enum FWork {
        Push(Expr, GraphPattern),
        JoinR(GraphPattern),
        JoinL(GraphPattern),
        Union2,
        LeftJoinR(GraphPattern, Option<Expr>),
        SemiJoinR(GraphPattern, bool),
        Graph(GraphName),
        Extend(Variable, Expr),
        Project(Vec<Variable>),
        Distinct,
        Reduced,
        OrderBy(Vec<(Expr, bool)>),
        Group(Vec<Variable>, Vec<(Variable, AggExpr)>),
    }

    let (mut work, mut out) = (vec![FWork::Push(expr, root)], Vec::new());
    while let Some(w) = work.pop() {
        match w {
            FWork::Push(e, p) => {
                if let Some((vars, rows)) = try_filter_in_to_values(&e, &p) {
                    *changed = true;
                    out.push(if rows.is_empty() {
                        GraphPattern::Values { vars, rows }
                    } else {
                        push_values_into(vars, rows, p, budget, changed)
                    });
                    continue;
                }
                let fv = expr_free_vars(&e);
                match p {
                    GraphPattern::Join(l, r) if expr_is_pure_deterministic(&e) => {
                        let (can_l, can_r) = join_filter_push_sides(&e, &fv, &l, &r);
                        if can_l {
                            *changed = true;
                            work.push(FWork::JoinR(*r));
                            work.push(FWork::Push(e, *l));
                        } else if can_r {
                            *changed = true;
                            work.push(FWork::JoinL(*l));
                            work.push(FWork::Push(e, *r));
                        } else {
                            out.push(GraphPattern::Filter {
                                expr: e,
                                inner: Box::new(GraphPattern::Join(l, r)),
                            });
                        }
                    }
                    GraphPattern::LeftJoin {
                        left,
                        right,
                        expr: lj_e,
                    } => {
                        let static_ok = !expr_may_raise_static_error(&e)
                            && !pattern_has_static_error(&right)
                            && lj_e
                                .as_ref()
                                .is_none_or(|ce| !expr_may_raise_static_error(ce));
                        let (vis_l, vis_r) = (visible_vars(&left), visible_vars(&right));
                        let can_reduce = static_ok
                            && fv.iter().any(|vn| {
                                vis_r.contains(vn)
                                    && !vis_l.contains(vn)
                                    && is_null_rejecting(&e, &Variable(vn.clone()))
                            });
                        if can_reduce {
                            *changed = true;
                            let j = GraphPattern::Join(left, right);
                            let base = match lj_e {
                                Some(ce) => GraphPattern::Filter {
                                    expr: ce,
                                    inner: Box::new(j),
                                },
                                None => j,
                            };
                            work.push(FWork::Push(e, base));
                        } else if expr_is_pure_deterministic(&e)
                            && static_ok
                            && fv.is_subset(&vis_l)
                            && fv.is_disjoint(&vis_r)
                        {
                            *changed = true;
                            work.push(FWork::LeftJoinR(*right, lj_e));
                            work.push(FWork::Push(e, *left));
                        } else {
                            out.push(GraphPattern::Filter {
                                expr: e,
                                inner: Box::new(GraphPattern::LeftJoin {
                                    left,
                                    right,
                                    expr: lj_e,
                                }),
                            });
                        }
                    }
                    GraphPattern::Union(l, r) => {
                        let (vis_l, vis_r) = (visible_vars(&l), visible_vars(&r));
                        let l_dead = branch_null_rejected(&e, &fv, &l, &vis_l);
                        let r_dead = branch_null_rejected(&e, &fv, &r, &vis_r);
                        if l_dead && r_dead {
                            *changed = true;
                            out.push(GraphPattern::Values {
                                vars: vec![],
                                rows: vec![],
                            });
                        } else if l_dead && expr_is_pure_deterministic(&e) {
                            *changed = true;
                            work.push(FWork::Push(e, *r));
                        } else if r_dead && expr_is_pure_deterministic(&e) {
                            *changed = true;
                            work.push(FWork::Push(e, *l));
                        } else if expr_is_pure_deterministic(&e) && *budget >= expr_ast_size(&e) + 2
                        {
                            *budget -= 2;
                            *changed = true;
                            work.push(FWork::Union2);
                            work.push(FWork::Push(e.clone(), *r));
                            work.push(FWork::Push(e, *l));
                        } else {
                            out.push(GraphPattern::Filter {
                                expr: e,
                                inner: Box::new(GraphPattern::Union(l, r)),
                            });
                        }
                    }
                    GraphPattern::Graph { graph, inner }
                        if expr_is_pure_deterministic(&e) && graph_allows_vars(&graph, &fv) =>
                    {
                        *changed = true;
                        work.push(FWork::Graph(graph));
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::Extend {
                        inner,
                        var,
                        expr: ee,
                    } if !fv.contains(&var.0)
                        && !expr_may_raise_static_error(&e)
                        && !expr_may_raise_static_error(&ee) =>
                    {
                        *changed = true;
                        work.push(FWork::Extend(var, ee));
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::Project { inner, projection }
                        if expr_is_pure_deterministic(&e)
                            && (projection.iter().any(|v| v.0 == "*")
                                || fv.iter().all(|vn| projection.iter().any(|pr| &pr.0 == vn))) =>
                    {
                        *changed = true;
                        work.push(FWork::Project(projection));
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::Distinct(inner)
                        if expr_is_pure_deterministic(&e)
                            && expr_lang_case_insensitive_safe(&e) =>
                    {
                        *changed = true;
                        work.push(FWork::Distinct);
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::Reduced(inner)
                        if expr_is_pure_deterministic(&e)
                            && expr_lang_case_insensitive_safe(&e) =>
                    {
                        *changed = true;
                        work.push(FWork::Reduced);
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::OrderBy { inner, conditions }
                        if expr_is_pure_deterministic(&e)
                            && expr_lang_case_insensitive_safe(&e)
                            && !conditions
                                .iter()
                                .any(|(ce, _)| expr_may_raise_static_error(ce)) =>
                    {
                        *changed = true;
                        work.push(FWork::OrderBy(conditions));
                        work.push(FWork::Push(e, *inner));
                    }
                    GraphPattern::Group {
                        inner,
                        group_vars,
                        aggregations,
                    } if !group_vars.is_empty()
                        && !fv.is_empty()
                        && expr_is_pure_deterministic(&e)
                        && expr_group_lang_case_insensitive_safe(&e)
                        && !aggregations
                            .iter()
                            .any(|(_, a)| agg_may_raise_static_error(a)) =>
                    {
                        let gb_in = guaranteed_bound_vars(&inner);
                        let gset: HashSet<&str> = group_vars.iter().map(|v| v.0.as_str()).collect();
                        if fv
                            .iter()
                            .all(|vn| gset.contains(vn.as_str()) && gb_in.contains(vn))
                        {
                            *changed = true;
                            work.push(FWork::Group(group_vars, aggregations));
                            work.push(FWork::Push(e, *inner));
                        } else {
                            out.push(GraphPattern::Filter {
                                expr: e,
                                inner: Box::new(GraphPattern::Group {
                                    inner,
                                    group_vars,
                                    aggregations,
                                }),
                            });
                        }
                    }
                    GraphPattern::SemiJoin { left, right }
                        if expr_is_pure_deterministic(&e)
                            && fv.is_subset(&visible_vars(&left))
                            && !pattern_has_static_error(&right) =>
                    {
                        *changed = true;
                        work.push(FWork::SemiJoinR(*right, false));
                        work.push(FWork::Push(e, *left));
                    }
                    GraphPattern::AntiJoin { left, right }
                        if expr_is_pure_deterministic(&e)
                            && fv.is_subset(&visible_vars(&left))
                            && !pattern_has_static_error(&right) =>
                    {
                        *changed = true;
                        work.push(FWork::SemiJoinR(*right, true));
                        work.push(FWork::Push(e, *left));
                    }
                    other => out.push(GraphPattern::Filter {
                        expr: e,
                        inner: Box::new(other),
                    }),
                }
            }
            FWork::JoinR(r) => {
                let l = out.pop().expect("jr");
                out.push(GraphPattern::Join(Box::new(l), Box::new(r)));
            }
            FWork::JoinL(l) => {
                let r = out.pop().expect("jl");
                out.push(GraphPattern::Join(Box::new(l), Box::new(r)));
            }
            FWork::Union2 => {
                let (r, l) = (out.pop().expect("ur"), out.pop().expect("ul"));
                out.push(GraphPattern::Union(Box::new(l), Box::new(r)));
            }
            FWork::LeftJoinR(r, expr) => {
                let l = out.pop().expect("ljl");
                out.push(GraphPattern::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                });
            }
            FWork::SemiJoinR(r, anti) => {
                let l = out.pop().expect("sjl");
                out.push(wrap_semi(l, r, anti));
            }
            FWork::Graph(graph) => {
                let i = out.pop().expect("gi");
                out.push(GraphPattern::Graph {
                    graph,
                    inner: Box::new(i),
                });
            }
            FWork::Extend(var, expr) => {
                let i = out.pop().expect("ei");
                out.push(GraphPattern::Extend {
                    inner: Box::new(i),
                    var,
                    expr,
                });
            }
            FWork::Project(projection) => {
                let i = out.pop().expect("pi");
                out.push(GraphPattern::Project {
                    inner: Box::new(i),
                    projection,
                });
            }
            FWork::Distinct => {
                let i = out.pop().expect("d");
                out.push(GraphPattern::Distinct(Box::new(i)));
            }
            FWork::Reduced => {
                let i = out.pop().expect("r");
                out.push(GraphPattern::Reduced(Box::new(i)));
            }
            FWork::OrderBy(conditions) => {
                let i = out.pop().expect("oi");
                out.push(GraphPattern::OrderBy {
                    inner: Box::new(i),
                    conditions,
                });
            }
            FWork::Group(group_vars, aggregations) => {
                let i = out.pop().expect("gri");
                out.push(GraphPattern::Group {
                    inner: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
        }
    }
    out.pop().expect("push_single_filter root")
}
