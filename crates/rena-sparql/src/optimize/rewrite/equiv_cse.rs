//! Issue `#145`: `sameTerm` / 精确安全 `=` 双轨等值闭包、代数恒等化简、单图去重与安全作用域 CSE（全迭代，`<= 600` 行）。

use super::analysis::{
    bgp_is_simple_triples_only, expr_free_vars, expr_is_pure_deterministic,
    pattern_has_static_error,
};
use super::equiv_cse_passes::{derive_equivalence_filters, try_apply_cse};
use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::TermPat;
use crate::exec::physical::{ebv, expr_may_raise_static_error};
use std::collections::HashMap;

pub(crate) fn run(
    root: GraphPattern,
    root_graph: &GraphName,
    cse_counter: &mut usize,
    mut budget: usize,
) -> (GraphPattern, bool) {
    enum Work {
        Down(GraphPattern, GraphName, bool),
        LinearSeg(Vec<SegStep>, bool),
        Join,
        Union,
        Minus,
        SemiJoin(bool),
        LeftJoin(Option<Expr>),
        Graph(GraphName),
        Project(Vec<Variable>),
        Distinct,
        Reduced,
        OrderBy(Vec<(Expr, bool)>),
        Slice(usize, Option<usize>),
        Group(Vec<Variable>, Vec<(Variable, AggExpr)>),
        Subquery(Vec<Variable>),
        Service(bool, TermPat),
    }

    let (mut stack, mut vals) = (
        vec![Work::Down(root, root_graph.clone(), false)],
        Vec::new(),
    );
    let mut changed = false;

    while let Some(w) = stack.pop() {
        match w {
            Work::Down(mut node, g, cse_safe) => {
                let mut seg: Vec<SegStep> = Vec::new();
                node = loop {
                    match node {
                        GraphPattern::Filter { expr, inner } => {
                            seg.push(SegStep::Filter(expr));
                            node = *inner;
                        }
                        GraphPattern::Extend { inner, var, expr } => {
                            seg.push(SegStep::Extend(var, expr));
                            node = *inner;
                        }
                        other => break other,
                    }
                };
                if !seg.is_empty() {
                    seg.reverse(); // 底 -> 顶（index 0 最贴近 base）
                    stack.push(Work::LinearSeg(seg, cse_safe));
                }
                match node {
                    GraphPattern::Bgp(mut pats) => {
                        if matches!(g, GraphName::Named(_) | GraphName::DefaultSource(_)) {
                            dedup_single_graph_bgp(&mut pats, &mut changed);
                        }
                        if pats.is_empty() {
                            changed = true;
                            vals.push(GraphPattern::Empty);
                        } else {
                            vals.push(GraphPattern::Bgp(pats));
                        }
                    }
                    GraphPattern::Join(l, r) => {
                        stack.push(Work::Join);
                        stack.push(Work::Down(*r, g.clone(), false));
                        stack.push(Work::Down(*l, g, false));
                    }
                    GraphPattern::Union(l, r) => {
                        stack.push(Work::Union);
                        stack.push(Work::Down(*r, g.clone(), false));
                        stack.push(Work::Down(*l, g, false));
                    }
                    GraphPattern::Minus(l, r) => {
                        stack.push(Work::Minus);
                        stack.push(Work::Down(*r, g.clone(), false));
                        stack.push(Work::Down(*l, g, false));
                    }
                    GraphPattern::SemiJoin { left, right } => {
                        stack.push(Work::SemiJoin(false));
                        stack.push(Work::Down(*right, g.clone(), false));
                        stack.push(Work::Down(*left, g, false));
                    }
                    GraphPattern::AntiJoin { left, right } => {
                        stack.push(Work::SemiJoin(true));
                        stack.push(Work::Down(*right, g.clone(), false));
                        stack.push(Work::Down(*left, g, false));
                    }
                    GraphPattern::LeftJoin { left, right, expr } => {
                        stack.push(Work::LeftJoin(expr));
                        stack.push(Work::Down(*right, g.clone(), false));
                        stack.push(Work::Down(*left, g, false));
                    }
                    GraphPattern::Graph { graph, inner } => {
                        let next_g = graph.clone();
                        stack.push(Work::Graph(graph));
                        stack.push(Work::Down(*inner, next_g, false));
                    }
                    GraphPattern::Project { inner, projection } => {
                        let allow = !projection.iter().any(|v| v.0 == "*");
                        stack.push(Work::Project(projection));
                        stack.push(Work::Down(*inner, g, allow));
                    }
                    GraphPattern::Distinct(i) => {
                        stack.push(Work::Distinct);
                        stack.push(Work::Down(*i, g, false));
                    }
                    GraphPattern::Reduced(i) => {
                        stack.push(Work::Reduced);
                        stack.push(Work::Down(*i, g, false));
                    }
                    GraphPattern::OrderBy { inner, conditions } => {
                        stack.push(Work::OrderBy(conditions));
                        stack.push(Work::Down(*inner, g, false));
                    }
                    GraphPattern::Slice {
                        inner,
                        start,
                        length,
                    } => {
                        stack.push(Work::Slice(start, length));
                        stack.push(Work::Down(*inner, g, false));
                    }
                    GraphPattern::Group {
                        inner,
                        group_vars,
                        aggregations,
                    } => {
                        stack.push(Work::Group(group_vars, aggregations));
                        stack.push(Work::Down(*inner, g, false));
                    }
                    GraphPattern::Subquery {
                        algebra,
                        projection,
                    } => {
                        stack.push(Work::Subquery(projection));
                        stack.push(Work::Down(*algebra, g, false));
                    }
                    GraphPattern::Service {
                        silent,
                        endpoint,
                        inner,
                    } => {
                        stack.push(Work::Service(silent, endpoint));
                        stack.push(Work::Down(*inner, g, false));
                    }
                    leaf @ (GraphPattern::Path { .. }
                    | GraphPattern::Values { .. }
                    | GraphPattern::Empty) => vals.push(leaf),
                    GraphPattern::Filter { .. } | GraphPattern::Extend { .. } => {
                        unreachable!("unwound into LinearSeg")
                    }
                }
            }
            Work::LinearSeg(steps, cse_safe) => {
                let base = vals.pop().expect("seg base");
                vals.push(process_linear_segment(
                    base,
                    steps,
                    cse_safe,
                    cse_counter,
                    &mut budget,
                    &mut changed,
                ));
            }
            Work::Join => {
                let (r, l) = (vals.pop().expect("jr"), vals.pop().expect("jl"));
                vals.push(simplify_join(l, r, &mut changed));
            }
            Work::Union => {
                let (r, l) = (vals.pop().expect("ur"), vals.pop().expect("ul"));
                vals.push(match (l, r) {
                    (GraphPattern::Values { rows, .. }, other)
                    | (other, GraphPattern::Values { rows, .. })
                        if rows.is_empty() =>
                    {
                        changed = true;
                        other
                    }
                    (l, r) => GraphPattern::Union(Box::new(l), Box::new(r)),
                });
            }
            Work::Minus => {
                let (r, l) = (vals.pop().expect("mr"), vals.pop().expect("ml"));
                vals.push(GraphPattern::Minus(Box::new(l), Box::new(r)));
            }
            Work::SemiJoin(anti) => {
                let (r, l) = (vals.pop().expect("sjr"), vals.pop().expect("sjl"));
                vals.push(simplify_semi_join(l, r, anti, &mut changed));
            }
            Work::LeftJoin(expr) => {
                let (r, l) = (vals.pop().expect("ljr"), vals.pop().expect("ljl"));
                vals.push(simplify_left_join(l, r, expr, &mut changed));
            }
            Work::Graph(g) => {
                let i = vals.pop().expect("gi");
                vals.push(GraphPattern::Graph {
                    graph: g,
                    inner: Box::new(i),
                });
            }
            Work::Project(p) => {
                let i = vals.pop().expect("pi");
                vals.push(GraphPattern::Project {
                    inner: Box::new(i),
                    projection: p,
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
                let i = vals.pop().expect("gi");
                vals.push(GraphPattern::Group {
                    inner: Box::new(i),
                    group_vars,
                    aggregations,
                });
            }
            Work::Subquery(projection) => {
                let a = vals.pop().expect("sqa");
                vals.push(GraphPattern::Subquery {
                    algebra: Box::new(a),
                    projection,
                });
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
    (vals.pop().expect("equiv_cse root"), changed)
}

#[inline]
fn dedup_single_graph_bgp(pats: &mut Vec<TriplePattern>, changed: &mut bool) {
    let mut kept = Vec::with_capacity(pats.len());
    for tp in pats.drain(..) {
        let simple = bgp_is_simple_triples_only(std::slice::from_ref(&tp));
        if simple
            && kept.iter().any(|x: &TriplePattern| {
                x == &tp && bgp_is_simple_triples_only(std::slice::from_ref(x))
            })
        {
            *changed = true;
            continue;
        }
        kept.push(tp);
    }
    *pats = kept;
}

fn simplify_join(l: GraphPattern, r: GraphPattern, changed: &mut bool) -> GraphPattern {
    match (l, r) {
        (GraphPattern::Empty, other) | (other, GraphPattern::Empty) => {
            *changed = true;
            other
        }
        (GraphPattern::Values { vars, rows }, other)
            if rows.is_empty() && !pattern_has_static_error(&other) =>
        {
            *changed = true;
            GraphPattern::Values { vars, rows }
        }
        (other, GraphPattern::Values { vars, rows })
            if rows.is_empty() && !pattern_has_static_error(&other) =>
        {
            *changed = true;
            GraphPattern::Values { vars, rows }
        }
        (GraphPattern::Bgp(mut a), GraphPattern::Bgp(b))
            if a.len() + b.len() <= 256
                && bgp_is_simple_triples_only(&a)
                && bgp_is_simple_triples_only(&b)
                && !bgp_has_bnode(&a)
                && !bgp_has_bnode(&b) =>
        {
            a.extend(b);
            *changed = true;
            GraphPattern::Bgp(a)
        }
        (l, r) => GraphPattern::Join(Box::new(l), Box::new(r)),
    }
}

fn term_pat_has_bnode_iter(tp: &TermPat) -> bool {
    let mut stack = vec![tp];
    while let Some(cur) = stack.pop() {
        match cur {
            TermPat::BlankNode(_) => return true,
            TermPat::TripleTerm(tt) => {
                stack.push(&tt.s);
                stack.push(&tt.p);
                stack.push(&tt.o);
            }
            TermPat::Reified(rf) => {
                stack.push(&rf.s);
                stack.push(&rf.p);
                stack.push(&rf.o);
                for tr in &rf.trail {
                    match tr {
                        crate::ast::ReifiedTrail::Reifier(r) => stack.push(r),
                        crate::ast::ReifiedTrail::Block(pats) => {
                            for bp in pats {
                                stack.push(&bp.s);
                                stack.push(&bp.o);
                            }
                        }
                    }
                }
            }
            TermPat::Var(_) | TermPat::Iri(_) | TermPat::Literal(..) => {}
        }
    }
    false
}

fn bgp_has_bnode(pats: &[TriplePattern]) -> bool {
    pats.iter()
        .any(|tp| term_pat_has_bnode_iter(&tp.s) || term_pat_has_bnode_iter(&tp.o))
}

fn simplify_left_join(
    l: GraphPattern,
    r: GraphPattern,
    expr: Option<Expr>,
    changed: &mut bool,
) -> GraphPattern {
    match (l, r) {
        (l, GraphPattern::Empty) if expr.is_none() => {
            *changed = true;
            l
        }
        (l, GraphPattern::Values { rows, .. })
            if rows.is_empty()
                && expr
                    .as_ref()
                    .is_none_or(|e| !expr_may_raise_static_error(e)) =>
        {
            *changed = true;
            l
        }
        (GraphPattern::Values { vars, rows }, r)
            if rows.is_empty()
                && !pattern_has_static_error(&r)
                && expr
                    .as_ref()
                    .is_none_or(|e| !expr_may_raise_static_error(e)) =>
        {
            *changed = true;
            GraphPattern::Values { vars, rows }
        }
        (l, r) => GraphPattern::LeftJoin {
            left: Box::new(l),
            right: Box::new(r),
            expr,
        },
    }
}

fn simplify_semi_join(
    l: GraphPattern,
    r: GraphPattern,
    anti: bool,
    changed: &mut bool,
) -> GraphPattern {
    match (l, r) {
        (l, GraphPattern::Empty) if !anti => {
            *changed = true;
            l
        }
        (l, GraphPattern::Empty) if anti && !pattern_has_static_error(&l) => {
            *changed = true;
            GraphPattern::Values {
                vars: vec![],
                rows: vec![],
            }
        }
        (l, GraphPattern::Values { vars, rows })
            if !anti && rows.is_empty() && !pattern_has_static_error(&l) =>
        {
            *changed = true;
            GraphPattern::Values { vars, rows }
        }
        (l, GraphPattern::Values { rows, .. }) if anti && rows.is_empty() => {
            *changed = true;
            l
        }
        (GraphPattern::Values { vars, rows }, r)
            if rows.is_empty() && !pattern_has_static_error(&r) =>
        {
            *changed = true;
            GraphPattern::Values { vars, rows }
        }
        (l, r) => {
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
    }
}

pub(super) enum SegStep {
    Filter(Expr),
    Extend(Variable, Expr),
}

fn process_linear_segment(
    base: GraphPattern,
    steps_raw: Vec<SegStep>,
    cse_safe: bool,
    cse_counter: &mut usize,
    budget: &mut usize,
    changed: &mut bool,
) -> GraphPattern {
    let mut steps: Vec<SegStep> = Vec::with_capacity(steps_raw.len());
    let mut seen_det_filters: HashMap<String, std::collections::HashSet<String>> = HashMap::new();

    for st in steps_raw {
        match st {
            SegStep::Filter(expr) => {
                if !matches!(base, GraphPattern::Service { .. }) || !steps.is_empty() {
                    if let Expr::Term(t) = &expr {
                        if ebv(t).ok() == Some(true) {
                            *changed = true;
                            continue;
                        }
                    }
                }
                if expr_is_pure_deterministic(&expr) {
                    let key = format!("{expr:?}");
                    if seen_det_filters.contains_key(&key) {
                        *changed = true;
                        continue;
                    }
                    seen_det_filters.insert(key, expr_free_vars(&expr));
                }
                steps.push(SegStep::Filter(expr));
            }
            SegStep::Extend(v, e) => {
                seen_det_filters.retain(|_, fvs| !fvs.contains(&v.0));
                steps.push(SegStep::Extend(v, e));
            }
        }
    }

    let mut derived = Vec::new();
    derive_equivalence_filters(&base, &steps, &mut derived, budget, changed);

    let mut all_steps = Vec::with_capacity(derived.len() + steps.len());
    for df in derived {
        all_steps.push(SegStep::Filter(df));
    }
    all_steps.extend(steps);

    if cse_safe && *budget >= 2 {
        try_apply_cse(&base, &mut all_steps, cse_counter, budget, changed);
    }

    let mut acc = base;
    for st in all_steps {
        acc = match st {
            SegStep::Filter(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(acc),
            },
            SegStep::Extend(var, expr) => GraphPattern::Extend {
                inner: Box::new(acc),
                var,
                expr,
            },
        };
    }
    acc
}
