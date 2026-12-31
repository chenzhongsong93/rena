//! Issue `#146`：CBO 基数与选择率估算引擎（MCV + `0xB..=0xE` 直方图 + 无上拉安全连接）。

use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::exec::physical::{canonical_term_for_key, term_same_term, term_value_eq};
use crate::exec::range_pushdown::{compile_constraints, extract_conjunctive_constraints};
use crate::optimize::cbo::join_card::{
    apply_pair_count_cap, compute_multi_key_join_card, merge_domain, merge_join_metadata,
    POINT_DOMAIN_THRESHOLD, ROLE_BOTH, ROLE_OBJ, ROLE_SUBJ,
};
use crate::optimize::cbo::CboContext;
use crate::optimize::estimate::{heuristic, BindingContext, Estimate, StatisticsProvider};
use rena_rdf::dict::{
    term_id_top_nibble, INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE,
    INLINE_TAG_INTEGER,
};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::{InlineRangeHistogram, ObjectMcvEntry, PredObjectTagMask};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct CboEstimate {
    pub cardinality: f64,
    pub multiplicities: Vec<(Variable, f64)>,
    pub var_domains: Vec<(Variable, f64)>,
    pub var_predicates: Vec<(Variable, NamedNode)>,
    pub var_pred_roles: Vec<u8>,
    pub consumed_pairs: Vec<(NamedNode, NamedNode)>,
    pub has_real_stats: bool,
    pub range_vars_used: HashSet<Variable>,
}

impl CboEstimate {
    pub fn from_heuristic(e: Estimate, has_real_stats: bool) -> Self {
        Self {
            cardinality: e.cardinality,
            multiplicities: e.multiplicities,
            var_domains: Vec::new(),
            var_predicates: e.var_predicates,
            var_pred_roles: Vec::new(),
            consumed_pairs: e.consumed_pairs,
            has_real_stats,
            range_vars_used: HashSet::new(),
        }
    }
}

fn graph_opt(graph: &GraphName) -> Option<&NamedNode> {
    match graph {
        GraphName::Named(g) | GraphName::DefaultSource(g) => Some(g),
        _ => None,
    }
}

pub(crate) fn resolve_pred_counts(
    stats: &dyn StatisticsProvider,
    p: &NamedNode,
    graph: &GraphName,
) -> Option<(u64, u64, u64, Option<NamedNode>)> {
    if let Some(g) = graph_opt(graph) {
        if let Some(total) = stats.predicate_total_in(p, g) {
            return Some((
                total,
                stats
                    .predicate_distinct_subject_in(p, g)
                    .unwrap_or(1)
                    .max(1),
                stats.predicate_distinct_object_in(p, g).unwrap_or(1).max(1),
                Some(g.clone()),
            ));
        }
    }
    let total = stats.predicate_total(p)?;
    Some((
        total,
        stats.predicate_distinct_subject(p).unwrap_or(1).max(1),
        stats.predicate_distinct_object(p).unwrap_or(1).max(1),
        None,
    ))
}

fn term_pat_to_const_term(tp: &TermPat) -> Option<Term> {
    match tp {
        TermPat::Iri(s) => Some(Term::NamedNode(NamedNode::new(s.clone()))),
        TermPat::Literal(lex, dt, lang, dir) => Some(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::BlankNode(b) => Some(Term::BlankNode(b.clone())),
        _ => None,
    }
}

/// 未入 MCV 剩余桶均摊单值基数（以 `count.saturating_sub(error)` 防止 `Space-Saving` `error > 0` 下溢归零）。
#[inline]
pub(crate) fn mcv_residual_per_distinct(mcv: &[ObjectMcvEntry], total: u64, do_: u64) -> f64 {
    let mcv_sum: u64 = mcv
        .iter()
        .map(|e| e.count.saturating_sub(e.error))
        .fold(0u64, u64::saturating_add);
    let mcv_distinct = mcv.len() as u64;
    if total > mcv_sum && do_ > mcv_distinct {
        (total.saturating_sub(mcv_sum) as f64) / (do_.saturating_sub(mcv_distinct).max(1) as f64)
    } else if do_ > mcv_distinct {
        (total as f64 / do_.max(1) as f64).min(1.0)
    } else {
        0.5
    }
}

pub(crate) fn estimate_mcv_same_term(
    mcv: &[ObjectMcvEntry],
    target: &Term,
    total: u64,
    do_: u64,
) -> f64 {
    let canon = canonical_term_for_key(target);
    let residual = mcv_residual_per_distinct(mcv, total, do_);
    if let Some(entry) = mcv.iter().find(|e| term_same_term(&e.term, &canon)) {
        if entry.error == 0 {
            return (entry.count as f64).max(0.5);
        }
        let lower = entry.count.saturating_sub(entry.error) as f64;
        return lower.max(residual).min(entry.count as f64).max(0.5);
    }
    residual.max(0.5)
}

pub(crate) fn estimate_mcv_value_eq(
    mcv: &[ObjectMcvEntry],
    targets: &[&Term],
    total: u64,
    do_: u64,
) -> f64 {
    if total == 0 || targets.is_empty() {
        return 0.0;
    }
    let residual = mcv_residual_per_distinct(mcv, total, do_);
    let mcv_complete = (do_ as usize) <= mcv.len() && mcv.iter().all(|e| e.error == 0);
    let mut matched_idx = vec![false; mcv.len()];
    let mut extra_misses = 0usize;

    for target in targets {
        if !term_value_eq(target, target) {
            continue;
        }
        let mut hit_any = false;
        for (idx, entry) in mcv.iter().enumerate() {
            if term_value_eq(&entry.term, target) {
                matched_idx[idx] = true;
                hit_any = true;
            }
        }
        if !hit_any && !mcv_complete {
            extra_misses += 1;
        }
    }

    let mut sum = 0.0f64;
    for (idx, hit) in matched_idx.into_iter().enumerate() {
        if hit {
            let e = &mcv[idx];
            let est = if e.error == 0 {
                e.count as f64
            } else {
                (e.count.saturating_sub(e.error) as f64)
                    .max(residual)
                    .min(e.count as f64)
            };
            sum += est;
        }
    }
    sum += (extra_misses as f64) * residual;
    (sum / total as f64).clamp(0.0, 1.0)
}

pub(crate) fn estimate_inline_range_selectivity(
    expr: &Expr,
    target_var: &str,
    hists: &[InlineRangeHistogram],
    pred_total: u64,
) -> Option<(f64, Option<Expr>)> {
    let (constraints, residual) = extract_conjunctive_constraints(expr, target_var);
    if constraints.is_empty() || hists.is_empty() || pred_total == 0 {
        return None;
    }
    estimate_compiled_range_selectivity(&constraints, hists, pred_total).map(|sel| (sel, residual))
}

/// `#151` / `#146`: 直接基于已编译标量约束与 `0xB..=0xE` 内联直方图估算范围选择率（供 `IndexRangeScan` 物理节点复用）。
pub(crate) fn estimate_compiled_range_selectivity(
    constraints: &[crate::exec::range_pushdown::ScalarRangeConstraint],
    hists: &[InlineRangeHistogram],
    pred_total: u64,
) -> Option<f64> {
    if constraints.is_empty() || hists.is_empty() || pred_total == 0 {
        return None;
    }
    let mut tags = PredObjectTagMask::default();
    for h in hists {
        match h.tag {
            INLINE_TAG_INTEGER => tags.has_int = true,
            INLINE_TAG_DECIMAL => tags.has_dec = true,
            INLINE_TAG_DOUBLE => tags.has_dbl = true,
            INLINE_TAG_DATETIME => tags.has_dt = true,
            _ => {}
        }
    }
    if tags.is_empty() {
        return None;
    }
    let compiled = compile_constraints(constraints, tags);
    let mut matched = 0.0f64;
    let mut covered = 0.0f64;
    for h in hists {
        covered += h.count as f64;
        let mut fam_frac = 0.0f64;
        for &(lo, hi) in &compiled.outer {
            if term_id_top_nibble(lo) == h.tag {
                fam_frac += h.estimate_range_fraction(lo, hi);
            }
        }
        matched += fam_frac.clamp(0.0, 1.0) * (h.count as f64);
    }
    if covered <= 0.0 {
        return None;
    }
    let total_f = pred_total as f64;
    let sel = if covered >= total_f {
        (matched / covered).clamp(0.0, 1.0)
    } else {
        let non_inline = (total_f - covered).max(0.0);
        ((matched + non_inline * 0.25) / total_f).clamp(0.0, 1.0)
    };
    Some(sel)
}

pub fn estimate_triple_pattern(
    pat: &TriplePattern,
    bound: &BindingContext,
    ctx: &CboContext<'_>,
) -> CboEstimate {
    if let Some(stats) = ctx.stats {
        if let PredicatePat::Iri(iri) = &pat.p {
            let p_node = NamedNode::new(iri.clone());
            if !crate::optimize::rewrite::analysis::is_property_function_iri(iri) {
                if let Some((total, ds, do_, bucket_g)) =
                    resolve_pred_counts(stats, &p_node, ctx.graph)
                {
                    let s_bound = match &pat.s {
                        TermPat::Var(v) => bound.bound_vars.contains(&Variable(v.clone())),
                        _ => true,
                    };
                    let o_const = term_pat_to_const_term(&pat.o);
                    let o_bound = o_const.is_some()
                        || matches!(&pat.o, TermPat::Var(v) if bound.bound_vars.contains(&Variable(v.clone())));

                    let card = if let Some(ref o_term) = o_const {
                        let base = if let Some(mcv) =
                            stats.predicate_object_mcv_in(&p_node, bucket_g.as_ref())
                        {
                            estimate_mcv_same_term(mcv, o_term, total, do_)
                        } else {
                            (total as f64 / do_ as f64).max(0.5)
                        };
                        if s_bound {
                            (base / ds as f64).max(0.5)
                        } else {
                            base
                        }
                    } else {
                        match (s_bound, o_bound) {
                            (false, false) => (total as f64).max(0.5),
                            (false, true) => (total as f64 / do_ as f64).max(0.5),
                            (true, false) => (total as f64 / ds as f64).max(0.5),
                            (true, true) => (total as f64 / (ds as f64 * do_ as f64)).max(0.5),
                        }
                    };
                    let mut mult = Vec::new();
                    let mut doms: Vec<(Variable, f64)> = Vec::new();
                    let push_dom = |list: &mut Vec<(Variable, f64)>, var: Variable, val: f64| {
                        if let Some(ex) = list.iter_mut().find(|(ev, _)| *ev == var) {
                            ex.1 = merge_domain(ex.1, val);
                        } else {
                            list.push((var, val));
                        }
                    };
                    if let TermPat::Var(v) = &pat.s {
                        let dv = if s_bound { card } else { (ds as f64).min(card) }.max(1.0);
                        let dom = if s_bound || card <= POINT_DOMAIN_THRESHOLD {
                            dv
                        } else {
                            (ds as f64).max(1.0)
                        };
                        mult.push((Variable(v.clone()), dv));
                        push_dom(&mut doms, Variable(v.clone()), dom);
                    }
                    if let TermPat::Var(v) = &pat.o {
                        let dv = if o_bound {
                            card
                        } else {
                            (do_ as f64).min(card)
                        }
                        .max(1.0);
                        let dom = if o_bound || card <= POINT_DOMAIN_THRESHOLD {
                            dv
                        } else {
                            (do_ as f64).max(1.0)
                        };
                        mult.push((Variable(v.clone()), dv));
                        push_dom(&mut doms, Variable(v.clone()), dom);
                    }
                    let mut vps: Vec<(Variable, NamedNode)> = Vec::new();
                    let mut roles: Vec<u8> = Vec::new();
                    if let TermPat::Var(v) = &pat.s {
                        vps.push((Variable(v.clone()), p_node.clone()));
                        roles.push(ROLE_SUBJ);
                    }
                    if let TermPat::Var(v) = &pat.o {
                        let ov = Variable(v.clone());
                        if let Some(pos) = vps.iter().position(|(ev, _)| *ev == ov) {
                            roles[pos] |= ROLE_OBJ;
                            if roles[pos] == ROLE_BOTH {
                                // 保持自环单条目 ROLE_BOTH，避免重复谓语对占位
                            }
                        } else {
                            vps.push((ov, p_node));
                            roles.push(ROLE_OBJ);
                        }
                    }
                    return CboEstimate {
                        cardinality: card,
                        multiplicities: mult,
                        var_domains: doms,
                        var_predicates: vps,
                        var_pred_roles: roles,
                        consumed_pairs: Vec::new(),
                        has_real_stats: true,
                        range_vars_used: HashSet::new(),
                    };
                }
            }
        }
    }
    let h = if let Some(est) = ctx.est {
        est.estimate_pattern(pat, bound, ctx.graph)
    } else {
        heuristic::estimate_in(pat, bound, ctx.graph, ctx.stats)
    };
    CboEstimate::from_heuristic(h, ctx.stats.is_some())
}

pub fn estimate_opaque_pattern(pat: &GraphPattern, ctx: &CboContext<'_>) -> CboEstimate {
    let card = match pat {
        GraphPattern::Empty => 1.0,
        GraphPattern::Values { rows, .. } => rows.len() as f64,
        GraphPattern::Slice {
            length: Some(l), ..
        } => (*l as f64).max(0.0),
        _ => 100.0,
    };
    let mut mult = Vec::new();
    if let GraphPattern::Values { vars, rows } = pat {
        for v in vars {
            mult.push((v.clone(), (rows.len() as f64).max(1.0)));
        }
    }
    let _ = ctx;
    CboEstimate {
        cardinality: card,
        multiplicities: mult,
        var_domains: Vec::new(),
        var_predicates: Vec::new(),
        var_pred_roles: Vec::new(),
        consumed_pairs: Vec::new(),
        has_real_stats: matches!(pat, GraphPattern::Empty | GraphPattern::Values { .. }),
        range_vars_used: HashSet::new(),
    }
}

pub(crate) fn match_filter_selectivity_for_pred(
    expr: &Expr,
    var: &Variable,
    pred: &NamedNode,
    ctx: &CboContext<'_>,
) -> Option<(f64, Option<Variable>)> {
    let stats = ctx.stats?;
    let (total, _ds, do_, bucket_g) = resolve_pred_counts(stats, pred, ctx.graph)?;
    if let Some(mcv) = stats.predicate_object_mcv_in(pred, bucket_g.as_ref()) {
        if let Some(targets) = extract_var_eq_or_in_constants(expr, &var.0) {
            let sel = estimate_mcv_value_eq(mcv, &targets, total, do_);
            return Some((sel, None));
        }
    }
    if let Some(hists) = stats.predicate_inline_histograms_in(pred, bucket_g.as_ref()) {
        if let Some((sel, residual)) = estimate_inline_range_selectivity(expr, &var.0, hists, total)
        {
            let res_sel = residual
                .as_ref()
                .map_or(1.0, estimate_filter_selectivity_fallback);
            return Some(((sel * res_sel).clamp(0.0, 1.0), Some(var.clone())));
        }
    }
    None
}

pub fn estimate_filter_selectivity(
    expr: &Expr,
    est: &CboEstimate,
    ctx: &CboContext<'_>,
) -> (f64, Option<Variable>) {
    for (var, pred) in &est.var_predicates {
        if let Some(matched) = match_filter_selectivity_for_pred(expr, var, pred, ctx) {
            return matched;
        }
    }
    (estimate_filter_selectivity_fallback(expr), None)
}

fn extract_var_eq_or_in_constants<'a>(expr: &'a Expr, var: &str) -> Option<Vec<&'a Term>> {
    match expr {
        Expr::Eq(l, r) => match (l.as_ref(), r.as_ref()) {
            (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v))
                if v.0 == var =>
            {
                Some(vec![t])
            }
            _ => None,
        },
        Expr::FunctionCall { iri, args } if iri.0.eq_ignore_ascii_case("IN") && args.len() >= 2 => {
            if !matches!(&args[0], Expr::Variable(v) if v.0 == var) {
                return None;
            }
            let mut terms = Vec::with_capacity(args.len() - 1);
            for a in &args[1..] {
                if let Expr::Term(t) = a {
                    terms.push(t);
                } else {
                    return None;
                }
            }
            Some(terms)
        }
        _ => None,
    }
}

pub(crate) fn estimate_filter_selectivity_fallback(expr: &Expr) -> f64 {
    match expr {
        Expr::And(l, r) => (estimate_filter_selectivity_fallback(l)
            * estimate_filter_selectivity_fallback(r))
        .clamp(0.001, 1.0),
        Expr::Or(l, r) => {
            let sl = estimate_filter_selectivity_fallback(l);
            let sr = estimate_filter_selectivity_fallback(r);
            (sl + sr - sl * sr).clamp(0.001, 1.0)
        }
        Expr::Eq(_, _) => 0.1,
        Expr::Lt(_, _) | Expr::Le(_, _) | Expr::Gt(_, _) | Expr::Ge(_, _) => 0.25,
        Expr::Ne(_, _) => 0.9,
        Expr::Not(inner) => (1.0 - estimate_filter_selectivity_fallback(inner)).clamp(0.05, 0.95),
        _ => 0.35,
    }
}

pub fn estimate_join_cbo(
    left: &CboEstimate,
    right: &CboEstimate,
    keys: &[Variable],
    ctx: &CboContext<'_>,
) -> CboEstimate {
    let (l, r) = (left.cardinality.max(0.0), right.cardinality.max(0.0));
    let (mut mult, doms, vps, roles, mut consumed, range_vars_used) =
        merge_join_metadata(left, right);
    if l == 0.0 || r == 0.0 {
        return CboEstimate {
            cardinality: 0.0,
            multiplicities: mult,
            var_domains: doms,
            var_predicates: vps,
            var_pred_roles: roles,
            consumed_pairs: consumed,
            has_real_stats: left.has_real_stats || right.has_real_stats,
            range_vars_used,
        };
    }

    let base_card = compute_multi_key_join_card(left, right, keys, l, r);
    let card = apply_pair_count_cap(base_card, left, right, keys, &mut consumed, ctx);
    for (_, d) in &mut mult {
        *d = d.min(card).max(1.0);
    }
    CboEstimate {
        cardinality: card,
        multiplicities: mult,
        var_domains: doms,
        var_predicates: vps,
        var_pred_roles: roles,
        consumed_pairs: consumed,
        has_real_stats: left.has_real_stats || right.has_real_stats,
        range_vars_used,
    }
}

pub(crate) fn triple_key_vars(pat: &TriplePattern) -> Vec<Variable> {
    let mut out = Vec::new();
    let mut push = |v: &str| {
        let var = Variable(v.to_string());
        if !out.contains(&var) {
            out.push(var);
        }
    };
    if let TermPat::Var(v) = &pat.s {
        push(v);
    }
    if let TermPat::Var(v) = &pat.o {
        push(v);
    }
    if let PredicatePat::Path(PathExpr::Iri(v)) = &pat.p {
        if let Some(pv) = v.strip_prefix('?') {
            push(pv);
        }
    }
    out
}
