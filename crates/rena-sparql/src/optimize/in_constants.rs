//! 批 BL（ADR-BL2，FILTER IN → BGP 常量注入——ADR-D5 挂账清偿）：
//! `FILTER(?v IN (c1..cn))` + BGP 中 v 恰一次出现在某模式 o 位（p 为 IRI）
//! → Union{ n 个 Extend{ BGP 副本（o := ci）+ v 绑回 ci } }。注入后 o
//! 常量扫描走 GOSP 前缀点查（选择性 = 常量命中数），替代全谓语桶扫 +
//! 行流后过滤；**Extend 补绑保证 SELECT ?v 投影列不丢**（o 位常量化后
//! v 从 Bgp 输出集消失——批 BL·其三捕获的批其二潜伏 bug，bench 行数
//! 对比不覆盖列值故未暴露）。
//!
//! 语义等价：IN 的成员判定 = n 分支 UNION；v 不出现在其他模式保证注入
//! 不改变连接语义。**嵌套 OPTIONAL 穿透（批 BL·其三）**：Bgp 在多层
//! LeftJoin 左支链深处时，沿 left 链循环下降到最深处 Bgp，注入后从内
//! 向外逐层重建——LeftJoin 对左操作数分配（LeftJoin(∪Aᵢ, R) ≡
//! ∪LeftJoin(Aᵢ, R)），左支是 OPTIONAL 保留侧，注入只改左支行集的
//! 过滤路径。形态不匹配（v 多现/非 o 位/非常量成员/链中混入非 Bgp
//! 叶/EXISTS 包裹）逐字保留原 Filter。
//!
//! 消费锚：基准 F1 档案查询（characterId IN 12 常量 + 4 层嵌套
//! OPTIONAL）——Neo4j 属性值索引对标（173× 差距 @10M 的清偿面）。

use super::rewrite::analysis::{
    collect_term_pat_vars, collect_triple_pat_vars, expr_is_pure_deterministic,
    is_property_function_iri, pattern_has_static_error,
};
use crate::algebra::{Expr, GraphPattern, Variable};
use crate::ast::TermPat;
use crate::exec::physical::{expr_may_raise_static_error, term_same_term, XSD_STRING};
use rena_rdf::term::Term;
use std::collections::HashSet;

/// 显式工作栈帧：下降阶段暂存父节点字段（减子节点），双子节点左子
/// 完成后转 R 阶段（左子结果暂存帧内）。
enum Frame {
    Filter {
        expr: Expr,
    },
    Graph {
        graph: crate::algebra::GraphName,
    },
    Project {
        projection: Vec<crate::algebra::Variable>,
    },
    Distinct,
    Reduced,
    Slice {
        start: usize,
        length: Option<usize>,
    },
    Extend {
        var: crate::algebra::Variable,
        expr: Expr,
    },
    UnionL {
        right: GraphPattern,
    },
    UnionR {
        left: GraphPattern,
    },
    JoinL {
        right: GraphPattern,
    },
    JoinR {
        left: GraphPattern,
    },
    MinusL {
        right: GraphPattern,
    },
    MinusR {
        left: GraphPattern,
    },
    LeftJoinL {
        right: GraphPattern,
        expr: Option<Expr>,
    },
    LeftJoinR {
        left: GraphPattern,
        expr: Option<Expr>,
    },
    SemiJoinL {
        right: GraphPattern,
        anti: bool,
    },
    SemiJoinR {
        left: GraphPattern,
        anti: bool,
    },
}

/// pass 入口。**显式工作栈迭代化（批 BL·其三）**：原递归版在 10k BIND
/// 脊柱锚（spq_k_budget_update_bind_chain_ok）上帧大小敏感——debug 下
/// run() 含 try_inject 内联帧时 10k 层 Extend 链压垮测试线程栈（批其二
/// 引入 pass 时即潜伏，非穿透改写引入；与 GraphPattern 手写迭代 Clone
/// 同病根）。下降/上升两阶段：下降 push 父帧、cur 下沉；上升弹出帧，
/// value 装载最近完成子树。
pub fn run(root: GraphPattern) -> GraphPattern {
    let mut stack: Vec<Frame> = Vec::new();
    let mut cur: Option<GraphPattern> = Some(root);
    let mut value: Option<GraphPattern> = None;
    loop {
        if let Some(node) = cur.take() {
            match node {
                GraphPattern::Filter { expr, inner } => {
                    stack.push(Frame::Filter { expr });
                    cur = Some(*inner);
                }
                GraphPattern::Union(l, r) => {
                    stack.push(Frame::UnionL { right: *r });
                    cur = Some(*l);
                }
                GraphPattern::Join(l, r) => {
                    stack.push(Frame::JoinL { right: *r });
                    cur = Some(*l);
                }
                GraphPattern::LeftJoin { left, right, expr } => {
                    stack.push(Frame::LeftJoinL {
                        right: *right,
                        expr,
                    });
                    cur = Some(*left);
                }
                GraphPattern::Minus(l, r) => {
                    stack.push(Frame::MinusL { right: *r });
                    cur = Some(*l);
                }
                GraphPattern::SemiJoin { left, right } => {
                    stack.push(Frame::SemiJoinL {
                        right: *right,
                        anti: false,
                    });
                    cur = Some(*left);
                }
                GraphPattern::AntiJoin { left, right } => {
                    stack.push(Frame::SemiJoinL {
                        right: *right,
                        anti: true,
                    });
                    cur = Some(*left);
                }
                GraphPattern::Graph { graph, inner } => {
                    stack.push(Frame::Graph { graph });
                    cur = Some(*inner);
                }
                GraphPattern::Project { inner, projection } => {
                    stack.push(Frame::Project { projection });
                    cur = Some(*inner);
                }
                GraphPattern::Distinct(inner) => {
                    stack.push(Frame::Distinct);
                    cur = Some(*inner);
                }
                GraphPattern::Reduced(inner) => {
                    stack.push(Frame::Reduced);
                    cur = Some(*inner);
                }
                GraphPattern::Slice {
                    inner,
                    start,
                    length,
                } => {
                    stack.push(Frame::Slice { start, length });
                    cur = Some(*inner);
                }
                GraphPattern::Extend { inner, var, expr } => {
                    stack.push(Frame::Extend { var, expr });
                    cur = Some(*inner);
                }
                other => {
                    value = Some(other);
                }
            }
        } else {
            let Some(frame) = stack.pop() else {
                return value
                    .take()
                    .expect("迭代下降/上升不变量：根完成时 value 必有值");
            };
            let done = value.take().expect("上升阶段 value 必有值");
            match frame {
                Frame::Filter { expr } => {
                    let inner = Box::new(done);
                    value = match try_inject(&expr, &inner) {
                        Some(rewritten) => Some(rewritten),
                        None => Some(GraphPattern::Filter { expr, inner }),
                    };
                }
                Frame::Graph { graph } => {
                    value = Some(GraphPattern::Graph {
                        graph,
                        inner: Box::new(done),
                    });
                }
                Frame::Project { projection } => {
                    value = Some(GraphPattern::Project {
                        inner: Box::new(done),
                        projection,
                    });
                }
                Frame::Distinct => {
                    value = Some(GraphPattern::Distinct(Box::new(done)));
                }
                Frame::Reduced => {
                    value = Some(GraphPattern::Reduced(Box::new(done)));
                }
                Frame::Slice { start, length } => {
                    value = Some(GraphPattern::Slice {
                        inner: Box::new(done),
                        start,
                        length,
                    });
                }
                Frame::Extend { var, expr } => {
                    value = Some(GraphPattern::Extend {
                        inner: Box::new(done),
                        var,
                        expr,
                    });
                }
                Frame::UnionL { right } => {
                    stack.push(Frame::UnionR { left: done });
                    cur = Some(right);
                }
                Frame::UnionR { left } => {
                    value = Some(GraphPattern::Union(Box::new(left), Box::new(done)));
                }
                Frame::JoinL { right } => {
                    stack.push(Frame::JoinR { left: done });
                    cur = Some(right);
                }
                Frame::JoinR { left } => {
                    value = Some(GraphPattern::Join(Box::new(left), Box::new(done)));
                }
                Frame::MinusL { right } => {
                    stack.push(Frame::MinusR { left: done });
                    cur = Some(right);
                }
                Frame::MinusR { left } => {
                    value = Some(GraphPattern::Minus(Box::new(left), Box::new(done)));
                }
                Frame::LeftJoinL { right, expr } => {
                    stack.push(Frame::LeftJoinR { left: done, expr });
                    cur = Some(right);
                }
                Frame::LeftJoinR { left, expr } => {
                    value = Some(GraphPattern::LeftJoin {
                        left: Box::new(left),
                        right: Box::new(done),
                        expr,
                    });
                }
                Frame::SemiJoinL { right, anti } => {
                    stack.push(Frame::SemiJoinR { left: done, anti });
                    cur = Some(right);
                }
                Frame::SemiJoinR { left, anti } => {
                    value = Some(if anti {
                        GraphPattern::AntiJoin {
                            left: Box::new(left),
                            right: Box::new(done),
                        }
                    } else {
                        GraphPattern::SemiJoin {
                            left: Box::new(left),
                            right: Box::new(done),
                        }
                    });
                }
            }
        }
    }
}

enum InjectLayer {
    LeftJoin(Box<GraphPattern>, Option<Expr>),
    Extend(Variable, Expr),
    Filter(Expr),
}

fn same_in_const(a: &Term, b: &Term) -> bool {
    if term_same_term(a, b) {
        return true;
    }
    if let (Term::Literal(la), Term::Literal(lb)) = (a, b) {
        let is_str = |l: &rena_rdf::term::Literal| {
            l.lang.is_none()
                && l.dir.is_none()
                && l.datatype.as_ref().is_none_or(|d| d.0 == XSD_STRING)
        };
        return is_str(la) && is_str(lb) && la.lexical == lb.lexical;
    }
    false
}

fn extract_inject_target(expr: &Expr) -> Option<(Variable, Vec<Term>)> {
    match expr {
        Expr::FunctionCall { iri, args } if iri.0 == "IN" && args.len() >= 2 => {
            let Expr::Variable(v) = &args[0] else {
                return None;
            };
            let mut const_terms: Vec<Term> = Vec::with_capacity(args.len() - 1);
            for a in args.iter().skip(1) {
                match a {
                    Expr::Term(t)
                        if !term_has_lang(t)
                            && !matches!(t, Term::BlankNode(_) | Term::Triple(_)) =>
                    {
                        if !const_terms
                            .iter()
                            .any(|existing| same_in_const(existing, t))
                        {
                            const_terms.push(t.clone());
                        }
                    }
                    _ => return None,
                }
            }
            if const_terms.is_empty() || const_terms.len() > 64 {
                return None;
            }
            Some((v.clone(), const_terms))
        }
        Expr::Eq(a, b) => match (&**a, &**b) {
            (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v))
                if matches!(t, Term::NamedNode(_)) =>
            {
                Some((v.clone(), vec![t.clone()]))
            }
            _ => None,
        },
        Expr::FunctionCall { iri, args }
            if iri.0.eq_ignore_ascii_case("SAMETERM") && args.len() == 2 =>
        {
            match (&args[0], &args[1]) {
                (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v))
                    if matches!(t, Term::NamedNode(_)) =>
                {
                    Some((v.clone(), vec![t.clone()]))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// 形态判定 + 改写：命中返回 Some(Union/Extend 树)，否则 None。
fn try_inject(expr: &Expr, inner: &GraphPattern) -> Option<GraphPattern> {
    // ① 支持 IN(Variable(v), c1..cn) 以及精确安全 IRI 等值 Eq/SAMETERM(v, :iri)
    let (v, const_terms) = extract_inject_target(expr)?;

    // ② 沿 LeftJoin 左支 + 纯确定性无静态错 Extend/Filter 链迭代下降到最深处 Bgp。
    //    注入后按 layers.rev() 原样恢复各层包裹序。
    let mut layers: Vec<InjectLayer> = Vec::new();
    let mut cur: &GraphPattern = inner;
    let pats: Vec<crate::algebra::TriplePattern> = loop {
        match cur {
            GraphPattern::Bgp(pats) => break pats.clone(),
            GraphPattern::LeftJoin { left, right, expr }
                if !pattern_has_static_error(right)
                    && expr
                        .as_ref()
                        .is_none_or(|e| !expr_may_raise_static_error(e)) =>
            {
                layers.push(InjectLayer::LeftJoin(
                    Box::new((**right).clone()),
                    expr.clone(),
                ));
                cur = left;
            }
            GraphPattern::Extend {
                inner: sub,
                var,
                expr,
            } if var != &v
                && !expr_may_raise_static_error(expr)
                && expr_is_pure_deterministic(expr) =>
            {
                layers.push(InjectLayer::Extend(var.clone(), expr.clone()));
                cur = sub;
            }
            GraphPattern::Filter { inner: sub, expr }
                if !expr_may_raise_static_error(expr) && expr_is_pure_deterministic(expr) =>
            {
                layers.push(InjectLayer::Filter(expr.clone()));
                cur = sub;
            }
            _ => return None,
        }
    };

    let occurrences = pats.iter().filter(|p| mentions_var(p, &v.0)).count();
    if occurrences != 1 {
        return None;
    }
    let target_idx = pats
        .iter()
        .position(|p| matches!(&p.o, TermPat::Var(o) if o == &v.0))?;
    let target = &pats[target_idx];
    if !matches!(
        &target.p,
        crate::ast::PredicatePat::Iri(iri) if !iri.starts_with('?') && !is_property_function_iri(iri)
    ) {
        return None;
    }
    let mut s_vars = HashSet::new();
    collect_term_pat_vars(&target.s, &mut s_vars);
    if s_vars.contains(&v.0) {
        return None; // 自连接形态（含 TripleTerm/Reified 内嵌套引用 v）注入破坏语义
    }

    // ③ 改写：n 分支 UNION（左折叠）→ 从内向外逐层恢复 layers
    let mut acc: Option<GraphPattern> = None;
    for ct in &const_terms {
        let mut pats_i = pats.clone();
        pats_i[target_idx].o = pat_of(ct);
        let branch = GraphPattern::Extend {
            inner: Box::new(GraphPattern::Bgp(pats_i)),
            var: v.clone(),
            expr: Expr::Term(ct.clone()),
        };
        acc = Some(match acc {
            None => branch,
            Some(prev) => GraphPattern::Union(Box::new(prev), Box::new(branch)),
        });
    }
    let mut g = acc?;
    for layer in layers.into_iter().rev() {
        g = match layer {
            InjectLayer::LeftJoin(right, expr) => GraphPattern::LeftJoin {
                left: Box::new(g),
                right,
                expr,
            },
            InjectLayer::Extend(var, expr) => GraphPattern::Extend {
                inner: Box::new(g),
                var,
                expr,
            },
            InjectLayer::Filter(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(g),
            },
        };
    }
    Some(g)
}

fn mentions_var(p: &crate::algebra::TriplePattern, v: &str) -> bool {
    let mut vars = HashSet::new();
    collect_triple_pat_vars(p, &mut vars);
    vars.contains(v)
}

fn term_has_lang(t: &Term) -> bool {
    match t {
        Term::Literal(l) => l.lang.is_some(),
        Term::Triple(tt) => term_has_lang(tt.s()) || term_has_lang(tt.o()),
        _ => false,
    }
}

/// Term → TermPat（o 位常量化）
fn pat_of(t: &Term) -> TermPat {
    match t {
        Term::NamedNode(nn) => TermPat::Iri(nn.0.clone()),
        Term::BlankNode(b) => TermPat::BlankNode(b.clone()),
        Term::Literal(l) => {
            TermPat::Literal(l.lexical.clone(), l.datatype.clone(), l.lang.clone(), l.dir)
        }
        Term::Triple(_) => TermPat::BlankNode(String::new()), // 不注入（不可达——上面已拦）
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::TriplePattern;
    use crate::ast::{PredicatePat, TripleTermPat};
    use rena_rdf::term::NamedNode;

    #[test]
    fn guards_tripleterm_subject_self_join_and_prop_fn_pred() {
        let tt_sub = TermPat::TripleTerm(Box::new(TripleTermPat {
            s: TermPat::Var("v".into()),
            p: TermPat::Iri("http://e/q".into()),
            o: TermPat::Iri("http://e/r".into()),
        }));
        let pat_self = GraphPattern::Filter {
            expr: Expr::Eq(
                Box::new(Expr::Variable(Variable("v".into()))),
                Box::new(Expr::Term(Term::NamedNode(NamedNode::new(
                    "http://e/target1",
                )))),
            ),
            inner: Box::new(GraphPattern::Bgp(vec![TriplePattern {
                s: tt_sub,
                p: PredicatePat::Iri("http://e/p".into()),
                o: TermPat::Var("v".into()),
            }])),
        };
        let out_self = run(pat_self);
        assert!(
            matches!(out_self, GraphPattern::Filter { .. }),
            "nested TripleTerm subject referencing ?v must not inject"
        );

        let pat_ppr = GraphPattern::Filter {
            expr: Expr::Eq(
                Box::new(Expr::Variable(Variable("v".into()))),
                Box::new(Expr::Term(Term::NamedNode(NamedNode::new("http://e/seed")))),
            ),
            inner: Box::new(GraphPattern::Bgp(vec![TriplePattern {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Iri(crate::exec::ppr::RENA_PPR.into()),
                o: TermPat::Var("v".into()),
            }])),
        };
        let out_ppr = run(pat_ppr);
        assert!(
            matches!(out_ppr, GraphPattern::Filter { .. }),
            "property function predicate must not inject"
        );
    }
}
