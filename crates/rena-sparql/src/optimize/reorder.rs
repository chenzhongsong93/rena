//! pass 2：reorder（BGP 贪心重排，权重表 + rdf:type 特案；功能详细设计 §3.2.6）
//!
//! 贪心：每轮在剩余模式中选估计基数最小者，选中模式的变量并入绑定上下文
//! （绑定变量的模式后续轮权重降低，天然形成 left-deep 链）。
//! ADR-D5 风险锁定：不跨 LeftJoin 边界重排（OPTIONAL 右侧独立重排，语义不破）。

#[cfg(test)]
use crate::algebra::TriplePattern;
use crate::algebra::{GraphName, GraphPattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::optimize::estimate::CardinalityEstimator;
#[cfg(test)]
use crate::optimize::estimate::{heuristic, BindingContext};
use std::collections::HashSet;

/// 图上下文（批 BD ADR-BD1）：BGP 重排的统计分桶键——run 入口恒 Default，
/// GRAPH Named 臂递归下行时切换（GRAPH 变量/枚举 = 不递归保守）
pub fn run(p: &GraphPattern, est: Option<&dyn CardinalityEstimator>) -> GraphPattern {
    run_in(p, est, &GraphName::Default)
}

pub fn run_in(
    p: &GraphPattern,
    est: Option<&dyn CardinalityEstimator>,
    graph: &GraphName,
) -> GraphPattern {
    run_in_with_opts(p, est, graph, true)
}

/// `#146`: 统一通过 `optimize::cbo::optimize_join_clusters` 对全代数树进行 CBO 优化；
/// `allow_wcoj` 控制环形集群是否保留给 `Leapfrog`（否则直接拆为 `GraphPattern::Join` 链）。
pub fn run_in_with_opts(
    p: &GraphPattern,
    est: Option<&dyn CardinalityEstimator>,
    graph: &GraphName,
    allow_wcoj: bool,
) -> GraphPattern {
    crate::optimize::cbo::optimize_join_clusters(p, est, graph, allow_wcoj)
}

/// 迭代收集代数节点保证必定绑定的变量集合（用于外层 Join / VALUES / Graph 向下传播已绑定上下文）。
pub(crate) fn pattern_guaranteed_bound_vars(root: &GraphPattern) -> HashSet<Variable> {
    enum BWork<'a> {
        Down(&'a GraphPattern),
        Union2,
        Intersect2,
        AddVar(Variable),
        Restrict(&'a [Variable]),
    }

    let mut work: Vec<BWork<'_>> = vec![BWork::Down(root)];
    let mut res: Vec<HashSet<Variable>> = Vec::new();
    while let Some(item) = work.pop() {
        match item {
            BWork::Down(node) => match node {
                GraphPattern::Bgp(pats) => {
                    let mut set = HashSet::new();
                    for pat in pats {
                        if let TermPat::Var(v) = &pat.s {
                            set.insert(Variable(v.clone()));
                        }
                        if let TermPat::Var(v) = &pat.o {
                            set.insert(Variable(v.clone()));
                        }
                        if let PredicatePat::Path(PathExpr::Iri(v)) = &pat.p {
                            if let Some(pvar) = v.strip_prefix('?') {
                                set.insert(Variable(pvar.to_string()));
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
                        set.insert(Variable(v.clone()));
                    }
                    if let TermPat::Var(v) = object {
                        set.insert(Variable(v.clone()));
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
                                set.insert(v.clone());
                            }
                        }
                    }
                    res.push(set);
                }
                GraphPattern::Graph { graph, inner } => {
                    match graph {
                        GraphName::Variable(v) => work.push(BWork::AddVar(v.clone())),
                        GraphName::Enumerate { backfill: Some(h) } => {
                            work.push(BWork::AddVar(h.clone()));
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
                | GraphPattern::Slice { inner: left, .. }
                | GraphPattern::Extend { inner: left, .. } => {
                    work.push(BWork::Down(left));
                }
                GraphPattern::Project { inner, projection }
                | GraphPattern::Subquery {
                    algebra: inner,
                    projection,
                } => {
                    if projection.iter().any(|v| v.0 == "*") {
                        work.push(BWork::Down(inner));
                    } else {
                        work.push(BWork::Restrict(projection));
                        work.push(BWork::Down(inner));
                    }
                }
                GraphPattern::Group {
                    inner, group_vars, ..
                } => {
                    work.push(BWork::Restrict(group_vars));
                    work.push(BWork::Down(inner));
                }
                GraphPattern::Service { .. } | GraphPattern::Empty => {
                    res.push(HashSet::new());
                }
            },
            BWork::Union2 => {
                let right = res.pop().expect("bound union right");
                let mut left = res.pop().expect("bound union left");
                left.extend(right);
                res.push(left);
            }
            BWork::Intersect2 => {
                let right = res.pop().expect("bound intersect right");
                let mut left = res.pop().expect("bound intersect left");
                left.retain(|v| right.contains(v));
                res.push(left);
            }
            BWork::AddVar(v) => {
                if let Some(top) = res.last_mut() {
                    top.insert(v);
                }
            }
            BWork::Restrict(proj) => {
                let keep: HashSet<&Variable> = proj.iter().collect();
                if let Some(top) = res.last_mut() {
                    top.retain(|v| keep.contains(v));
                }
            }
        }
    }
    res.pop().expect("bound vars root")
}

/// 大 BGP 重排短路阈值（批 K T4 深审 M-1）：贪心 O(n²) 重常数（每轮 bound
/// 全集克隆 + 全扫描）实测 20k 元素 39.7s / 40k 170.5s（release，超线性
/// 4.3×）= CPU DoS 面；重排是纯优化非语义（书写序即合法计划）→ 超阈值
/// 短路保序。定标：512² ≈ 26 万轮 ≈ ms 级；语料峰值 106 的 4.8× 内仍享受
/// 贪心重排（w3c 套件零压迫）
#[cfg(test)]
const REORDER_BGP_SHORT_CIRCUIT: usize = 512;

/// BGP 内贪心重排：按估计基数升序，绑定上下文逐轮累积（可由外层 Join/VALUES/GRAPH 预先播种 `initial_bound`）
#[cfg(test)]
fn reorder_bgp(
    pats: &[TriplePattern],
    est: Option<&dyn CardinalityEstimator>,
    graph: &GraphName,
) -> Vec<TriplePattern> {
    reorder_bgp_with_bound(pats, est, graph, &HashSet::new(), &HashSet::new())
}

#[cfg(test)]
fn reorder_bgp_with_bound(
    pats: &[TriplePattern],
    est: Option<&dyn CardinalityEstimator>,
    graph: &GraphName,
    initial_bound: &HashSet<Variable>,
    range_vars: &HashSet<Variable>,
) -> Vec<TriplePattern> {
    // M-1：超阈值短路保序（O(n²) 重常数 CPU DoS 面收口）
    if pats.len() > REORDER_BGP_SHORT_CIRCUIT {
        return pats.to_vec();
    }
    let mut remaining: Vec<TriplePattern> = pats.to_vec();
    let mut ordered = Vec::new();
    let mut bound: HashSet<Variable> = initial_bound.clone();
    // 批 BE（ADR-BE1）：贪心链累积 Estimate（estimate_join 消费——pair_count
    // 共现收紧进选序；None estimator 时退化单模式估计现状）
    let mut acc_est: Option<crate::optimize::Estimate> = None;
    while !remaining.is_empty() {
        let ctx = BindingContext {
            bound_vars: bound.clone(),
        };
        // 批 BJ（ADR-BJ2，R2）：连接优先贪心——比较键升格 (未连接, 基数) 二元组：
        // 与已绑定集共享变量的模式严格优先（连接候选内再按 join 估计基数选），
        // 仅当全部剩余模式都不连接（BGP 真不连通段）才允许无键步。旧纯基数键在
        // 估计并列/统计缺席（FROM 命名图覆盖下默认图桶 miss）时按输入序取首个
        // ——基准 Q4 第三支 `?r2 a RelationshipClaim` 被排进链中段成
        // keys:[] 笛卡尔步（|L|×|R| 逐左行全桶重扫，100 万档 DNF）。
        // 纯重排语义不变（BGP 合取查询模式序自由）；笛卡尔步在真实负载下
        // 几乎恒劣于任何连接步（经典优化器同裁决）。
        let idx = remaining
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| {
                let keys = pattern_bound_keys(p, &bound);
                let connected = !keys.is_empty();
                let mut card = if let Some(e) = est {
                    let pat_est = e.estimate_pattern(p, &ctx, graph);
                    // 批 BE：候选与已累积的 join 估计（共享键 = bound ∩ 模式变量）
                    let joined = match &acc_est {
                        Some(acc) => e.estimate_join(acc, &pat_est, &keys, graph),
                        None => pat_est,
                    };
                    joined.cardinality as u64
                } else {
                    heuristic::estimate(p, &ctx, None).cardinality as u64
                };
                if !range_vars.is_empty() && card > 0 {
                    if let PredicatePat::Iri(_) = &p.p {
                        if let TermPat::Var(ov) = &p.o {
                            let ov_var = Variable(ov.clone());
                            if !bound.contains(&ov_var) && range_vars.contains(&ov_var) {
                                card = ((card as f64) * 0.25).max(1.0) as u64;
                            }
                        }
                    }
                }
                (!connected, card)
            })
            .map(|(i, _)| i)
            .unwrap();
        let pat = remaining.remove(idx);
        let keys_for_pat = pattern_bound_keys(&pat, &bound);
        if let TermPat::Var(v) = &pat.s {
            bound.insert(Variable(v.clone()));
        }
        if let TermPat::Var(v) = &pat.o {
            bound.insert(Variable(v.clone()));
        }
        if let PredicatePat::Path(PathExpr::Iri(v)) = &pat.p {
            if let Some(pvar) = v.strip_prefix('?') {
                bound.insert(Variable(pvar.to_string()));
            }
        }
        // 累积 Estimate 推进（选中模式 join 进链）
        if let Some(e) = est {
            let pat_est = e.estimate_pattern(&pat, &ctx, graph);
            acc_est = Some(match acc_est.take() {
                Some(acc) => e.estimate_join(&acc, &pat_est, &keys_for_pat, graph),
                None => pat_est,
            });
        }
        ordered.push(pat);
    }
    ordered
}

/// 批 BE（ADR-BE1）：模式变量 ∩ 已绑定集（join 共享键；剥离变量谓语 `?v` 前导 `?`）
#[cfg(test)]
fn pattern_bound_keys(pat: &TriplePattern, bound: &HashSet<Variable>) -> Vec<Variable> {
    let mut keys = Vec::new();
    let mut push_if_bound = |v: &str| {
        let var = Variable(v.to_string());
        if bound.contains(&var) && !keys.contains(&var) {
            keys.push(var);
        }
    };
    if let TermPat::Var(v) = &pat.s {
        push_if_bound(v);
    }
    if let TermPat::Var(v) = &pat.o {
        push_if_bound(v);
    }
    if let PredicatePat::Path(PathExpr::Iri(v)) = &pat.p {
        if let Some(pvar) = v.strip_prefix('?') {
            push_if_bound(pvar);
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{PredicatePat, TermPat};

    /// 批 BJ（ADR-BJ2，R2）：全链锁——LIMIT 查询顶层 Slice(Project(Bgp)) 形态下
    /// 重排必须穿透 Slice（旧 run_leaf 漏臂 ⇒ 带 LIMIT 的查询整棵树从不重排，
    /// 文本序笛卡尔步 OOM——基准 Q4 实测复现形态）
    #[test]
    fn bj2_reorder_slice_recursion_full_pipeline() {
        let q = r#"PREFIX novel: <https://novelos.dev/ns/>
SELECT ?s ?mid ?o FROM <urn:g> WHERE {
  ?r1 a novel:RelationshipClaim ; novel:sourceCharacter ?sc ; novel:targetCharacter ?mc .
  ?sc novel:characterId ?s . ?mc novel:characterId ?mid .
  ?r2 a novel:RelationshipClaim ; novel:sourceCharacter ?mc ; novel:targetCharacter ?oc .
  ?oc novel:characterId ?o
} LIMIT 100"#;
        let ast = crate::parser::parse_query(q).expect("parse");
        let alg = crate::algebra::translate(&ast).expect("translate");
        use crate::optimize::Optimizer;
        let opt = Optimizer {
            estimator: Some(Box::new(crate::optimize::HeuristicEstimator {
                stats: Some(std::sync::Arc::new(
                    crate::optimize::MemStatsProvider::default(),
                )),
            })),
        };
        let out = opt.optimize(alg.pattern.clone());
        // 递归收集 BGP 模式序
        fn collect(p: &GraphPattern, out: &mut Vec<String>) {
            match p {
                GraphPattern::Bgp(pats) => {
                    for t in pats {
                        let d = match (&t.s, &t.p) {
                            (crate::ast::TermPat::Var(v), crate::ast::PredicatePat::Iri(pi)) => {
                                format!("{v}:{}", pi.rsplit('/').next().unwrap_or(pi))
                            }
                            _ => "?".to_string(),
                        };
                        out.push(d);
                    }
                }
                GraphPattern::Union(l, r) => {
                    collect(l, out);
                    collect(r, out);
                }
                GraphPattern::Filter { inner, .. } => collect(inner, out),
                GraphPattern::Project { inner, .. } => collect(inner, out),
                GraphPattern::Slice { inner, .. } => collect(inner, out),
                GraphPattern::Extend { inner, .. } => collect(inner, out),
                GraphPattern::Distinct(inner) => collect(inner, out),
                GraphPattern::Reduced(inner) => collect(inner, out),
                _ => out.push(format!("<{:?}>", std::mem::discriminant(p))),
            }
        }
        let mut order = Vec::new();
        collect(&out, &mut order);
        let pos_src = order
            .iter()
            .position(|d| d == "r2:sourceCharacter")
            .unwrap();
        let pos_type = order
            .iter()
            .position(|d| d.starts_with("r2:22-rdf-syntax-ns#type"))
            .unwrap();
        assert!(pos_src < pos_type, "连接优先未生效: {:?}", order);
    }

    /// 批 BJ（ADR-BJ2，R2）：连接优先贪心单元锁——B3 形态 9 模式 RC 串接
    #[test]
    fn bj2_reorder_connectivity_first_unit() {
        let nn = |s: &str| TermPat::Iri(format!("http://x/{s}"));
        let var = |s: &str| TermPat::Var(s.to_string());
        let pr = |s: &str| PredicatePat::Iri(format!("http://x/{s}"));
        let pats = vec![
            TriplePattern {
                s: var("r1"),
                p: pr("type"),
                o: nn("RC"),
            },
            TriplePattern {
                s: var("r1"),
                p: pr("src"),
                o: var("sc"),
            },
            TriplePattern {
                s: var("r1"),
                p: pr("tgt"),
                o: var("mc"),
            },
            TriplePattern {
                s: var("sc"),
                p: pr("cid"),
                o: var("s"),
            },
            TriplePattern {
                s: var("mc"),
                p: pr("cid"),
                o: var("mid"),
            },
            TriplePattern {
                s: var("r2"),
                p: pr("type"),
                o: nn("RC"),
            },
            TriplePattern {
                s: var("r2"),
                p: pr("src"),
                o: var("mc"),
            },
            TriplePattern {
                s: var("r2"),
                p: pr("tgt"),
                o: var("oc"),
            },
            TriplePattern {
                s: var("oc"),
                p: pr("cid"),
                o: var("o"),
            },
        ];
        let out = reorder_bgp(&pats, None, &GraphName::Default);
        let desc: Vec<String> = out
            .iter()
            .map(|t| match (&t.s, &t.p) {
                (TermPat::Var(v), PredicatePat::Iri(p)) => {
                    format!("{v}:{}", p.split('/').next_back().unwrap())
                }
                _ => "?".to_string(),
            })
            .collect();
        // 连接优先断言：r2:type 不应出现在 r2:src 之前（r2:src 经 mc 连接）
        let pos_src = desc.iter().position(|d| d == "r2:src").unwrap();
        let pos_type = desc.iter().position(|d| d == "r2:type").unwrap();
        assert!(
            pos_src < pos_type,
            "r2:type 排在 r2:src 前 = 连接优先未生效: {:?}",
            desc
        );
    }
    /// 批 K T4 深审 M-1 红锁：>512（短路阈值）的 BGP 应保持书写序——BGP 贪心
    /// 重排是纯优化非语义，其 O(n²) 重常数（每轮 bound 全集克隆 + 全扫描；
    /// 深审实测 20k 元素 39.7s / 40k 170.5s release，超线性 4.3×）构成 CPU
    /// DoS 面 → 超阈值短路保序（书写序即合法计划）。
    /// 红步 FAIL 形态：无短路时贪心按权重把常量主语模式（低权重）提到全变量
    /// 模式之前 → 序改变（600 轮全克隆全扫 ≈ms 级，红步本身安全）。
    /// 字面量 600 = 阈值 512 + 88 余量——阈值若上调逼近 600 本锁转红（防阈值
    /// 静默漂移）；阈值常量化在绿步 commit（红步不引新符号防编译阻断）。
    #[test]
    fn reorder_bgp_over_short_circuit_preserves_written_order() {
        let n = 600;
        let mut pats = Vec::with_capacity(n);
        // 前半全变量（高权重），后半常量主语（低权重）——无短路时贪心必把
        // 后半提前 → 序改变 = 红
        for i in 0..n / 2 {
            pats.push(TriplePattern {
                s: TermPat::Var(format!("v{i}")),
                p: PredicatePat::Iri(format!("http://x/p{i}")),
                o: TermPat::Var(format!("w{i}")),
            });
        }
        for i in 0..n / 2 {
            pats.push(TriplePattern {
                s: TermPat::Iri(format!("http://x/s{i}")),
                p: PredicatePat::Iri(format!("http://x/q{i}")),
                o: TermPat::Var(format!("u{i}")),
            });
        }
        let out = reorder_bgp(&pats, None, &GraphName::Default);
        assert_eq!(out.len(), pats.len(), "重排不得增删模式");
        for (i, (a, b)) in out.iter().zip(pats.iter()).enumerate() {
            assert_eq!(
                a.s, b.s,
                ">512 BGP 应序保持短路（第 {i} 位被重排 = O(n²) 面未闭）"
            );
        }
    }

    #[test]
    fn range_hints_prioritize_filtered_pattern_and_stay_scoped_out_of_leftjoin_rhs() {
        use crate::algebra::Expr;
        use rena_rdf::term::{Literal, NamedNode, Term};

        let p_other = TriplePattern {
            s: TermPat::Var("s1".into()),
            p: PredicatePat::Iri("http://example.org/name".into()),
            o: TermPat::Var("name".into()),
        };
        let p_ranged = TriplePattern {
            s: TermPat::Var("s2".into()),
            p: PredicatePat::Iri("http://example.org/score".into()),
            o: TermPat::Var("score".into()),
        };
        let bound_lit = Expr::Term(Term::Literal(Literal {
            lexical: "10".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        }));
        let filter_expr = Expr::Gt(
            Box::new(Expr::Variable(Variable("score".into()))),
            Box::new(bound_lit),
        );

        let gp = GraphPattern::Filter {
            expr: filter_expr.clone(),
            inner: Box::new(GraphPattern::Bgp(vec![p_other.clone(), p_ranged.clone()])),
        };
        let reordered = run(&gp, None);
        let GraphPattern::Filter { inner, .. } = reordered else {
            panic!("expected Filter");
        };
        let GraphPattern::Bgp(pats) = *inner else {
            panic!("expected Bgp");
        };
        assert_eq!(
            pats[0].p,
            PredicatePat::Iri("http://example.org/score".into()),
            "含未绑定范围过滤提示的谓词应优先排入靠前位置"
        );

        // 左连接右支不得跨越接收外层 Filter(?score > 10) 提示
        let lj = GraphPattern::Filter {
            expr: filter_expr,
            inner: Box::new(GraphPattern::LeftJoin {
                left: Box::new(GraphPattern::Bgp(vec![p_other.clone()])),
                right: Box::new(GraphPattern::Bgp(vec![p_other, p_ranged])),
                expr: None,
            }),
        };
        let lj_reordered = run(&lj, None);
        let GraphPattern::Filter { inner: lj_in, .. } = lj_reordered else {
            panic!("expected Filter");
        };
        let GraphPattern::LeftJoin { right, .. } = *lj_in else {
            panic!("expected LeftJoin");
        };
        let GraphPattern::Bgp(rhs_pats) = *right else {
            panic!("expected Bgp");
        };
        assert_eq!(
            rhs_pats[0].p,
            PredicatePat::Iri("http://example.org/name".into()),
            "外层范围提示不得跨 LeftJoin 右支泄漏"
        );
    }
}
