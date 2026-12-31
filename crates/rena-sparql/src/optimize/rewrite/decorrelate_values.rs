//! Issue `#145`: `VALUES` 与安全过滤向 `Group` / `Distinct(Project)` 的对称无 `UNDEF` 幂等下推辅助（全迭代，`<= 600` 行）。

use super::analysis::{
    expr_free_vars, expr_group_lang_case_insensitive_safe, expr_is_pure_deterministic,
    pattern_has_static_error, term_is_exact_same_term_eq_safe,
};
use super::decorrelate_exists::has_exists_iter;
use super::MAX_EXPAND_ROWS;
use crate::algebra::{AggExpr, Expr, GraphPattern, Variable};
use crate::exec::physical::{
    agg_may_raise_static_error, expr_may_raise_static_error, term_same_term,
};
use rena_rdf::term::Term;

fn check_values_payload(
    vars: &[Variable],
    rows: &[Vec<Option<Term>>],
) -> Option<(Vec<Vec<Option<Term>>>, bool)> {
    if vars.is_empty() || rows.is_empty() || rows.len() > MAX_EXPAND_ROWS {
        return None;
    }
    let mut dedup: Vec<Vec<Option<Term>>> = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != vars.len() {
            return None;
        }
        for cell in row {
            let t = cell.as_ref()?;
            if !term_is_exact_same_term_eq_safe(t) {
                return None;
            }
        }
        let seen = dedup.iter().any(|existing| {
            existing.iter().zip(row.iter()).all(|(a, b)| match (a, b) {
                (Some(ta), Some(tb)) => term_same_term(ta, tb),
                _ => false,
            })
        });
        if !seen {
            dedup.push(row.clone());
        }
    }
    let has_dups = dedup.len() < rows.len();
    Some((dedup, has_dups))
}

fn subtree_has_values_exact(
    root: &GraphPattern,
    vars: &[Variable],
    dedup_rows: &[Vec<Option<Term>>],
) -> bool {
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Values { vars: iv, rows: ir } if iv == vars && ir == dedup_rows => {
                return true
            }
            GraphPattern::Join(l, r) | GraphPattern::Union(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::LeftJoin { left, .. }
            | GraphPattern::SemiJoin { left, .. }
            | GraphPattern::AntiJoin { left, .. }
            | GraphPattern::Filter { inner: left, .. }
            | GraphPattern::Extend { inner: left, .. }
            | GraphPattern::Graph { inner: left, .. } => stack.push(left),
            _ => {}
        }
    }
    false
}

pub(super) fn try_push_values_into_group_or_distinct(
    l: GraphPattern,
    r: GraphPattern,
    budget: &mut usize,
    changed: &mut bool,
) -> GraphPattern {
    let (vars, rows, target, values_left) = match (l, r) {
        (GraphPattern::Values { vars, rows }, other) => (vars, rows, other, true),
        (other, GraphPattern::Values { vars, rows }) => (vars, rows, other, false),
        (l, r) => return GraphPattern::Join(Box::new(l), Box::new(r)),
    };
    let wrap_orig = |t: GraphPattern, vs: Vec<Variable>, rs: Vec<Vec<Option<Term>>>| {
        if values_left {
            GraphPattern::Join(
                Box::new(GraphPattern::Values { vars: vs, rows: rs }),
                Box::new(t),
            )
        } else {
            GraphPattern::Join(
                Box::new(t),
                Box::new(GraphPattern::Values { vars: vs, rows: rs }),
            )
        }
    };
    let Some((dedup_rows, has_dups)) = check_values_payload(&vars, &rows) else {
        return wrap_orig(target, vars, rows);
    };
    if *budget < 2 || pattern_has_static_error(&target) {
        return wrap_orig(target, vars, rows);
    }

    let (rewritten, pushed) = push_values_target(target, &vars, &dedup_rows, budget);
    if !pushed {
        return wrap_orig(rewritten, vars, rows);
    }
    *changed = true;
    if !has_dups {
        rewritten
    } else {
        wrap_orig(rewritten, vars, rows)
    }
}

fn push_values_target(
    target: GraphPattern,
    vars: &[Variable],
    dedup_rows: &[Vec<Option<Term>>],
    budget: &mut usize,
) -> (GraphPattern, bool) {
    let vars_in_proj = |proj: &[Variable]| {
        proj.iter().any(|p| p.0 == "*") || vars.iter().all(|v| proj.iter().any(|p| p.0 == v.0))
    };
    let push_into_group = |inner: Box<GraphPattern>,
                           group_vars: Vec<Variable>,
                           aggregations: Vec<(Variable, AggExpr)>,
                           budget: &mut usize|
     -> (GraphPattern, bool) {
        if group_vars.is_empty()
            || !vars.iter().all(|v| group_vars.iter().any(|g| g.0 == v.0))
            || aggregations
                .iter()
                .any(|(_, a)| agg_may_raise_static_error(a))
            || subtree_has_values_exact(&inner, vars, dedup_rows)
        {
            return (
                GraphPattern::Group {
                    inner,
                    group_vars,
                    aggregations,
                },
                false,
            );
        }
        *budget = budget.saturating_sub(2);
        let joined = GraphPattern::Join(
            Box::new(GraphPattern::Values {
                vars: vars.to_vec(),
                rows: dedup_rows.to_vec(),
            }),
            inner,
        );
        (
            GraphPattern::Group {
                inner: Box::new(joined),
                group_vars,
                aggregations,
            },
            true,
        )
    };
    let push_into_distinct_proj = |inner: Box<GraphPattern>,
                                   projection: Vec<Variable>,
                                   budget: &mut usize|
     -> (GraphPattern, bool) {
        if projection.iter().any(|v| v.0 == "*")
            || !vars_in_proj(&projection)
            || subtree_has_values_exact(&inner, vars, dedup_rows)
        {
            return (
                GraphPattern::Distinct(Box::new(GraphPattern::Project { inner, projection })),
                false,
            );
        }
        *budget = budget.saturating_sub(2);
        let joined = GraphPattern::Join(
            Box::new(GraphPattern::Values {
                vars: vars.to_vec(),
                rows: dedup_rows.to_vec(),
            }),
            inner,
        );
        (
            GraphPattern::Distinct(Box::new(GraphPattern::Project {
                inner: Box::new(joined),
                projection,
            })),
            true,
        )
    };

    let apply_leaf_target =
        |inner_target: GraphPattern, budget: &mut usize| -> (GraphPattern, bool) {
            match inner_target {
                GraphPattern::Group {
                    inner,
                    group_vars,
                    aggregations,
                } => push_into_group(inner, group_vars, aggregations, budget),
                GraphPattern::Project { inner, projection } => match *inner {
                    GraphPattern::Group {
                        inner: gi,
                        group_vars,
                        aggregations,
                    } if vars_in_proj(&projection) => {
                        let (g, ok) = push_into_group(gi, group_vars, aggregations, budget);
                        (
                            GraphPattern::Project {
                                inner: Box::new(g),
                                projection,
                            },
                            ok,
                        )
                    }
                    other => (
                        GraphPattern::Project {
                            inner: Box::new(other),
                            projection,
                        },
                        false,
                    ),
                },
                GraphPattern::Distinct(inner) => match *inner {
                    GraphPattern::Project {
                        inner: pi,
                        projection,
                    } => push_into_distinct_proj(pi, projection, budget),
                    other => (GraphPattern::Distinct(Box::new(other)), false),
                },
                other => (other, false),
            }
        };

    match target {
        GraphPattern::Subquery {
            algebra,
            projection,
        } => {
            if !vars_in_proj(&projection) {
                return (
                    GraphPattern::Subquery {
                        algebra,
                        projection,
                    },
                    false,
                );
            }
            let (next_alg, ok) = apply_leaf_target(*algebra, budget);
            (
                GraphPattern::Subquery {
                    algebra: Box::new(next_alg),
                    projection,
                },
                ok,
            )
        }
        other => apply_leaf_target(other, budget),
    }
}

pub(super) fn push_filter_into_subquery_group(
    expr: Expr,
    inner: GraphPattern,
    changed: &mut bool,
) -> GraphPattern {
    if has_exists_iter(&expr)
        || expr_may_raise_static_error(&expr)
        || !expr_is_pure_deterministic(&expr)
        || !expr_group_lang_case_insensitive_safe(&expr)
    {
        return GraphPattern::Filter {
            expr,
            inner: Box::new(inner),
        };
    }
    let fv = expr_free_vars(&expr);
    if fv.is_empty() || pattern_has_static_error(&inner) {
        return GraphPattern::Filter {
            expr,
            inner: Box::new(inner),
        };
    }
    let can_push =
        |vars_avail: &[Variable]| fv.iter().all(|v| vars_avail.iter().any(|a| &a.0 == v));
    match inner {
        GraphPattern::Subquery {
            algebra,
            projection,
        } if projection.iter().any(|p| p.0 == "*") || can_push(&projection) => match *algebra {
            GraphPattern::Project {
                inner: pi,
                projection: ip,
            } if can_push(&ip) => match *pi {
                GraphPattern::Group {
                    inner: gi,
                    group_vars,
                    aggregations,
                } if !group_vars.is_empty()
                    && can_push(&group_vars)
                    && !aggregations
                        .iter()
                        .any(|(_, a)| agg_may_raise_static_error(a)) =>
                {
                    *changed = true;
                    let nf = GraphPattern::Filter { expr, inner: gi };
                    GraphPattern::Subquery {
                        algebra: Box::new(GraphPattern::Project {
                            inner: Box::new(GraphPattern::Group {
                                inner: Box::new(nf),
                                group_vars,
                                aggregations,
                            }),
                            projection: ip,
                        }),
                        projection,
                    }
                }
                other => GraphPattern::Filter {
                    expr,
                    inner: Box::new(GraphPattern::Subquery {
                        algebra: Box::new(GraphPattern::Project {
                            inner: Box::new(other),
                            projection: ip,
                        }),
                        projection,
                    }),
                },
            },
            other => GraphPattern::Filter {
                expr,
                inner: Box::new(GraphPattern::Subquery {
                    algebra: Box::new(other),
                    projection,
                }),
            },
        },
        other => GraphPattern::Filter {
            expr,
            inner: Box::new(other),
        },
    }
}
