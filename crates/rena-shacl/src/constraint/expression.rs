//! expression 族（SHACL 1.2，批 R T5，ADR-R6）：约束位 sh:expression /
//! sh:nodeByExpression——表达式以值节点为 focus 求值：
//! - sh:expression：结果须含真值字面量（true），否则值违例（sourceConstraint =
//!   表达式项本身；expression-001/node-expr 约束位形态实证）
//! - sh:nodeByExpression：结果节点逐个解释为形状，值节点须对每个派生形状 conform，
//!   否则值违例（sourceConstraint = 派生形状节点；nodeByExpression-001 实证）；
//!   派生形状未解析 → 引擎级失败 fail-closed（cx.failure → validate Err），不静默跳过
//!
//! 跨边界递归护栏：表达式求值可经 conformsToShape 回到引擎校验，引擎校验又可经
//! 本族回到表达式求值——eval_node_expr_seeded 以 EvalCx.expr_depth+1 种子化接力，
//! 与表达式自递归共享 MAX_EXPR_DEPTH 预算（军规「递归必护栏」）

use super::{Constraint, ConstraintInput};
use crate::engine::{conforms_to, EvalCx};
use crate::nodeexpr::{eval_node_expr_seeded, Scope};
use crate::report::ValidationResult;
use crate::shape::{term_key, xsd_nn};
use rena_rdf::term::Term;
use std::collections::HashMap;

fn is_strict_bool_true(t: &Term) -> bool {
    matches!(
        t,
        Term::Literal(l)
            if l.datatype.as_ref().is_some_and(|d| *d == xsd_nn("boolean"))
                && (l.lexical == "true" || l.lexical == "1")
    )
}

/// expression 族求值分派
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out: Vec<ValidationResult> = Vec::new();
    match c {
        Constraint::Expression(expr) => {
            for v in input.value_nodes {
                let mut vars = HashMap::new();
                vars.insert("value".to_string(), vec![v.clone()]);
                let scope = Scope {
                    focus: Some(input.focus.clone()),
                    vars,
                };
                match eval_node_expr_seeded(
                    expr,
                    cx.data,
                    cx.shapes,
                    cx.shapes.raw_quads(),
                    &scope,
                    cx.sparql,
                    cx.expr_depth + 1,
                ) {
                    Ok(nodes) => {
                        // 结果须恰为单值 xsd:boolean true（expression-003：(true true) 违例）
                        if !(nodes.len() == 1 && is_strict_bool_true(&nodes[0])) {
                            let mut r = ValidationResult::for_shape(
                                input.shape,
                                input.focus,
                                Some(v.clone()),
                                c.component(),
                            );
                            r.source_constraint = Some(expr.clone());
                            out.push(r);
                        }
                    }
                    // 表达式求值失败 → 引擎级失败 fail-closed（不静默当违例/合规）
                    Err(e) => {
                        cx.failure = Some(format!("sh:expression 求值失败（fail-closed）: {e}"));
                        return out;
                    }
                }
            }
        }
        Constraint::NodeByExpression(expr) => {
            for v in input.value_nodes {
                let scope = Scope {
                    focus: Some(v.clone()),
                    vars: Default::default(),
                };
                let derived = match eval_node_expr_seeded(
                    expr,
                    cx.data,
                    cx.shapes,
                    cx.shapes.raw_quads(),
                    &scope,
                    cx.sparql,
                    cx.expr_depth + 1,
                ) {
                    Ok(nodes) => nodes,
                    Err(e) => {
                        cx.failure =
                            Some(format!("sh:nodeByExpression 求值失败（fail-closed）: {e}"));
                        return out;
                    }
                };
                for ds in derived {
                    // 派生形状须已注册；未解析 → fail-closed（nodeByExpression 语义
                    // 把结果当形状用，静默跳过 = 校验漏洞）
                    if cx.shapes.get(&ds).is_none() {
                        cx.failure = Some(format!(
                            "sh:nodeByExpression 派生形状未解析（fail-closed）: {}",
                            term_key(&ds)
                        ));
                        return out;
                    }
                    if !conforms_to(v, &ds, None, cx) {
                        let mut r = ValidationResult::for_shape(
                            input.shape,
                            input.focus,
                            Some(v.clone()),
                            c.component(),
                        );
                        r.source_constraint = Some(ds.clone());
                        out.push(r);
                    }
                }
            }
        }
        _ => unreachable!("expression 族分派臂之外的组件（eval_constraint 分派不变量）"),
    }
    out
}
