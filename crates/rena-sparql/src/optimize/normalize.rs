//! pass 1：normalize（恒等化简：空 BGP 消除，递归下推各算子）
//!
//! 空 BGP（`{}`）翻译为 `Bgp([])`，此处消除为 `Empty` 算子，避免执行器
//! 对无意义空扫描分支的处理；FILTER(true) 移除与自环重写留 v2。
//!
//! 批 K T1（ADR-K1，Debt #56 根治）：左深脊柱迭代化——Filter/LeftJoin-left/
//! Union-left/Minus-left/Join-left 五形态 while-let 下行收 owned 帧 +
//! 脊柱底 `run_leaf` 处理（递归有界）+ `.rev()` 自底向上重建，与递归版逐层
//! 同构（右支在下行时即完成 normalize，帧仅持有其产物）。

use crate::algebra::{Expr, GraphPattern};

pub fn run(p: GraphPattern) -> GraphPattern {
    enum Frame {
        Filter(Expr),
        LeftJoinRight {
            right: GraphPattern,
            expr: Option<Expr>,
        },
        UnionRight(GraphPattern),
        MinusRight(GraphPattern),
        JoinRight(GraphPattern),
        SemiJoinRight(GraphPattern),
        AntiJoinRight(GraphPattern),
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
                // 右支递归有界（braced 组嵌套 parser 封顶），下行时先完成 normalize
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
            GraphPattern::Minus(l, r) => {
                spine.push(Frame::MinusRight(run(*r)));
                *l
            }
            GraphPattern::Join(l, r) => {
                spine.push(Frame::JoinRight(run(*r)));
                *l
            }
            GraphPattern::SemiJoin { left, right } => {
                spine.push(Frame::SemiJoinRight(run(*right)));
                *left
            }
            GraphPattern::AntiJoin { left, right } => {
                spine.push(Frame::AntiJoinRight(run(*right)));
                *left
            }
            other => break other,
        };
    };
    let mut acc = run_leaf(leaf);
    for f in spine.into_iter().rev() {
        acc = match f {
            Frame::Filter(expr) => GraphPattern::Filter {
                expr,
                inner: Box::new(acc),
            },
            Frame::LeftJoinRight { right, expr } => GraphPattern::LeftJoin {
                left: Box::new(acc),
                right: Box::new(right),
                expr,
            },
            Frame::UnionRight(r) => GraphPattern::Union(Box::new(acc), Box::new(r)),
            Frame::MinusRight(r) => GraphPattern::Minus(Box::new(acc), Box::new(r)),
            Frame::JoinRight(r) => GraphPattern::Join(Box::new(acc), Box::new(r)),
            Frame::SemiJoinRight(r) => GraphPattern::SemiJoin {
                left: Box::new(acc),
                right: Box::new(r),
            },
            Frame::AntiJoinRight(r) => GraphPattern::AntiJoin {
                left: Box::new(acc),
                right: Box::new(r),
            },
        };
    }
    acc
}

/// 脊柱底（非脊柱节点）：原 normalize 其余臂（Project/Distinct/Reduced 递归
/// 有界——查询级修饰节点仅经子查询嵌套产链，parser 封顶）
fn run_leaf(p: GraphPattern) -> GraphPattern {
    match p {
        GraphPattern::Bgp(pats) => {
            if pats.is_empty() {
                GraphPattern::Empty
            } else {
                GraphPattern::Bgp(pats)
            }
        }
        GraphPattern::Project { inner, projection } => GraphPattern::Project {
            inner: Box::new(run(*inner)),
            projection,
        },
        GraphPattern::Distinct(inner) => GraphPattern::Distinct(Box::new(run(*inner))),
        GraphPattern::Reduced(inner) => GraphPattern::Reduced(Box::new(run(*inner))),
        other => other,
    }
}
