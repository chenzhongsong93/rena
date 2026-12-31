//! prebound 查询静态 lint（批 N T3，Debt #14，评审 I-1 规则表定版）
//!
//! SHACL-SPARQL（§6.4.1 pre-binding 代入语义）对查询形态的静态约束——命中即
//! 拒（调用侧映射 sht:Failure / 400）：
//! ① Minus（代入使变量消失 → 共享变量分析空交语义丢失，T1 双审 A 探针实证）；
//! ② Values（substitute 不代入绑定位置变量，v1 近似面）；
//! ③ Service（联邦面 v1 mock，套件 unsupported-sparql-003 实证）；
//! ④ 子查询投影未显式含 `$this`（含 `SELECT *`——unsupported-004/pre-binding-006
//!    实证；T4 校准收窄为仅 $this：pre-binding-007 实证投影 $this 即过，其余
//!    prebound 变量套件无用例背书）；
//! ⑤ BIND/投影 AS 重绑定 prebound 变量（unsupported-005/006 实证——重绑定
//!    破坏 pre-binding 与结果映射）。**批 R T6 收窄（ADR-R10）**：删「保留输出
//!    变量 `?value`」毛边——SELECT 约束/validator 形态 $value 本非预绑（§6.4.1
//!    实读定案），合法计算型 `BIND(... AS ?value)` 须放行（SHACL 1.2
//!    sparql/functions 三例实证）；`value ∈ pb` 时（ASK validator 预绑面，
//!    unsupported-006）仍拒。
//!
//! 与 SHACL 的耦合度说明：规则面即 §6.4.1 约束 + W3C 套件期望形态；rena-sparql
//! 侧落点是「prebound 代入机制的合法形态集」，无 SHACL 类型依赖。

use crate::algebra::{Expr, GraphPattern};
use std::collections::HashSet;

/// prebound 查询静态 lint：Ok(()) = 合法形态；Err(原因) = 拒绝（Failure 语义）
pub fn lint_prebound_query(
    p: &GraphPattern,
    prebound_vars: &HashSet<String>,
) -> Result<(), String> {
    walk(p, prebound_vars)
}

fn walk(p: &GraphPattern, pb: &HashSet<String>) -> Result<(), String> {
    match p {
        GraphPattern::Minus(_, _) => {
            Err("MINUS 不支持 prebound 代入（unsupported-sparql-001）".into())
        }
        GraphPattern::Values { .. } => {
            Err("VALUES 不支持 prebound 代入（unsupported-sparql-002）".into())
        }
        GraphPattern::Service { .. } => {
            Err("SERVICE 不支持 prebound 代入（unsupported-sparql-003）".into())
        }
        GraphPattern::Subquery {
            algebra,
            projection,
        } => {
            // ④ 子查询必须显式投影 $this（实证校准定版：unsupported-004 =
            // 未投影 $this → Failure；pre-binding-006 = SELECT * → Failure；
            // pre-binding-007 = 投影 $this → 通过。其余 prebound 变量套件无
            // 用例背书，不扩展）
            if projection.iter().any(|v| v.0 == "*") {
                return Err("子查询 SELECT * 不支持 prebound 代入（pre-binding-006）".into());
            }
            if pb.contains("this") && !projection.iter().any(|pv| pv.0 == "this") {
                return Err("子查询投影未含 prebound 变量 $this（unsupported-sparql-004）".into());
            }
            walk(algebra, pb)
        }
        GraphPattern::Extend { inner, var, expr } => {
            walk_expr(expr, pb)?;
            // ⑤ BIND/AS 重绑定 prebound 变量（批 R T6 收窄：?value 毛边删除——
            // value ∈ pb 时本臂 pb.contains 自然命中，unsupported-006 锚保持）
            if pb.contains(&var.0) {
                return Err(format!(
                    "BIND/AS 重绑定保留变量 ?{}（unsupported-sparql-005/006）",
                    var.0
                ));
            }
            walk(inner, pb)
        }
        // 透明容器递归（表达式面下沉——双审 A I-1：Filter/Extend/LeftJoin/
        // OrderBy/Group 表达式内的 Exists/NotExists 内嵌模式同样可藏
        // Minus/Values/Service/子查询，不下沉则规则①~④ 经 EXISTS 后门绕过）
        GraphPattern::Filter { inner, expr } => {
            walk_expr(expr, pb)?;
            walk(inner, pb)
        }
        GraphPattern::Join(l, r)
        | GraphPattern::Union(l, r)
        | GraphPattern::SemiJoin { left: l, right: r }
        | GraphPattern::AntiJoin { left: l, right: r } => walk(l, pb).and_then(|_| walk(r, pb)),
        GraphPattern::LeftJoin {
            left, right, expr, ..
        } => {
            if let Some(e) = expr {
                walk_expr(e, pb)?;
            }
            walk(left, pb).and_then(|_| walk(right, pb))
        }
        GraphPattern::Graph { inner, .. } => walk(inner, pb),
        GraphPattern::Project { inner, .. } => walk(inner, pb),
        GraphPattern::Distinct(inner) | GraphPattern::Reduced(inner) => walk(inner, pb),
        GraphPattern::OrderBy {
            inner, conditions, ..
        } => {
            for (e, _) in conditions {
                walk_expr(e, pb)?;
            }
            walk(inner, pb)
        }
        GraphPattern::Slice { inner, .. } => walk(inner, pb),
        GraphPattern::Group {
            inner,
            aggregations,
            ..
        } => {
            for (out_var, agg) in aggregations {
                // 深审 M-1：聚合 AS 别名不经 Extend——输出变量名 ∩ pb
                // 同样构成保留变量重绑定（规则⑤同族收口；批 R T6 同收窄）
                if pb.contains(&out_var.0) {
                    return Err(format!(
                        "聚合投影 AS 重绑定保留变量 ?{}（规则⑤同族，深审 M-1）",
                        out_var.0
                    ));
                }
                match agg {
                    crate::algebra::AggExpr::Count { expr: Some(e), .. } => walk_expr(e, pb)?,
                    crate::algebra::AggExpr::Sum { expr, .. }
                    | crate::algebra::AggExpr::Avg { expr, .. }
                    | crate::algebra::AggExpr::Min { expr, .. }
                    | crate::algebra::AggExpr::Max { expr, .. }
                    | crate::algebra::AggExpr::Sample { expr, .. }
                    | crate::algebra::AggExpr::GroupConcat { expr, .. } => walk_expr(expr, pb)?,
                    _ => {}
                }
            }
            walk(inner, pb)
        }
        // 叶（Bgp/Path/Empty）无拒面
        _ => Ok(()),
    }
}

/// 表达式面下沉（双审 A I-1）：Exists/NotExists 内嵌模式递归 lint
fn walk_expr(e: &Expr, pb: &HashSet<String>) -> Result<(), String> {
    match e {
        Expr::Exists(p) | Expr::NotExists(p) => walk(p, pb),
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
        | Expr::Div(a, b) => walk_expr(a, pb).and_then(|_| walk_expr(b, pb)),
        Expr::Not(a) => walk_expr(a, pb),
        Expr::FunctionCall { args, .. } => args.iter().try_for_each(|a| walk_expr(a, pb)),
        _ => Ok(()),
    }
}
