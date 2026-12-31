//! Issue `#145`: 表达式纯度、等值安全、`lang` 敏感性与空值拒绝（null-rejecting）静态分析辅助（全迭代，`<= 600` 行）。

use super::analysis::{collect_path_expr_vars, collect_term_pat_vars, collect_triple_pat_vars};
use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, Variable};
use crate::exec::physical::{expr_may_raise_static_error, is_known_builtin, XSD_STRING};
use rena_rdf::term::Term;
use std::collections::HashSet;

enum VarWork<'a> {
    Expr(&'a Expr),
    Pattern(&'a GraphPattern),
}

#[inline]
fn agg_inner_expr(a: &AggExpr) -> Option<&Expr> {
    match a {
        AggExpr::Count { expr, .. } => expr.as_deref(),
        AggExpr::Sum { expr, .. }
        | AggExpr::Min { expr, .. }
        | AggExpr::Max { expr, .. }
        | AggExpr::Avg { expr, .. }
        | AggExpr::GroupConcat { expr, .. }
        | AggExpr::Sample { expr, .. } => Some(expr),
    }
}

fn collect_vars_from_work<'a>(mut stack: Vec<VarWork<'a>>, out: &mut HashSet<String>) {
    while let Some(item) = stack.pop() {
        match item {
            VarWork::Expr(Expr::Variable(v)) => {
                out.insert(v.0.clone());
            }
            VarWork::Expr(Expr::Exists(p) | Expr::NotExists(p)) => {
                stack.push(VarWork::Pattern(p));
            }
            VarWork::Expr(Expr::Not(a)) => stack.push(VarWork::Expr(a)),
            VarWork::Expr(
                Expr::And(a, b)
                | Expr::Or(a, b)
                | Expr::Eq(a, b)
                | Expr::Ne(a, b)
                | Expr::Lt(a, b)
                | Expr::Le(a, b)
                | Expr::Gt(a, b)
                | Expr::Ge(a, b)
                | Expr::Add(a, b)
                | Expr::Sub(a, b)
                | Expr::Mul(a, b)
                | Expr::Div(a, b),
            ) => {
                stack.push(VarWork::Expr(a));
                stack.push(VarWork::Expr(b));
            }
            VarWork::Expr(Expr::FunctionCall { args, .. }) => {
                for a in args {
                    stack.push(VarWork::Expr(a));
                }
            }
            VarWork::Expr(Expr::Term(_)) => {}
            VarWork::Pattern(pat) => match pat {
                GraphPattern::Bgp(pats) => {
                    for tp in pats {
                        collect_triple_pat_vars(tp, out);
                    }
                }
                GraphPattern::Path {
                    subject,
                    path,
                    object,
                } => {
                    collect_term_pat_vars(subject, out);
                    collect_path_expr_vars(path, out);
                    collect_term_pat_vars(object, out);
                }
                GraphPattern::Values { vars, .. } => {
                    for v in vars {
                        out.insert(v.0.clone());
                    }
                }
                GraphPattern::Empty => {}
                GraphPattern::Filter { expr, inner } => {
                    stack.push(VarWork::Expr(expr));
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::Extend { inner, var, expr } => {
                    out.insert(var.0.clone());
                    stack.push(VarWork::Expr(expr));
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::Join(l, r)
                | GraphPattern::Union(l, r)
                | GraphPattern::Minus(l, r)
                | GraphPattern::SemiJoin { left: l, right: r }
                | GraphPattern::AntiJoin { left: l, right: r } => {
                    stack.push(VarWork::Pattern(l));
                    stack.push(VarWork::Pattern(r));
                }
                GraphPattern::LeftJoin { left, right, expr } => {
                    if let Some(e) = expr {
                        stack.push(VarWork::Expr(e));
                    }
                    stack.push(VarWork::Pattern(left));
                    stack.push(VarWork::Pattern(right));
                }
                GraphPattern::Graph { graph, inner } => {
                    if let GraphName::Variable(v) = graph {
                        out.insert(v.0.clone());
                    } else if let GraphName::Enumerate { backfill: Some(v) } = graph {
                        out.insert(v.0.clone());
                    }
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::Project { inner, projection }
                | GraphPattern::Subquery {
                    algebra: inner,
                    projection,
                } => {
                    for v in projection {
                        if v.0 != "*" {
                            out.insert(v.0.clone());
                        }
                    }
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::Distinct(i)
                | GraphPattern::Reduced(i)
                | GraphPattern::Slice { inner: i, .. } => stack.push(VarWork::Pattern(i)),
                GraphPattern::Service {
                    endpoint, inner, ..
                } => {
                    collect_term_pat_vars(endpoint, out);
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::OrderBy { inner, conditions } => {
                    for (e, _) in conditions {
                        stack.push(VarWork::Expr(e));
                    }
                    stack.push(VarWork::Pattern(inner));
                }
                GraphPattern::Group {
                    inner,
                    group_vars,
                    aggregations,
                } => {
                    for v in group_vars {
                        out.insert(v.0.clone());
                    }
                    for (v, agg) in aggregations {
                        out.insert(v.0.clone());
                        if let Some(e) = agg_inner_expr(agg) {
                            stack.push(VarWork::Expr(e));
                        }
                    }
                    stack.push(VarWork::Pattern(inner));
                }
            },
        }
    }
}

pub(crate) fn collect_pattern_all_vars(root: &GraphPattern) -> HashSet<String> {
    let mut out = HashSet::new();
    collect_vars_from_work(vec![VarWork::Pattern(root)], &mut out);
    out
}

#[inline]
pub(super) fn push_expr_children<'a>(e: &'a Expr, stack: &mut Vec<&'a Expr>) {
    match e {
        Expr::Not(a) => stack.push(a),
        Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Le(a, b)
        | Expr::Gt(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => {
            stack.push(a);
            stack.push(b);
        }
        Expr::FunctionCall { args, .. } => stack.extend(args),
        Expr::Variable(_) | Expr::Term(_) | Expr::Exists(_) | Expr::NotExists(_) => {}
    }
}

#[allow(dead_code)]
pub(crate) fn expr_free_vars(e: &Expr) -> HashSet<String> {
    let mut out = HashSet::new();
    collect_vars_from_work(vec![VarWork::Expr(e)], &mut out);
    out
}

#[allow(dead_code)]
pub(crate) fn expr_ast_size(e: &Expr) -> usize {
    let (mut count, mut stack) = (0usize, vec![e]);
    while let Some(cur) = stack.pop() {
        count += 1;
        push_expr_children(cur, &mut stack);
    }
    count
}

pub(crate) fn term_is_exact_same_term_eq_safe(t: &Term) -> bool {
    match t {
        Term::NamedNode(_) | Term::BlankNode(_) => true,
        Term::Literal(l) => {
            l.lang.is_none()
                && l.dir.is_none()
                && (l.datatype.is_none() || l.datatype.as_ref().is_some_and(|d| d.0 == XSD_STRING))
        }
        Term::Triple(_) => false,
    }
}

pub(crate) fn expr_is_pure_deterministic(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return false,
            Expr::FunctionCall { iri, .. }
                if !is_known_builtin(&iri.0)
                    || matches!(
                        iri.0.to_ascii_uppercase().as_str(),
                        "RAND" | "UUID" | "STRUUID" | "BNODE"
                    ) =>
            {
                return false
            }
            _ => push_expr_children(cur, &mut stack),
        }
    }
    true
}

#[allow(dead_code)]
pub(crate) fn expr_lang_case_insensitive_safe(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return false,
            Expr::FunctionCall { iri, .. }
                if matches!(
                    iri.0.to_ascii_uppercase().as_str(),
                    "LANG" | "LANGMATCHES" | "SAMETERM"
                ) =>
            {
                return false
            }
            _ => push_expr_children(cur, &mut stack),
        }
    }
    true
}

#[allow(dead_code)]
pub(crate) fn expr_group_lang_case_insensitive_safe(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return false,
            Expr::FunctionCall { iri, .. }
                if !matches!(
                    iri.0.to_ascii_uppercase().as_str(),
                    "IN" | "NOT_IN"
                        | "BOUND"
                        | "ISIRI"
                        | "ISURI"
                        | "ISBLANK"
                        | "ISLITERAL"
                        | "ISNUMERIC"
                        | "ISTRIPLE"
                        | "DATATYPE"
                        | "STR"
                ) =>
            {
                return false
            }
            _ => push_expr_children(cur, &mut stack),
        }
    }
    true
}

pub(crate) fn must_error_when_unbound(e: &Expr, target: &Variable) -> bool {
    enum Frame<'a> {
        Visit(&'a Expr),
        CombineOr,
        CombineAnd,
    }
    let (mut stack, mut vals) = (vec![Frame::Visit(e)], Vec::new());
    while let Some(fr) = stack.pop() {
        match fr {
            Frame::Visit(Expr::Variable(v)) => vals.push(v == target),
            Frame::Visit(Expr::Term(_) | Expr::Exists(_) | Expr::NotExists(_)) => vals.push(false),
            Frame::Visit(Expr::Not(a)) => stack.push(Frame::Visit(a)),
            Frame::Visit(
                Expr::Eq(a, b)
                | Expr::Ne(a, b)
                | Expr::Lt(a, b)
                | Expr::Le(a, b)
                | Expr::Gt(a, b)
                | Expr::Ge(a, b)
                | Expr::Add(a, b)
                | Expr::Sub(a, b)
                | Expr::Mul(a, b)
                | Expr::Div(a, b),
            ) => {
                stack.push(Frame::CombineOr);
                stack.push(Frame::Visit(b));
                stack.push(Frame::Visit(a));
            }
            Frame::Visit(Expr::And(a, b) | Expr::Or(a, b)) => {
                stack.push(Frame::CombineAnd);
                stack.push(Frame::Visit(b));
                stack.push(Frame::Visit(a));
            }
            Frame::Visit(Expr::FunctionCall { iri, args }) => {
                match iri.0.to_ascii_uppercase().as_str() {
                    "IN" | "NOT_IN" if !args.is_empty() => stack.push(Frame::Visit(&args[0])),
                    "SAMETERM" if args.len() == 2 => {
                        stack.push(Frame::CombineOr);
                        stack.push(Frame::Visit(&args[1]));
                        stack.push(Frame::Visit(&args[0]));
                    }
                    "STR" | "LANG" | "DATATYPE" | "ISIRI" | "ISURI" | "ISBLANK" | "ISLITERAL"
                    | "ISNUMERIC" | "ISTRIPLE" | "STRLEN" | "LCASE" | "UCASE" | "ABS" | "ROUND"
                    | "CEIL" | "FLOOR" | "ENCODE_FOR_URI"
                        if args.len() == 1 =>
                    {
                        stack.push(Frame::Visit(&args[0]));
                    }
                    _ => vals.push(false),
                }
            }
            Frame::CombineOr => {
                let r = vals.pop().unwrap_or(false);
                let l = vals.pop().unwrap_or(false);
                vals.push(l || r);
            }
            Frame::CombineAnd => {
                let r = vals.pop().unwrap_or(false);
                let l = vals.pop().unwrap_or(false);
                vals.push(l && r);
            }
        }
    }
    vals.pop().unwrap_or(false)
}

pub(crate) fn is_null_rejecting(e: &Expr, target: &Variable) -> bool {
    if expr_may_raise_static_error(e) {
        return false;
    }
    enum NullFrame<'a> {
        Visit(&'a Expr),
        CombineOr,
        CombineAnd,
    }
    let (mut stack, mut vals) = (vec![NullFrame::Visit(e)], Vec::new());
    while let Some(fr) = stack.pop() {
        match fr {
            NullFrame::Visit(Expr::And(a, b)) => {
                stack.push(NullFrame::CombineOr);
                stack.push(NullFrame::Visit(b));
                stack.push(NullFrame::Visit(a));
            }
            NullFrame::Visit(Expr::Or(a, b)) => {
                stack.push(NullFrame::CombineAnd);
                stack.push(NullFrame::Visit(b));
                stack.push(NullFrame::Visit(a));
            }
            NullFrame::Visit(other) => vals.push(must_error_when_unbound(other, target)),
            NullFrame::CombineOr => {
                let r = vals.pop().unwrap_or(false);
                let l = vals.pop().unwrap_or(false);
                vals.push(l || r);
            }
            NullFrame::CombineAnd => {
                let r = vals.pop().unwrap_or(false);
                let l = vals.pop().unwrap_or(false);
                vals.push(l && r);
            }
        }
    }
    vals.pop().unwrap_or(false)
}
