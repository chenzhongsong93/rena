//! pass 3：push_filters（结构收尾清理；实际通用代数 FILTER/VALUES 下推已由
//! `optimize::rewrite::distribute` 承担——Issue `#145`）。
//!
//! 批 K T1（ADR-K1，Debt #56 根治）：左深脊柱迭代化（含 `SemiJoin`/`AntiJoin` 脊柱）。

use crate::algebra::{Expr, GraphPattern};

pub fn run(p: GraphPattern) -> GraphPattern {
    enum Frame {
        Filter(Expr),
        LeftJoinRight {
            right: GraphPattern,
            expr: Option<Expr>,
        },
        UnionRight(GraphPattern),
        SemiJoinRight {
            right: GraphPattern,
            anti: bool,
        },
    }
    let mut spine: Vec<Frame> = Vec::new();
    let mut tail = p;
    let leaf = loop {
        tail = match tail {
            GraphPattern::Filter { expr, inner } => {
                spine.push(Frame::Filter(expr));
                *inner
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                // 右支递归有界（braced 组嵌套 parser 封顶），下行时先完成整理
                spine.push(Frame::LeftJoinRight {
                    right: run(*right),
                    expr,
                });
                *left
            }
            GraphPattern::Union(l, r) => {
                spine.push(Frame::UnionRight(run(*r)));
                *l
            }
            GraphPattern::SemiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight {
                    right: run(*right),
                    anti: false,
                });
                *left
            }
            GraphPattern::AntiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight {
                    right: run(*right),
                    anti: true,
                });
                *left
            }
            other => break other,
        };
    };
    let mut acc = run_leaf(leaf);
    for f in spine.into_iter().rev() {
        acc = match f {
            Frame::Filter(expr) => push_into(expr, acc),
            Frame::LeftJoinRight { right, expr } => GraphPattern::LeftJoin {
                left: Box::new(acc),
                right: Box::new(right),
                expr,
            },
            Frame::UnionRight(r) => GraphPattern::Union(Box::new(acc), Box::new(r)),
            Frame::SemiJoinRight { right, anti } => {
                if anti {
                    GraphPattern::AntiJoin {
                        left: Box::new(acc),
                        right: Box::new(right),
                    }
                } else {
                    GraphPattern::SemiJoin {
                        left: Box::new(acc),
                        right: Box::new(right),
                    }
                }
            }
        };
    }
    acc
}

/// 脊柱底（非脊柱节点）：原 push_filters 其余臂（Project/Distinct/Reduced
/// 递归有界——查询级修饰节点仅经子查询嵌套产链，parser 封顶）
fn run_leaf(p: GraphPattern) -> GraphPattern {
    match p {
        GraphPattern::Project { inner, projection } => GraphPattern::Project {
            inner: Box::new(run(*inner)),
            projection,
        },
        GraphPattern::Distinct(inner) => GraphPattern::Distinct(Box::new(run(*inner))),
        GraphPattern::Reduced(inner) => GraphPattern::Reduced(Box::new(run(*inner))),
        other => other,
    }
}

/// Filter 包裹已整理的 inner（v1 简化：不真正下沉，留 v2 推到变量绑定点）
fn push_into(expr: Expr, inner: GraphPattern) -> GraphPattern {
    GraphPattern::Filter {
        expr,
        inner: Box::new(inner),
    }
}
