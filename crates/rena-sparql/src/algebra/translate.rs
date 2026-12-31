//! AST→Algebra 翻译（功能详细设计 §3.2.7，批 D 子计划 T1）
//!
//! 翻译规则：Bgp→Bgp、Optional→LeftJoin、Union→Union、Minus→Minus、Graph→Graph、
//! Bind→Extend、Sequence 折叠（双 Bgp 拼接，否则 Join 占位——与 OPTIONAL 的 LeftJoin
//! 类型可区分，T4 执行器按各自语义处理）。
//! 解决方案修饰器按 SPARQL 1.1 §18.2.5 规范序由 `wrap_modifiers` 外裹：
//! OrderBy（最内）→ Project → Distinct/Reduced → Slice（最外）。
//!
//! 批 K T1（ADR-K1/K2，Debt #56 根治）：左深脊柱迭代化——Bind/Filter/Union-left/
//! Minus-left/Optional-left 五形态 while-let 下行收帧 + 脊柱底递归（有界）+ `.rev()`
//! 自底向上构造，与递归版逐层同构；批 J 深审 C-1 链长护栏（MAX_CHAIN_DEPTH=64）
//! 随之移除（链形态递归面消失，护栏转为无面拒查）。组嵌套/子查询/表达式递归保留
//! ——parser MAX_PARSE_DEPTH=128 封顶有界面（首道防线不变）。

use crate::algebra::{
    AggExpr as AlgAgg, Algebra, DatasetClause as AlgDataset, Expr as AlgExpr, GraphName,
    GraphPattern, QueryForm as AlgForm, TriplePattern, Variable,
};
use crate::ast::{
    AggExpr, DatasetClause, Expr, GraphRef, GroupGraphPattern, Query, QueryForm, TermPat, TriplePat,
};
use crate::error::QueryError;
use rena_rdf::term::{Literal, NamedNode, Term};

/// 翻译入口：Query（AST）→ Algebra
pub fn translate(q: &Query) -> Result<Algebra, QueryError> {
    let pattern = translate_group(&q.pattern)?;
    let pattern = wrap_modifiers(pattern, q)?;
    let form = translate_form(&q.form);
    let dataset = translate_dataset(&q.dataset);
    Ok(Algebra {
        form,
        pattern,
        dataset,
    })
}

/// Update WHERE 借用翻译（批 K T4 深审 C-1）：update 侧 eval_where 原三分支
/// 对 AST 模式 `pattern.clone()`——ast::GroupGraphPattern derive Clone 递归，
/// 深链经 /update 端点远程栈溢出（深审探针：debug 2MB 2000 链崩 / release
/// 7000 链崩；查询侧从不克隆 AST 故无面）。改为借用翻译零克隆，语义与原
/// 「克隆 + 合成 `SELECT *` Query 走 translate」逐层同构：
/// - plain/USING：直接借用翻译 + 数据集子句挂接（无修饰器时 wrap_modifiers
///   恒等、`SELECT *` 不裹 Project——Update 只消费绑定行不消费投影）；
/// - WITH：algebra 层 DefaultSource 外裹，保留默认读图重映射来源；
///   空默认模式不要求源图存在，显式 GRAPH 子句仍使用 Named 成员约束。
///
/// 分支优先级（USING 存在时 WITH 对 WHERE 求值无效，SPARQL 1.1 §3.1.3）
/// 由调用方 update::eval_where 保持（with 实参已按 USING 存在性置 None）。
pub(crate) fn translate_update_where(
    pattern: &GroupGraphPattern,
    dataset: &DatasetClause,
    with: Option<&str>,
) -> Result<Algebra, QueryError> {
    let inner = translate_group(pattern)?;
    let pattern = match with {
        Some(g) => GraphPattern::Graph {
            graph: GraphName::DefaultSource(nn(g)),
            inner: Box::new(inner),
        },
        None => inner,
    };
    Ok(Algebra {
        form: AlgForm::Select {
            projection: vec![Variable("*".to_string())],
            distinct: false,
            reduced: false,
        },
        pattern,
        dataset: translate_dataset(dataset),
    })
}

fn translate_form(f: &QueryForm) -> AlgForm {
    match f {
        QueryForm::Select {
            projection,
            distinct,
            reduced,
        } => AlgForm::Select {
            projection: projection.iter().map(|s| Variable(s.clone())).collect(),
            distinct: *distinct,
            reduced: *reduced,
        },
        QueryForm::Ask => AlgForm::Ask,
        QueryForm::Construct { template } => AlgForm::Construct {
            template: template.iter().map(translate_triple).collect(),
        },
        QueryForm::Describe { targets } => AlgForm::Describe {
            targets: targets.clone(),
        },
    }
}

/// 组模式翻译（批 K T1 迭代化）：五左深脊柱形态 while-let 下行收帧，
/// 脊柱底（非脊柱节点）经 `translate_group_leaf` 递归翻译（有界：组嵌套/子查询
/// parser MAX_PARSE_DEPTH=128 封顶），`.rev()` 自底向上应用帧——每帧构造的节点
/// 与递归版逐字同构（递归展开序 = 帧应用逆序，语义等价不变式见子计划 ADR-K1）
fn translate_group(g: &GroupGraphPattern) -> Result<GraphPattern, QueryError> {
    enum Frame<'a> {
        Bind {
            var: &'a String,
            expr: &'a Expr,
        },
        Filter {
            expr: &'a Expr,
        },
        UnionRight(&'a GroupGraphPattern),
        MinusRight(&'a GroupGraphPattern),
        OptionalRight {
            right: &'a GroupGraphPattern,
            filter: &'a Option<Expr>,
        },
    }
    let mut spine: Vec<Frame> = Vec::new();
    let mut tail = g;
    loop {
        match tail {
            GroupGraphPattern::Bind { inner, var, expr } => {
                spine.push(Frame::Bind { var, expr });
                tail = inner;
            }
            GroupGraphPattern::Filter { expr, inner } => {
                spine.push(Frame::Filter { expr });
                tail = inner;
            }
            GroupGraphPattern::Union { left, right } => {
                spine.push(Frame::UnionRight(right));
                tail = left;
            }
            GroupGraphPattern::Minus { left, right } => {
                spine.push(Frame::MinusRight(right));
                tail = left;
            }
            GroupGraphPattern::Optional {
                left,
                right,
                filter,
            } => {
                spine.push(Frame::OptionalRight { right, filter });
                tail = left;
            }
            _ => break,
        }
    }
    let mut acc = translate_group_leaf(tail)?;
    for f in spine.into_iter().rev() {
        acc = match f {
            Frame::Bind { var, expr } => GraphPattern::Extend {
                inner: Box::new(acc),
                var: Variable(var.clone()),
                expr: translate_expr(expr)?,
            },
            Frame::Filter { expr } => GraphPattern::Filter {
                expr: translate_expr(expr)?,
                inner: Box::new(acc),
            },
            Frame::UnionRight(r) => {
                GraphPattern::Union(Box::new(acc), Box::new(translate_group(r)?))
            }
            Frame::MinusRight(r) => {
                GraphPattern::Minus(Box::new(acc), Box::new(translate_group(r)?))
            }
            Frame::OptionalRight { right, filter } => GraphPattern::LeftJoin {
                left: Box::new(acc),
                right: Box::new(translate_group(right)?),
                expr: filter.as_ref().map(translate_expr).transpose()?,
            },
        };
    }
    Ok(acc)
}

/// 脊柱底（非脊柱节点）翻译：Bgp/Graph/Values/Subquery/Group/Service/Sequence 臂
/// （递归有界——组嵌套/子查询 parser 已封顶；Sequence 分部各自经 translate_group
/// 迭代化入口，本层不再加深）
/// 项位 Reified 脱糖（批 Q1 / ADR-Q2）：Reified(m) → 主 reifier 项 + reifies 约束项
/// `r rdf:reifies <<( m' )>>`（成员内嵌 Reified/TripleTerm 递归；fresh 名 `__rena`
/// 前缀 = 批 J M-1 `__` 保留命名空间，用户查询不可达）；匹配语义 = reifier join
///（pattern-01 锚）。
/// 批 Q1b T3（ADR-Q1b-1，pattern-08 锚）：trail 语义镜像数据面——显式 Reifier(r)
/// 时**单约束** `r' reifies <<(m')>>` 且项位值 = 首 Reifier（旧双重发射附加 fresh
/// 存在性约束，多 reifies 边数据上笛卡儿过产 5v1；旧 trail 臂误用未脱糖成员一并
/// 修复）；无 trail → fresh 补约束；Block 挂最近 reifier（`__rena_blk_` 占位替换）。
fn desugar_reified(
    t: &crate::ast::TermPat,
    out: &mut Vec<crate::ast::TriplePat>,
    counter: &mut usize,
) -> crate::ast::TermPat {
    use crate::ast::{PredicatePat, TermPat, TriplePat, TripleTermPat};
    match t {
        TermPat::Reified(m) => {
            let ms = desugar_reified(&m.s, out, counter);
            let mp = desugar_reified(&m.p, out, counter);
            let mo = desugar_reified(&m.o, out, counter);
            let mk_tt = || {
                TermPat::TripleTerm(Box::new(TripleTermPat {
                    s: ms.clone(),
                    p: mp.clone(),
                    o: mo.clone(),
                }))
            };
            let push_reifies = |out: &mut Vec<TriplePat>, r: TermPat| {
                out.push(TriplePat {
                    s: r,
                    p: PredicatePat::Iri(
                        "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies".to_string(),
                    ),
                    o: mk_tt(),
                });
            };
            let mut primary: Option<TermPat> = None;
            let mut recent: Option<TermPat> = None;
            for t in &m.trail {
                match t {
                    crate::ast::ReifiedTrail::Reifier(r) => {
                        let rd = desugar_reified(r, out, counter);
                        push_reifies(out, rd.clone());
                        if primary.is_none() {
                            primary = Some(rd.clone());
                        }
                        recent = Some(rd);
                    }
                    crate::ast::ReifiedTrail::Block(block_pats) => {
                        let host = match &recent {
                            Some(r) => r.clone(),
                            None => {
                                let f = TermPat::Var(format!("__rena_reif_{counter}"));
                                *counter += 1;
                                push_reifies(out, f.clone());
                                if primary.is_none() {
                                    primary = Some(f.clone());
                                }
                                recent = Some(f.clone());
                                f
                            }
                        };
                        for bp in block_pats {
                            let bs = match &bp.s {
                                TermPat::Var(v) if v.starts_with("__rena_blk_") => host.clone(),
                                other => other.clone(),
                            };
                            out.push(TriplePat {
                                s: bs,
                                p: bp.p.clone(),
                                o: bp.o.clone(),
                            });
                        }
                    }
                }
            }
            match primary {
                Some(r) => r,
                None => {
                    let f = TermPat::Var(format!("__rena_reif_{counter}"));
                    *counter += 1;
                    push_reifies(out, f.clone());
                    f
                }
            }
        }
        TermPat::TripleTerm(tt) => {
            let ms = desugar_reified(&tt.s, out, counter);
            let mp = desugar_reified(&tt.p, out, counter);
            let mo = desugar_reified(&tt.o, out, counter);
            TermPat::TripleTerm(Box::new(TripleTermPat {
                s: ms,
                p: mp,
                o: mo,
            }))
        }
        _ => t.clone(),
    }
}

fn translate_group_leaf(g: &GroupGraphPattern) -> Result<GraphPattern, QueryError> {
    match g {
        GroupGraphPattern::Bgp(pats) => {
            if pats.is_empty() {
                Ok(GraphPattern::Empty)
            } else {
                // 批 Q1（ADR-Q2）：BGP Reified 项位脱糖后翻译
                let mut desugared: Vec<crate::ast::TriplePat> = Vec::with_capacity(pats.len());
                let mut counter = 0usize;
                for tp in pats {
                    let s = desugar_reified(&tp.s, &mut desugared, &mut counter);
                    let o = desugar_reified(&tp.o, &mut desugared, &mut counter);
                    desugared.push(crate::ast::TriplePat {
                        s,
                        p: tp.p.clone(),
                        o,
                    });
                }
                Ok(GraphPattern::Bgp(
                    desugared.iter().map(translate_triple).collect(),
                ))
            }
        }
        GroupGraphPattern::Graph { graph, inner } => {
            let graph = match graph {
                GraphRef::Default => GraphName::Default,
                GraphRef::Named(iri) => GraphName::Named(nn(iri)),
                GraphRef::Variable(v) => GraphName::Variable(Variable(v.clone())),
            };
            Ok(GraphPattern::Graph {
                graph,
                inner: Box::new(translate_group(inner)?),
            })
        }
        GroupGraphPattern::Values { vars, rows } => {
            let vars = vars.iter().map(|s| Variable(s.clone())).collect();
            let rows = rows
                .iter()
                .map(|r| r.iter().map(translate_term_opt).collect())
                .collect();
            Ok(GraphPattern::Values { vars, rows })
        }
        GroupGraphPattern::Subquery { query, projection } => {
            let inner_alg = translate(query)?;
            Ok(GraphPattern::Subquery {
                algebra: Box::new(inner_alg.pattern),
                projection: projection.iter().map(|s| Variable(s.clone())).collect(),
            })
        }
        GroupGraphPattern::Group {
            inner,
            group_vars,
            aggregations,
        } => Ok(GraphPattern::Group {
            inner: Box::new(translate_group(inner)?),
            group_vars: group_vars.iter().map(|s| Variable(s.clone())).collect(),
            aggregations: aggregations
                .iter()
                .map(|(v, a)| translate_agg(a).map(|agg| (Variable(v.clone()), agg)))
                .collect::<Result<_, _>>()?,
        }),
        GroupGraphPattern::Service {
            silent,
            endpoint,
            inner,
        } => Ok(GraphPattern::Service {
            silent: *silent,
            endpoint: endpoint.clone(),
            inner: Box::new(translate_group(inner)?),
        }),
        GroupGraphPattern::Sequence(parts) => {
            // 多组按序 join：fold 为 Bgp 连接（v1 简化；T4 执行器处理 BGP 序列）
            let mut iter = parts.iter();
            let first = iter
                .next()
                .ok_or_else(|| QueryError::Parse("empty sequence".into()))?;
            let mut acc = translate_group(first)?;
            for p in iter {
                let next = translate_group(p)?;
                // 双 Bgp 直接拼接；否则用 Join 占位（与 OPTIONAL 的 LeftJoin 类型可区分，
                // 执行器按 Join 语义执行 Sequence，不会错误保留左侧未匹配行）
                acc = match (acc, next) {
                    (GraphPattern::Bgp(mut a), GraphPattern::Bgp(b)) => {
                        a.extend(b);
                        GraphPattern::Bgp(a)
                    }
                    (a, b) => GraphPattern::Join(Box::new(a), Box::new(b)),
                };
            }
            Ok(acc)
        }
        // 脊柱五形态不可达（translate_group 已展开）；递归等价性防御
        GroupGraphPattern::Bind { .. }
        | GroupGraphPattern::Filter { .. }
        | GroupGraphPattern::Union { .. }
        | GroupGraphPattern::Minus { .. }
        | GroupGraphPattern::Optional { .. } => translate_group(g),
    }
}

fn translate_triple(t: &TriplePat) -> TriplePattern {
    TriplePattern {
        s: t.s.clone(),
        p: t.p.clone(),
        o: t.o.clone(),
    }
}

fn translate_expr(e: &Expr) -> Result<AlgExpr, QueryError> {
    let tr = |e: &Expr| translate_expr(e).map(Box::new);
    Ok(match e {
        Expr::Variable(v) => AlgExpr::Variable(Variable(v.clone())),
        Expr::Term(t) => AlgExpr::Term(t.clone()),
        Expr::And(a, b) => AlgExpr::And(tr(a)?, tr(b)?),
        Expr::Or(a, b) => AlgExpr::Or(tr(a)?, tr(b)?),
        Expr::Not(a) => AlgExpr::Not(tr(a)?),
        Expr::Eq(a, b) => AlgExpr::Eq(tr(a)?, tr(b)?),
        Expr::Ne(a, b) => AlgExpr::Ne(tr(a)?, tr(b)?),
        Expr::Lt(a, b) => AlgExpr::Lt(tr(a)?, tr(b)?),
        Expr::Le(a, b) => AlgExpr::Le(tr(a)?, tr(b)?),
        Expr::Gt(a, b) => AlgExpr::Gt(tr(a)?, tr(b)?),
        Expr::Ge(a, b) => AlgExpr::Ge(tr(a)?, tr(b)?),
        Expr::Add(a, b) => AlgExpr::Add(tr(a)?, tr(b)?),
        Expr::Sub(a, b) => AlgExpr::Sub(tr(a)?, tr(b)?),
        Expr::Mul(a, b) => AlgExpr::Mul(tr(a)?, tr(b)?),
        Expr::Div(a, b) => AlgExpr::Div(tr(a)?, tr(b)?),
        Expr::FunctionCall { iri, args } => AlgExpr::FunctionCall {
            iri: nn(iri),
            args: args.iter().map(translate_expr).collect::<Result<_, _>>()?,
        },
        // EXISTS/NOT EXISTS 内嵌图模式递归翻译；失败向上传播，拒绝静默兜底为 Empty
        // （`EXISTS(Empty)` 恒真、`NOT EXISTS(Empty)` 恒假，会把解析错误变成错误结果）
        Expr::Exists(p) => AlgExpr::Exists(Box::new(translate_group(p)?)),
        Expr::NotExists(p) => AlgExpr::NotExists(Box::new(translate_group(p)?)),
    })
}

fn translate_agg(a: &AggExpr) -> Result<AlgAgg, QueryError> {
    let tr = |e: &Expr| translate_expr(e).map(Box::new);
    Ok(match a {
        AggExpr::Count { distinct, expr } => AlgAgg::Count {
            distinct: *distinct,
            expr: expr.as_ref().map(|e| tr(e)).transpose()?,
        },
        AggExpr::Sum { distinct, expr } => AlgAgg::Sum {
            distinct: *distinct,
            expr: tr(expr)?,
        },
        AggExpr::Min { distinct, expr } => AlgAgg::Min {
            distinct: *distinct,
            expr: tr(expr)?,
        },
        AggExpr::Max { distinct, expr } => AlgAgg::Max {
            distinct: *distinct,
            expr: tr(expr)?,
        },
        AggExpr::Avg { distinct, expr } => AlgAgg::Avg {
            distinct: *distinct,
            expr: tr(expr)?,
        },
        AggExpr::GroupConcat {
            distinct,
            expr,
            separator,
        } => AlgAgg::GroupConcat {
            distinct: *distinct,
            expr: tr(expr)?,
            separator: separator.clone(),
        },
        AggExpr::Sample { distinct, expr } => AlgAgg::Sample {
            distinct: *distinct,
            expr: tr(expr)?,
        },
    })
}

/// VALUES 行项：Iri/Literal 转 Term，其余（变量/bnode）为 None 占位
fn translate_term_opt(t: &Option<TermPat>) -> Option<Term> {
    t.as_ref().and_then(|tp| match tp {
        TermPat::Iri(s) => Some(Term::NamedNode(nn(s))),
        TermPat::Literal(lex, dt, lang, dir) => Some(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        // 批 Q1b T3（ADR-Q1b-2）：VALUES 位 triple term ground 落地（expr-02/
        // triple-on-triple-terms/basic-8 锚——旧 `_ => None` 静默 UNDEF 致 join
        // 失约束笛卡儿 4×5=20）；成员变量/Reified 由 parser 数据位拒收，此臂防御
        TermPat::TripleTerm(tt) => {
            let g = |m: &TermPat| translate_term_opt(&Some(m.clone()));
            let p = match &tt.p {
                TermPat::Iri(s) => nn(s),
                _ => return None,
            };
            Some(Term::Triple(std::sync::Arc::new(
                rena_rdf::triple_term::TripleTerm::new(g(&tt.s)?, p, g(&tt.o)?),
            )))
        }
        _ => None,
    })
}

/// 解决方案修饰器外裹（SPARQL 1.1 §18.2.5 规范序）：
/// OrderBy（最内）→ Project → Distinct/Reduced → Slice（最外）。
///
/// Distinct/Reduced 语义唯一载体为算子（`QueryForm::Select` 的 distinct/reduced
/// 标志位仍保留，供结果序列化使用），子查询经此函数外裹后 DISTINCT 不再丢失。
fn wrap_modifiers(pattern: GraphPattern, q: &Query) -> Result<GraphPattern, QueryError> {
    // 1. OrderBy（最内）
    let p = if !q.order_by.is_empty() {
        GraphPattern::OrderBy {
            inner: Box::new(pattern),
            conditions: q
                .order_by
                .iter()
                .map(|(e, asc)| translate_expr(e).map(|ae| (ae, *asc)))
                .collect::<Result<_, _>>()?,
        }
    } else {
        pattern
    };
    // 2. Project（SELECT 投影）
    let p = match &q.form {
        QueryForm::Select { projection, .. }
            // 显式投影（非空、非 `*`）才外裹 Project
            if !projection.is_empty() && projection.as_slice() != ["*"] =>
        {
            GraphPattern::Project {
                inner: Box::new(p),
                projection: projection.iter().map(|s| Variable(s.clone())).collect(),
            }
        }
        QueryForm::Select { .. } => {
            // 批 Q1b T3（ADR-Q1b-3）：`SELECT *` 同裹 Project——投影 = 在域用户
            // 变量（`__` 内部保留命名空间滤除：批 J M-1 用户面不可构造；脱糖
            // fresh 变量 __rena_reif_N 等经 BGP join 入行，basic-4/pattern-1 族
            // 13 条 SELECT * 泄漏锚）。OrderBy 在 Project 内层（§18.2.5 规范序
            // 保持），非投影变量排序不受影响。
            GraphPattern::Project {
                inner: Box::new(p),
                projection: q
                    .in_scope_vars()
                    .into_iter()
                    .filter(|v| !v.starts_with("__"))
                    .map(Variable)
                    .collect(),
            }
        }
        _ => p,
    };
    // 3. Distinct / Reduced（distinct 优先；二者互斥，parser 保证不会同时置位）
    let p = match &q.form {
        QueryForm::Select { distinct: true, .. } => GraphPattern::Distinct(Box::new(p)),
        QueryForm::Select { reduced: true, .. } => GraphPattern::Reduced(Box::new(p)),
        _ => p,
    };
    // 4. Slice（最外）
    let p = match (q.offset, q.limit) {
        (Some(start), Some(len)) => GraphPattern::Slice {
            inner: Box::new(p),
            start,
            length: Some(len),
        },
        (Some(start), None) => GraphPattern::Slice {
            inner: Box::new(p),
            start,
            length: None,
        },
        (None, Some(len)) => GraphPattern::Slice {
            inner: Box::new(p),
            start: 0,
            length: Some(len),
        },
        _ => p,
    };
    Ok(p)
}

fn translate_dataset(d: &DatasetClause) -> AlgDataset {
    AlgDataset {
        default: d.default.iter().map(|s| nn(s)).collect(),
        named: d.named.iter().map(|s| nn(s)).collect(),
    }
}

/// 便捷构造 NamedNode（rena-rdf 的 `NamedNode::new` 直接返回 Self，非 Result）
fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}
