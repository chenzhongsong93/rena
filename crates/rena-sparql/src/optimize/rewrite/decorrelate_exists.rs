//! Issue `#145`: `EXISTS` / `NOT EXISTS` 严格 §18.6 半连接去关联与扁平子查询 α-重命名辅助（全迭代，`<= 600` 行）。

use super::analysis::{
    bgp_is_simple_triples_only, collect_path_expr_vars, collect_term_pat_vars,
    collect_triple_pat_vars, expr_free_vars, expr_is_pure_deterministic, guaranteed_bound_vars,
    is_property_function_iri, pattern_has_static_error,
};
use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, ReifiedTrail, TermPat};
use crate::exec::physical::expr_may_raise_static_error;
use std::collections::{HashMap, HashSet};

#[inline]
fn push_expr_children_ref<'a>(e: &'a Expr, stack: &mut Vec<&'a Expr>) {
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

pub(super) fn has_exists_iter(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        if matches!(cur, Expr::Exists(_) | Expr::NotExists(_)) {
            return true;
        }
        push_expr_children_ref(cur, &mut stack);
    }
    false
}

fn expr_contains_bound_or_exists(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::FunctionCall { iri, .. } if iri.0.eq_ignore_ascii_case("BOUND") => return true,
            _ => push_expr_children_ref(cur, &mut stack),
        }
    }
    false
}

/// 严格按 SPARQL §18.6 与 Spec Kit T2 安全条件判断子模式是否允许转 `SemiJoin` / `AntiJoin`。
pub(super) fn is_strict_18_6_semijoin_safe(sub: &GraphPattern) -> bool {
    let mut stack = vec![sub];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Bgp(pats) => {
                if !bgp_is_simple_triples_only(pats) {
                    return false;
                }
            }
            GraphPattern::Empty => {}
            GraphPattern::Join(l, r) | GraphPattern::Union(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::Graph { graph, inner } => {
                if !matches!(
                    graph,
                    GraphName::Default | GraphName::DefaultSource(_) | GraphName::Named(_)
                ) {
                    return false;
                }
                stack.push(inner);
            }
            GraphPattern::Filter { expr, inner } => {
                if expr_contains_bound_or_exists(expr)
                    || expr_may_raise_static_error(expr)
                    || !expr_is_pure_deterministic(expr)
                    || !super::analysis::expr_lang_case_insensitive_safe(expr)
                {
                    return false;
                }
                let fv = expr_free_vars(expr);
                if !fv.is_subset(&guaranteed_bound_vars(inner)) {
                    return false;
                }
                stack.push(inner);
            }
            _ => return false,
        }
    }
    true
}

pub(super) fn try_exists_to_semijoin(
    expr: Expr,
    inner: GraphPattern,
    active_graph: &GraphName,
    in_service: bool,
    changed: &mut bool,
) -> GraphPattern {
    if in_service
        || matches!(
            active_graph,
            GraphName::Variable(_) | GraphName::Enumerate { .. }
        )
        || pattern_has_static_error(&inner)
    {
        return GraphPattern::Filter {
            expr,
            inner: Box::new(inner),
        };
    }
    match expr {
        Expr::Exists(sub)
            if is_strict_18_6_semijoin_safe(&sub) && !pattern_has_static_error(&sub) =>
        {
            *changed = true;
            GraphPattern::SemiJoin {
                left: Box::new(inner),
                right: sub,
            }
        }
        Expr::NotExists(sub)
            if is_strict_18_6_semijoin_safe(&sub) && !pattern_has_static_error(&sub) =>
        {
            *changed = true;
            GraphPattern::AntiJoin {
                left: Box::new(inner),
                right: sub,
            }
        }
        other => GraphPattern::Filter {
            expr: other,
            inner: Box::new(inner),
        },
    }
}

/// 迭代检验子查询体是否安全可展开，并收集其中出现过的全部变量名。
pub(super) fn inspect_flat_subquery_body(root: &GraphPattern) -> Option<HashSet<String>> {
    let mut vars = HashSet::new();
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Bgp(pats) => {
                if pats
                    .iter()
                    .any(|tp| matches!(&tp.p, PredicatePat::Iri(i) if is_property_function_iri(i)))
                {
                    return None;
                }
                for tp in pats {
                    collect_triple_pat_vars(tp, &mut vars);
                }
            }
            GraphPattern::Path {
                subject,
                path,
                object,
            } => {
                collect_term_pat_vars(subject, &mut vars);
                collect_path_expr_vars(path, &mut vars);
                collect_term_pat_vars(object, &mut vars);
            }
            GraphPattern::Values { vars: vs, .. } => {
                for v in vs {
                    vars.insert(v.0.clone());
                }
            }
            GraphPattern::Empty => {}
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                if let Some(e) = expr {
                    if has_exists_iter(e) {
                        return None;
                    }
                    vars.extend(expr_free_vars(e));
                }
                stack.push(left);
                stack.push(right);
            }
            GraphPattern::Filter { expr, inner } => {
                if has_exists_iter(expr) {
                    return None;
                }
                vars.extend(expr_free_vars(expr));
                stack.push(inner);
            }
            GraphPattern::Extend { inner, var, expr } => {
                if has_exists_iter(expr) {
                    return None;
                }
                vars.insert(var.0.clone());
                vars.extend(expr_free_vars(expr));
                stack.push(inner);
            }
            GraphPattern::Graph { graph, inner } => {
                if !matches!(
                    graph,
                    GraphName::Default | GraphName::DefaultSource(_) | GraphName::Named(_)
                ) {
                    return None;
                }
                stack.push(inner);
            }
            GraphPattern::Minus(..)
            | GraphPattern::Service { .. }
            | GraphPattern::Project { .. }
            | GraphPattern::Distinct(_)
            | GraphPattern::Reduced(_)
            | GraphPattern::OrderBy { .. }
            | GraphPattern::Slice { .. }
            | GraphPattern::Group { .. }
            | GraphPattern::Subquery { .. } => return None,
        }
    }
    Some(vars)
}

fn rename_term_pat_iter(tp: &mut TermPat, map: &HashMap<String, String>) {
    let mut stack = vec![tp];
    while let Some(cur) = stack.pop() {
        match cur {
            TermPat::Var(v) => {
                if let Some(nv) = map.get(v.as_str()) {
                    *v = nv.clone();
                }
            }
            TermPat::TripleTerm(tt) => {
                stack.push(&mut tt.s);
                stack.push(&mut tt.p);
                stack.push(&mut tt.o);
            }
            TermPat::Reified(rf) => {
                stack.push(&mut rf.s);
                stack.push(&mut rf.p);
                stack.push(&mut rf.o);
                for tr in &mut rf.trail {
                    match tr {
                        ReifiedTrail::Reifier(r) => stack.push(r),
                        ReifiedTrail::Block(pats) => {
                            for bp in pats {
                                stack.push(&mut bp.s);
                                rename_predicate_pat(&mut bp.p, map);
                                stack.push(&mut bp.o);
                            }
                        }
                    }
                }
            }
            TermPat::Iri(_) | TermPat::Literal(..) | TermPat::BlankNode(_) => {}
        }
    }
}

fn rename_path_expr_iter(pe: &mut PathExpr, map: &HashMap<String, String>) {
    let mut stack = vec![pe];
    while let Some(cur) = stack.pop() {
        match cur {
            PathExpr::Iri(s) => {
                if let Some(name) = s.strip_prefix('?') {
                    if let Some(nv) = map.get(name) {
                        *s = format!("?{nv}");
                    }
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

fn rename_predicate_pat(pred: &mut PredicatePat, map: &HashMap<String, String>) {
    match pred {
        PredicatePat::Iri(iri) => {
            if let Some(name) = iri.strip_prefix('?') {
                if let Some(nv) = map.get(name) {
                    *iri = format!("?{nv}");
                }
            }
        }
        PredicatePat::Path(pe) => rename_path_expr_iter(pe, map),
    }
}

fn rename_triple_pat(tp: &mut TriplePattern, map: &HashMap<String, String>) {
    rename_term_pat_iter(&mut tp.s, map);
    rename_term_pat_iter(&mut tp.o, map);
    rename_predicate_pat(&mut tp.p, map);
}

fn rename_expr_iter(expr: &mut Expr, map: &HashMap<String, String>) {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Variable(v) => {
                if let Some(nv) = map.get(&v.0) {
                    v.0 = nv.clone();
                }
            }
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
            Expr::FunctionCall { args, .. } => {
                for a in args {
                    stack.push(a);
                }
            }
            Expr::Term(_) | Expr::Exists(_) | Expr::NotExists(_) => {}
        }
    }
}

pub(super) fn alpha_rename_flat_body(
    mut root: GraphPattern,
    map: &HashMap<String, String>,
) -> GraphPattern {
    if map.is_empty() {
        return root;
    }
    let mut stack = vec![&mut root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Bgp(pats) => {
                for tp in pats {
                    rename_triple_pat(tp, map);
                }
            }
            GraphPattern::Path {
                subject,
                path,
                object,
            } => {
                rename_term_pat_iter(subject, map);
                rename_path_expr_iter(path, map);
                rename_term_pat_iter(object, map);
            }
            GraphPattern::Values { vars, .. } => {
                for v in vars {
                    if let Some(nv) = map.get(&v.0) {
                        v.0 = nv.clone();
                    }
                }
            }
            GraphPattern::Filter { expr, inner } => {
                rename_expr_iter(expr, map);
                stack.push(inner);
            }
            GraphPattern::Extend { inner, var, expr } => {
                if let Some(nv) = map.get(&var.0) {
                    var.0 = nv.clone();
                }
                rename_expr_iter(expr, map);
                stack.push(inner);
            }
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(l);
                stack.push(r);
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                if let Some(e) = expr {
                    rename_expr_iter(e, map);
                }
                stack.push(left);
                stack.push(right);
            }
            GraphPattern::Graph { inner, .. } => stack.push(inner),
            GraphPattern::Empty => {}
            _ => {}
        }
    }
    root
}

pub(super) fn try_unnest_flat_subquery(
    algebra: GraphPattern,
    projection: Vec<Variable>,
    under_proj: bool,
    sq_counter: &mut usize,
    used_vars: &mut HashSet<String>,
    changed: &mut bool,
) -> GraphPattern {
    let outer_star = projection.iter().any(|v| v.0 == "*");
    let (body, inner_proj) = match algebra {
        GraphPattern::Project {
            inner,
            projection: ip,
        } => (*inner, Some(ip)),
        other => (other, None),
    };
    let eff_proj: Option<HashSet<String>> = match (outer_star, &inner_proj) {
        (true, None) => None,
        (true, Some(ip)) if ip.iter().any(|v| v.0 == "*") => None,
        (true, Some(ip)) => Some(ip.iter().map(|v| v.0.clone()).collect()),
        (false, None) => Some(projection.iter().map(|v| v.0.clone()).collect()),
        (false, Some(ip)) if ip.iter().any(|v| v.0 == "*") => {
            Some(projection.iter().map(|v| v.0.clone()).collect())
        }
        (false, Some(ip)) => {
            let iset: HashSet<String> = ip.iter().map(|v| v.0.clone()).collect();
            Some(
                projection
                    .iter()
                    .map(|v| v.0.clone())
                    .filter(|v| iset.contains(v))
                    .collect(),
            )
        }
    };

    let Some(body_vars) = inspect_flat_subquery_body(&body) else {
        let restored = match inner_proj {
            Some(ip) => GraphPattern::Project {
                inner: Box::new(body),
                projection: ip,
            },
            None => body,
        };
        return GraphPattern::Subquery {
            algebra: Box::new(restored),
            projection,
        };
    };

    let mut non_proj: Vec<String> = match &eff_proj {
        None => Vec::new(),
        Some(pset) => body_vars
            .iter()
            .filter(|v| !pset.contains(*v))
            .cloned()
            .collect(),
    };
    non_proj.sort();

    if !non_proj.is_empty() && !under_proj {
        let restored = match inner_proj {
            Some(ip) => GraphPattern::Project {
                inner: Box::new(body),
                projection: ip,
            },
            None => body,
        };
        return GraphPattern::Subquery {
            algebra: Box::new(restored),
            projection,
        };
    }

    let mut rename_map = HashMap::new();
    for v in non_proj {
        let fresh = loop {
            let cand = format!("__rena_sq_{}", *sq_counter);
            *sq_counter += 1;
            if !body_vars.contains(&cand) && !used_vars.contains(&cand) {
                used_vars.insert(cand.clone());
                break cand;
            }
        };
        rename_map.insert(v, fresh);
    }

    *changed = true;
    alpha_rename_flat_body(body, &rename_map)
}
