//! Issue `#146`：全迭代极大内连接集群提取、语义屏障与最小覆盖过滤归位。
//!
//! - 严格沿 `LeftJoin`/`Minus`/`SemiJoin`/`AntiJoin`/`Union`/`Group`/`Subquery`/`Distinct`/
//!   `Reduced`/`OrderBy`/`Slice`/`Service`/`Graph(Variable)` 切断连接集群，绝不跨界重排；
//! - 全使用显式栈，保证 10,000 层深链零调用栈溢出；
//! - 提取纯确定且无 `BOUND`/静态错/外部变量依赖的合取过滤条供 DP 按最小覆盖挂接。

use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::exec::physical::{expr_may_raise_static_error, RENA_SCORE};
use crate::exec::ppr::{parse_ppr_arg_spec, PprSeedSpec, RENA_PPR};
use crate::optimize::rewrite::analysis::{
    collect_pattern_all_vars, collect_triple_pat_vars, expr_free_vars, expr_is_pure_deterministic,
    guaranteed_bound_vars, is_property_function_iri,
};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub enum ClusterLeaf {
    Triple {
        pat: TriplePattern,
        origin_bgp: usize,
    },
    Opaque(GraphPattern),
}

#[derive(Debug, Clone)]
pub struct FilterConstraint {
    pub expr: Expr,
    pub free_vars: HashSet<String>,
    pub cover_mask_hint: Vec<usize>,
    pub from_outer_wrapper: bool,
}

#[derive(Debug, Clone)]
pub struct JoinCluster {
    pub leaves: Vec<ClusterLeaf>,
    pub filters: Vec<FilterConstraint>,
    pub outer_filters: Vec<Expr>,
    pub has_bnode_scope_conflict: bool,
    pub prereq_edges: Vec<(usize, usize)>, // (must_before, must_after)
    pub initial_bound: HashSet<Variable>,
}

/// 迭代判定表达式是否使用了 `BOUND` / `COALESCE` / `IF`（对空位/作用域敏感，不随便拆分）。
pub(crate) fn expr_uses_scope_sensitive_fn(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::FunctionCall { iri, args } => {
                let up = iri.0.to_ascii_uppercase();
                if matches!(up.as_str(), "BOUND" | "COALESCE" | "IF") {
                    return true;
                }
                stack.extend(args);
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
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

fn term_pat_has_bnode(tp: &TermPat) -> bool {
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
            }
            _ => {}
        }
    }
    false
}

#[inline]
fn triple_has_bnode(tp: &TriplePattern) -> bool {
    term_pat_has_bnode(&tp.s) || term_pat_has_bnode(&tp.o)
}

#[inline]
pub(crate) fn split_conjunctive_filters(expr: &Expr) -> Vec<Expr> {
    let mut work = vec![expr];
    let mut out = Vec::new();
    while let Some(cur) = work.pop() {
        if let Expr::And(l, r) = cur {
            work.push(r);
            work.push(l);
        } else {
            out.push(cur.clone());
        }
    }
    out
}

pub(crate) fn leaf_vars(leaf: &ClusterLeaf) -> HashSet<String> {
    let mut out = HashSet::new();
    match leaf {
        ClusterLeaf::Triple { pat, .. } => collect_triple_pat_vars(pat, &mut out),
        ClusterLeaf::Opaque(gp) => return collect_pattern_all_vars(gp),
    }
    out
}

/// 使用显式工作栈从 `root` 提取极大内连接集群。
pub fn extract_cluster(
    root: &GraphPattern,
    _graph: &GraphName,
    initial_bound: &HashSet<Variable>,
) -> JoinCluster {
    enum Step<'a> {
        Visit {
            pat: &'a GraphPattern,
            from_root_filter: bool,
        },
    }
    let mut leaves: Vec<ClusterLeaf> = Vec::new();
    let mut candidate_filters: Vec<(Expr, bool)> = Vec::new();
    let mut outer_filters: Vec<Expr> = Vec::new();
    let mut stack = vec![Step::Visit {
        pat: root,
        from_root_filter: true,
    }];
    let mut next_bgp_id = 0usize;

    while let Some(Step::Visit {
        pat,
        from_root_filter,
    }) = stack.pop()
    {
        match pat {
            GraphPattern::Bgp(pats) => {
                let origin_bgp = next_bgp_id;
                next_bgp_id += 1;
                if pats.is_empty() {
                    leaves.push(ClusterLeaf::Opaque(GraphPattern::Empty));
                } else {
                    for tp in pats {
                        leaves.push(ClusterLeaf::Triple {
                            pat: tp.clone(),
                            origin_bgp,
                        });
                    }
                }
            }
            GraphPattern::Join(l, r) => {
                // 先压右再压左，确保弹出顺序保持从左到右原始书写序
                stack.push(Step::Visit {
                    pat: r,
                    from_root_filter: false,
                });
                stack.push(Step::Visit {
                    pat: l,
                    from_root_filter: false,
                });
            }
            GraphPattern::Filter { expr, inner } => {
                let pure_ok = expr_is_pure_deterministic(expr)
                    && !expr_may_raise_static_error(expr)
                    && !expr_uses_scope_sensitive_fn(expr);
                let safe_unwrap = if from_root_filter {
                    pure_ok
                } else if pure_ok {
                    let fvs = expr_free_vars(expr);
                    let gb = guaranteed_bound_vars(inner);
                    !fvs.is_empty() && fvs.iter().all(|v| gb.contains(v))
                } else {
                    false
                };
                if safe_unwrap {
                    for part in split_conjunctive_filters(expr) {
                        candidate_filters.push((part, from_root_filter));
                    }
                    stack.push(Step::Visit {
                        pat: inner,
                        from_root_filter,
                    });
                } else if from_root_filter {
                    outer_filters.push(expr.clone());
                    stack.push(Step::Visit {
                        pat: inner,
                        from_root_filter: true,
                    });
                } else {
                    // 巢内非纯/含错/作用域敏感或存在未在 inner 必定绑定的变量：
                    // 绝不可剥壳上提至外层，必须保持原位不透明屏障！
                    leaves.push(ClusterLeaf::Opaque(pat.clone()));
                }
            }
            other => leaves.push(ClusterLeaf::Opaque(other.clone())),
        }
    }

    let leaf_var_sets: Vec<HashSet<String>> = leaves.iter().map(leaf_vars).collect();
    let filters = build_filter_constraints(candidate_filters, &leaf_var_sets, &mut outer_filters);
    let has_bnode_scope_conflict = detect_bnode_scope_conflict(&leaves);
    let prereq_edges = collect_prereq_edges(&leaves, &leaf_var_sets);

    JoinCluster {
        leaves,
        filters,
        outer_filters,
        has_bnode_scope_conflict,
        prereq_edges,
        initial_bound: initial_bound.clone(),
    }
}

fn build_filter_constraints(
    candidate_filters: Vec<(Expr, bool)>,
    leaf_var_sets: &[HashSet<String>],
    outer_filters: &mut Vec<Expr>,
) -> Vec<FilterConstraint> {
    let mut all_vars = HashSet::new();
    for vs in leaf_var_sets {
        all_vars.extend(vs.iter().cloned());
    }
    let mut filters: Vec<FilterConstraint> = Vec::new();
    for (expr, from_outer_wrapper) in candidate_filters {
        let fvs = expr_free_vars(&expr);
        if fvs.is_empty() || !fvs.is_subset(&all_vars) {
            outer_filters.push(expr);
            continue;
        }
        let cover: Vec<usize> = leaf_var_sets
            .iter()
            .enumerate()
            .filter_map(|(idx, lvars)| fvs.iter().any(|v| lvars.contains(v)).then_some(idx))
            .collect();
        if cover.is_empty() {
            outer_filters.push(expr);
        } else if let Some(existing) = filters.iter_mut().find(|fc| {
            fc.cover_mask_hint == cover
                && fc.free_vars == fvs
                && fc.from_outer_wrapper == from_outer_wrapper
        }) {
            let prev = std::mem::replace(
                &mut existing.expr,
                Expr::Term(rena_rdf::term::Term::BlankNode(String::new())),
            );
            existing.expr = Expr::And(Box::new(prev), Box::new(expr));
        } else {
            filters.push(FilterConstraint {
                expr,
                free_vars: fvs,
                cover_mask_hint: cover,
                from_outer_wrapper,
            });
        }
    }
    filters
}

fn detect_bnode_scope_conflict(leaves: &[ClusterLeaf]) -> bool {
    let mut bnode_bgps = HashSet::new();
    let mut opaque_count = 0usize;
    for leaf in leaves {
        match leaf {
            ClusterLeaf::Triple { pat, origin_bgp } if triple_has_bnode(pat) => {
                bnode_bgps.insert(*origin_bgp);
            }
            ClusterLeaf::Opaque(_) => opaque_count += 1,
            _ => {}
        }
    }
    bnode_bgps.len() > 1 || (!bnode_bgps.is_empty() && opaque_count > 0)
}

fn collect_prereq_edges(
    leaves: &[ClusterLeaf],
    leaf_var_sets: &[HashSet<String>],
) -> Vec<(usize, usize)> {
    let mut prereq_edges = Vec::new();
    for (i, leaf) in leaves.iter().enumerate() {
        if let ClusterLeaf::Opaque(gp) = leaf {
            if opaque_has_service(gp) {
                for j in 0..i {
                    prereq_edges.push((j, i));
                }
                for k in (i + 1)..leaves.len() {
                    prereq_edges.push((i, k));
                }
            }
            continue;
        }
        let ClusterLeaf::Triple { pat, .. } = leaf else {
            continue;
        };
        let PredicatePat::Iri(iri) = &pat.p else {
            continue;
        };
        if !is_property_function_iri(iri) {
            continue;
        }
        if iri == RENA_SCORE {
            if let TermPat::Var(node_v) = &pat.s {
                for (j, lvars) in leaf_var_sets.iter().enumerate() {
                    if j != i && lvars.contains(node_v) {
                        prereq_edges.push((j, i));
                    }
                }
            }
        } else if iri == RENA_PPR {
            if let TermPat::Literal(lex, None, None, None) = &pat.o {
                if let Some((PprSeedSpec::Var(sv), _, _)) = parse_ppr_arg_spec(lex) {
                    let mut needed = HashSet::from([sv]);
                    loop {
                        let mut changed = false;
                        for (j, lvars) in leaf_var_sets.iter().enumerate() {
                            if j != i && lvars.iter().any(|v| needed.contains(v)) {
                                for nv in lvars {
                                    if needed.insert(nv.clone()) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                        if !changed {
                            break;
                        }
                    }
                    for (j, lvars) in leaf_var_sets.iter().enumerate() {
                        if j != i && lvars.iter().any(|v| needed.contains(v)) {
                            prereq_edges.push((j, i));
                        }
                    }
                }
            }
        }
    }
    prereq_edges
}

fn opaque_has_service(root: &GraphPattern) -> bool {
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Service { .. } => return true,
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Group { inner, .. }
            | GraphPattern::Subquery { algebra: inner, .. } => stack.push(inner),
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::LeftJoin {
                left: l, right: r, ..
            }
            | GraphPattern::Minus(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(r);
                stack.push(l);
            }
            GraphPattern::Bgp(_)
            | GraphPattern::Path { .. }
            | GraphPattern::Values { .. }
            | GraphPattern::Empty => {}
        }
    }
    false
}

/// 抽取三元组中的连接键集合（不含跨 BGP 作用域冲突的 BlankNode）。
pub(crate) fn join_keys_between_varsets(
    left_vars: &HashSet<String>,
    right_vars: &HashSet<String>,
) -> Vec<Variable> {
    let mut keys: Vec<Variable> = left_vars
        .iter()
        .filter(|v| right_vars.contains(*v))
        .map(|v| Variable(v.clone()))
        .collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    keys
}
