//! Issue `#145`: 子查询去关联、`VALUES` 进 `Group`/`Distinct` 对称无 `UNDEF` 幂等下推、死 `Extend`/聚合裁剪与 §18.6 `EXISTS` 转换（全迭代，`<= 600` 行）。

use super::analysis::{collect_pattern_all_vars, expr_free_vars};
use super::decorrelate_exists::{
    has_exists_iter, try_exists_to_semijoin, try_unnest_flat_subquery,
};
use super::decorrelate_values::{
    push_filter_into_subquery_group, try_push_values_into_group_or_distinct,
};
use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, Variable};
use crate::ast::TermPat;
use crate::exec::physical::{agg_may_raise_static_error, expr_may_raise_static_error};
use std::collections::HashSet;

pub(crate) fn run(
    root: GraphPattern,
    graph: &GraphName,
    sq_counter: &mut usize,
    mut budget: usize,
) -> (GraphPattern, bool) {
    enum Work {
        Down(GraphPattern, GraphName, bool, bool),
        Filter(GraphName, bool),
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
        Subquery(Vec<Variable>, bool, bool),
        Service(bool, TermPat),
    }

    let mut used_vars = collect_all_vars_iter(&root);
    let (mut stack, mut vals) = (
        vec![Work::Down(root, graph.clone(), false, false)],
        Vec::new(),
    );
    let (mut exprs, mut opt_exprs, mut changed) = (Vec::new(), Vec::new(), false);

    while let Some(w) = stack.pop() {
        match w {
            Work::Down(node, g, under_proj, in_svc) => match node {
                GraphPattern::Filter { expr, inner } => {
                    exprs.push(expr);
                    stack.push(Work::Filter(g.clone(), in_svc));
                    stack.push(Work::Down(*inner, g, under_proj, in_svc));
                }
                GraphPattern::Join(l, r) => {
                    stack.push(Work::Join);
                    stack.push(Work::Down(*r, g.clone(), under_proj, in_svc));
                    stack.push(Work::Down(*l, g, under_proj, in_svc));
                }
                GraphPattern::Union(l, r) => {
                    stack.push(Work::Union);
                    stack.push(Work::Down(*r, g.clone(), under_proj, in_svc));
                    stack.push(Work::Down(*l, g, under_proj, in_svc));
                }
                GraphPattern::Minus(l, r) => {
                    stack.push(Work::Minus);
                    stack.push(Work::Down(*r, g.clone(), false, in_svc));
                    stack.push(Work::Down(*l, g, under_proj, in_svc));
                }
                GraphPattern::SemiJoin { left, right } => {
                    stack.push(Work::SemiJoin(false));
                    stack.push(Work::Down(*right, g.clone(), false, in_svc));
                    stack.push(Work::Down(*left, g, under_proj, in_svc));
                }
                GraphPattern::AntiJoin { left, right } => {
                    stack.push(Work::SemiJoin(true));
                    stack.push(Work::Down(*right, g.clone(), false, in_svc));
                    stack.push(Work::Down(*left, g, under_proj, in_svc));
                }
                GraphPattern::LeftJoin { left, right, expr } => {
                    opt_exprs.push(expr);
                    stack.push(Work::LeftJoin);
                    stack.push(Work::Down(*right, g.clone(), false, in_svc));
                    stack.push(Work::Down(*left, g, under_proj, in_svc));
                }
                GraphPattern::Graph { graph: ng, inner } => {
                    let allow = under_proj
                        && matches!(
                            ng,
                            GraphName::Default | GraphName::DefaultSource(_) | GraphName::Named(_)
                        );
                    stack.push(Work::Graph(ng.clone()));
                    stack.push(Work::Down(*inner, ng, allow, in_svc));
                }
                GraphPattern::Extend { inner, var, expr } => {
                    exprs.push(expr);
                    stack.push(Work::Extend(var));
                    stack.push(Work::Down(*inner, g, under_proj, in_svc));
                }
                GraphPattern::Project { inner, projection } => {
                    let allow = !projection.iter().any(|v| v.0 == "*");
                    stack.push(Work::Project(projection));
                    stack.push(Work::Down(*inner, g, allow, in_svc));
                }
                GraphPattern::Distinct(i) => {
                    stack.push(Work::Distinct);
                    stack.push(Work::Down(*i, g, false, in_svc));
                }
                GraphPattern::Reduced(i) => {
                    stack.push(Work::Reduced);
                    stack.push(Work::Down(*i, g, false, in_svc));
                }
                GraphPattern::OrderBy { inner, conditions } => {
                    stack.push(Work::OrderBy(conditions));
                    stack.push(Work::Down(*inner, g, false, in_svc));
                }
                GraphPattern::Slice {
                    inner,
                    start,
                    length,
                } => {
                    stack.push(Work::Slice(start, length));
                    stack.push(Work::Down(*inner, g, false, in_svc));
                }
                GraphPattern::Group {
                    inner,
                    group_vars,
                    aggregations,
                } => {
                    stack.push(Work::Group(group_vars, aggregations));
                    stack.push(Work::Down(*inner, g, false, in_svc));
                }
                GraphPattern::Subquery {
                    algebra,
                    projection,
                } => {
                    stack.push(Work::Subquery(projection, under_proj, in_svc));
                    stack.push(Work::Down(*algebra, g, false, in_svc));
                }
                GraphPattern::Service {
                    silent,
                    endpoint,
                    inner,
                } => {
                    stack.push(Work::Service(silent, endpoint));
                    stack.push(Work::Down(*inner, g, false, true));
                }
                leaf @ (GraphPattern::Bgp(_)
                | GraphPattern::Path { .. }
                | GraphPattern::Values { .. }
                | GraphPattern::Empty) => vals.push(leaf),
            },
            Work::Filter(active_g, in_svc) => {
                let (e, i) = (exprs.pop().expect("e"), vals.pop().expect("i"));
                let next = try_exists_to_semijoin(e, i, &active_g, in_svc, &mut changed);
                vals.push(match next {
                    GraphPattern::Filter { expr, inner } => {
                        push_filter_into_subquery_group(expr, *inner, &mut changed)
                    }
                    other => other,
                });
            }
            Work::Join => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                vals.push(try_push_values_into_group_or_distinct(
                    l,
                    r,
                    &mut budget,
                    &mut changed,
                ));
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
                vals.push(if anti {
                    GraphPattern::AntiJoin {
                        left: Box::new(l),
                        right: Box::new(r),
                    }
                } else {
                    GraphPattern::SemiJoin {
                        left: Box::new(l),
                        right: Box::new(r),
                    }
                });
            }
            Work::LeftJoin => {
                let (r, l) = (vals.pop().expect("r"), vals.pop().expect("l"));
                let expr = opt_exprs.pop().expect("lj e");
                vals.push(GraphPattern::LeftJoin {
                    left: Box::new(l),
                    right: Box::new(r),
                    expr,
                });
            }
            Work::Graph(g) => {
                let i = vals.pop().expect("gi");
                vals.push(GraphPattern::Graph {
                    graph: g,
                    inner: Box::new(i),
                });
            }
            Work::Extend(var) => {
                let (e, i) = (exprs.pop().expect("ee"), vals.pop().expect("ei"));
                vals.push(GraphPattern::Extend {
                    inner: Box::new(i),
                    var,
                    expr: e,
                });
            }
            Work::Project(projection) => {
                let inner = vals.pop().expect("pi");
                vals.push(prune_project_dead_bindings(inner, projection, &mut changed));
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
                let i = vals.pop().expect("oi");
                vals.push(GraphPattern::OrderBy {
                    inner: Box::new(i),
                    conditions,
                });
            }
            Work::Slice(start, length) => {
                let i = vals.pop().expect("sli");
                vals.push(GraphPattern::Slice {
                    inner: Box::new(i),
                    start,
                    length,
                });
            }
            Work::Group(group_vars, aggregations) => {
                let i = vals.pop().expect("gri");
                vals.push(GraphPattern::Group {
                    inner: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            Work::Subquery(projection, under_proj, in_svc) => {
                let algebra = vals.pop().expect("sqa");
                if in_svc {
                    vals.push(GraphPattern::Subquery {
                        algebra: Box::new(algebra),
                        projection,
                    });
                } else {
                    vals.push(try_unnest_flat_subquery(
                        algebra,
                        projection,
                        under_proj,
                        sq_counter,
                        &mut used_vars,
                        &mut changed,
                    ));
                }
            }
            Work::Service(silent, endpoint) => {
                let i = vals.pop().expect("svci");
                vals.push(GraphPattern::Service {
                    silent,
                    endpoint,
                    inner: Box::new(i),
                });
            }
        }
    }

    (vals.pop().expect("decorrelate root"), changed)
}

fn prune_project_dead_bindings(
    inner: GraphPattern,
    projection: Vec<Variable>,
    changed: &mut bool,
) -> GraphPattern {
    if projection.iter().any(|v| v.0 == "*") {
        return GraphPattern::Project {
            inner: Box::new(inner),
            projection,
        };
    }
    enum Step {
        Filter(Expr),
        Extend(Variable, Expr),
    }
    let mut steps = Vec::new();
    let mut cur = inner;
    loop {
        match cur {
            GraphPattern::Filter { expr, inner } => {
                steps.push(Step::Filter(expr));
                cur = *inner;
            }
            GraphPattern::Extend { inner, var, expr } => {
                steps.push(Step::Extend(var, expr));
                cur = *inner;
            }
            other => {
                cur = other;
                break;
            }
        }
    }

    let mut needed: HashSet<String> = projection.iter().map(|v| v.0.clone()).collect();
    let mut kept = Vec::with_capacity(steps.len());
    for st in steps {
        match st {
            Step::Filter(e) => {
                needed.extend(expr_free_vars(&e));
                kept.push(Step::Filter(e));
            }
            Step::Extend(v, e) => {
                if !needed.contains(&v.0)
                    && !expr_may_raise_static_error(&e)
                    && !has_exists_iter(&e)
                {
                    *changed = true;
                } else {
                    needed.remove(&v.0);
                    needed.extend(expr_free_vars(&e));
                    kept.push(Step::Extend(v, e));
                }
            }
        }
    }

    if let GraphPattern::Group {
        inner: gi,
        group_vars,
        aggregations,
    } = cur
    {
        let total = aggregations.len();
        let mut kept_aggs = Vec::with_capacity(total);
        for (idx, (av, agg)) in aggregations.into_iter().enumerate() {
            let dead = !needed.contains(&av.0) && !agg_may_raise_static_error(&agg);
            let remaining_after = total - 1 - idx;
            let safe_count = !group_vars.is_empty() || (kept_aggs.len() + remaining_after) >= 1;
            if dead && safe_count {
                *changed = true;
            } else {
                kept_aggs.push((av, agg));
            }
        }
        cur = GraphPattern::Group {
            inner: gi,
            group_vars,
            aggregations: kept_aggs,
        };
    }

    let mut acc = cur;
    for st in kept.into_iter().rev() {
        acc = match st {
            Step::Filter(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(acc),
            },
            Step::Extend(var, expr) => GraphPattern::Extend {
                inner: Box::new(acc),
                var,
                expr,
            },
        };
    }
    GraphPattern::Project {
        inner: Box::new(acc),
        projection,
    }
}

fn collect_all_vars_iter(root: &GraphPattern) -> HashSet<String> {
    collect_pattern_all_vars(root)
}
