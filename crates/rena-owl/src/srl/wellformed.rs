//! SPARQL 1.2 RL 良构性检查（对齐 W3C sparql12-rl WD 2026-11-26）
//!
//! 实现规范的 `inScope` 与 `inUse` 变量安全分析：
//! - 初始 `inScope = ∅`, `inUse = ∅`；
//! - `Triples`: 出现的全部变量（含嵌套 `TripleTerm`、`Reified`、`Collection`、`BNodePlist`、
//!   注解与 reifier）不得落入 `inUse \ inScope`，并将全部出现变量并入 `inScope` 与 `inUse`；
//! - `Filter`: 表达式变量 ⊆ `inScope`；
//! - `Assign` (`SET`): 表达式变量 ⊆ `inScope` 且目标变量 ∉ `inUse`，之后并入 `inScope` 与 `inUse`；
//! - `Not`: 以 `(inScope, inUse)` 副本检查内层基本体（`Triples`/`Filter`），完成后外层
//!   `inScope` 不变，外层 `inUse` 并入内层产出的 `inUse_end`（防止 NOT 局部变量泄漏或被后续重绑）；
//! - `Group`: 分组键 `K` 不得在 `inUse \ inScope`；内层模式以 `(inScope ∩ K, inUse)` 检查
//!   （`Triples`/`Filter`/`Assign`），要求 `K ⊆ inScope_P_end`；每个聚合赋值参数变量（若非 `*`）
//!   ∈ `inScope_P_end`，目标变量 ∉ `inUse_P_end` 且块内目标变量互异；完成后外层
//!   `inScope := inScope ∪ K ∪ agg_targets`，`inUse := inUse_P_end ∪ K ∪ agg_targets`；
//! - 头模板变量 ⊆ 最终 `inScope`。

use super::ast::{AggExpr, BodyBasicElt, BodyElt, Expr, GroupElt, SrlRule, SrlRuleSet, TriplePat};
use crate::error::ReasonerError;
use std::collections::HashSet;

/// 规则集良构性检查（逐规则；首违例即报，fail-closed）
pub fn check_wellformed(rs: &SrlRuleSet) -> Result<(), ReasonerError> {
    for (idx, rule) in rs.rules().enumerate() {
        check_rule(rule, idx)?;
    }
    Ok(())
}

fn check_rule(rule: &SrlRule, idx: usize) -> Result<(), ReasonerError> {
    let label = rule.id.clone().unwrap_or_else(|| format!("#{idx}"));
    let mut in_scope: HashSet<String> = HashSet::new();
    let mut in_use: HashSet<String> = HashSet::new();
    check_sequence(&rule.body, &mut in_scope, &mut in_use, &label)?;
    // 头模板变量 ⊆ V_all (最终 inScope)
    for t in &rule.head {
        let mut vars = Vec::new();
        t.s.collect_vars(&mut vars);
        t.pred.collect_vars(&mut vars);
        t.o.collect_vars(&mut vars);
        for a in &t.anns {
            a.collect_vars(&mut vars);
        }
        for v in vars {
            if !in_scope.contains(&v) {
                return Err(ReasonerError::SrlWellformed(format!(
                    "规则 {label}：头模板变量 ?{v} 未在体序列绑定（inScope 外——wellformed-bad-04 / inuse-bad-04 锚）"
                )));
            }
        }
    }
    Ok(())
}

fn check_triples_step(
    pats: &[TriplePat],
    in_scope: &mut HashSet<String>,
    in_use: &mut HashSet<String>,
    label: &str,
) -> Result<(), ReasonerError> {
    let mut vars = Vec::new();
    for p in pats {
        p.s.collect_vars(&mut vars);
        p.pred.collect_vars(&mut vars);
        p.o.collect_vars(&mut vars);
        for a in &p.anns {
            a.collect_vars(&mut vars);
        }
    }
    for v in &vars {
        if in_use.contains(v) && !in_scope.contains(v) {
            return Err(ReasonerError::SrlWellformed(format!(
                "规则 {label}：三元组模式变量 ?{v} 已在非作用域内使用（inUse \\ inScope 违例）"
            )));
        }
    }
    for v in vars {
        in_scope.insert(v.clone());
        in_use.insert(v);
    }
    Ok(())
}

fn check_filter_step(
    expr: &Expr,
    in_scope: &HashSet<String>,
    label: &str,
) -> Result<(), ReasonerError> {
    let mut vars = Vec::new();
    expr.collect_vars(&mut vars);
    for v in vars {
        if !in_scope.contains(&v) {
            return Err(ReasonerError::SrlWellformed(format!(
                "规则 {label}：FILTER 变量 ?{v} 在该点未在作用域内（inScope 外——wellformed-bad-03 锚）"
            )));
        }
    }
    Ok(())
}

fn check_assign_step(
    var: &str,
    expr: &Expr,
    in_scope: &mut HashSet<String>,
    in_use: &mut HashSet<String>,
    label: &str,
) -> Result<(), ReasonerError> {
    let mut vars = Vec::new();
    expr.collect_vars(&mut vars);
    for v in vars {
        if !in_scope.contains(&v) {
            return Err(ReasonerError::SrlWellformed(format!(
                "规则 {label}：SET 表达式变量 ?{v} 在该点未在作用域内"
            )));
        }
    }
    if in_use.contains(var) {
        return Err(ReasonerError::SrlWellformed(format!(
            "规则 {label}：SET 目标变量 ?{var} 已在使用中（须不在 inUse——wellformed-bad-01/02 锚）"
        )));
    }
    in_scope.insert(var.to_string());
    in_use.insert(var.to_string());
    Ok(())
}

/// 体序列检查（规范 `inScope` / `inUse` 递推）
fn check_sequence(
    body: &[BodyElt],
    in_scope: &mut HashSet<String>,
    in_use: &mut HashSet<String>,
    label: &str,
) -> Result<(), ReasonerError> {
    for elt in body {
        match elt {
            BodyElt::Triples(pats) => check_triples_step(pats, in_scope, in_use, label)?,
            BodyElt::Filter(expr) => check_filter_step(expr, in_scope, label)?,
            BodyElt::Assign { var, expr } => {
                check_assign_step(var, expr, in_scope, in_use, label)?;
            }
            BodyElt::Not { body, .. } => {
                let mut inner_scope = in_scope.clone();
                let mut inner_use = in_use.clone();
                for b in body {
                    match b {
                        BodyBasicElt::Triples(ts) => {
                            check_triples_step(ts, &mut inner_scope, &mut inner_use, label)?;
                        }
                        BodyBasicElt::Filter(e) => check_filter_step(e, &inner_scope, label)?,
                    }
                }
                // NOT 不向外层贡献 inScope，但内层引入变量计入外层 inUse
                in_use.extend(inner_use);
            }
            BodyElt::Group { keys, body, aggs } => {
                let key_set: HashSet<String> = keys.iter().cloned().collect();
                for k in keys {
                    if in_use.contains(k) && !in_scope.contains(k) {
                        return Err(ReasonerError::SrlWellformed(format!(
                            "规则 {label}：GROUP BY 键变量 ?{k} 已在非作用域内使用（inUse \\ inScope 违例）"
                        )));
                    }
                }
                let mut inner_scope: HashSet<String> = in_scope
                    .iter()
                    .filter(|v| key_set.contains(*v))
                    .cloned()
                    .collect();
                let mut inner_use: HashSet<String> = in_use.clone();
                for g in body {
                    match g {
                        GroupElt::Triples(ts) => {
                            check_triples_step(ts, &mut inner_scope, &mut inner_use, label)?;
                        }
                        GroupElt::Filter(e) => check_filter_step(e, &inner_scope, label)?,
                        GroupElt::Assign { var, expr } => {
                            check_assign_step(var, expr, &mut inner_scope, &mut inner_use, label)?;
                        }
                    }
                }
                for k in keys {
                    if !inner_scope.contains(k) {
                        return Err(ReasonerError::SrlWellformed(format!(
                            "规则 {label}：GROUP BY 键变量 ?{k} 未在分组前或分组模式内绑定"
                        )));
                    }
                }
                let mut agg_targets: HashSet<String> = HashSet::new();
                for a in aggs {
                    let arg_var = match &a.agg {
                        AggExpr::Count { arg, .. } => arg.as_deref(),
                        AggExpr::Sum { var } | AggExpr::Min { var } | AggExpr::Max { var } => {
                            Some(var.as_str())
                        }
                    };
                    if let Some(av) = arg_var {
                        if !inner_scope.contains(av) {
                            return Err(ReasonerError::SrlWellformed(format!(
                                "规则 {label}：聚合函数参数变量 ?{av} 未在 GROUP 模式作用域内"
                            )));
                        }
                    }
                    if inner_use.contains(&a.var) || agg_targets.contains(&a.var) {
                        return Err(ReasonerError::SrlWellformed(format!(
                            "规则 {label}：聚合赋值目标变量 ?{} 已在使用中或重复定义",
                            a.var
                        )));
                    }
                    agg_targets.insert(a.var.clone());
                }
                in_scope.extend(key_set.iter().cloned());
                in_scope.extend(agg_targets.iter().cloned());
                in_use.extend(inner_use);
                in_use.extend(key_set);
                in_use.extend(agg_targets);
            }
        }
    }
    Ok(())
}
