//! SHACL-SPARQL 约束/validator 求值（批 N T3，Debt #14，F-SHC-2）
//!
//! 语义锚（22 条套件实读 + 评审并入）：
//! - prebound 种子：$this=focus / $currentShape=当前形状 / $shapesGraph=装配 IRI
//!   （sparql_eval::SHAPES_GRAPH_IRI 常量共享）/ $PATH=属性形状简单谓语 IRI
//!   （大写，评审 I-4）+ 组件参数绑定；
//!   **$value 口径（22 条实读定案）**：SELECT 形态（SPARQLConstraint/SelectValidator）
//!   **不预绑** $value（sparql-001/propertyValidator-select-001 的 ?value 为模式
//!   内绑定——预绑会覆写 BGP 产出面）；ASK validator 预绑 $value（node 形状
//!   =focus；property 形状逐值节点各求值一次——validator-001/optional-001 实证）；
//! - SELECT：每解一行 → 一条违例；sh:value=?value 绑定，**未投影/未绑定回退
//!   focus**（sparql-003 实证，评审 M-1）；sh:resultPath=?path 投影 IRI（无则
//!   属性形状 path）；message = 约束节点 sh:message 直通（M-7：模板不替换、
//!   validator 级不注入）；
//! - ASK（SPARQLAskValidator）：false → 一条违例；
//! - 委托错误（解析/执行/lint 拒绝）→ cx.failure 登记 → validate() 整体 Err
//!   → runner 映射 sht:Failure（ADR-N3）；
//! - 无委托注入 → 忽略 + WARN（每约束节点一次性，ADR-N4 向后兼容）。

use super::{ConstraintInput, ValidatorKind};
use crate::engine::EvalCx;
use crate::report::ValidationResult;
use crate::shape::property_shape::PathExpr;
use crate::shape::{sh, Shape};
use crate::sparql_eval::SHAPES_GRAPH_IRI;
use rena_rdf::term::{Literal, NamedNode, Term};
use std::collections::HashMap;

/// SPARQL 约束求值（eval_constraint 分派入口）
pub(crate) fn eval(
    constraint: &crate::constraint::Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    use crate::constraint::Constraint::*;
    match constraint {
        SparqlSelect {
            node,
            query,
            messages,
            severity,
        } => eval_select_like(
            node,
            &sh("SPARQLConstraintComponent"),
            ValidatorKind::Select,
            query,
            messages,
            severity.as_ref(),
            &[],
            input,
            cx,
        ),
        SparqlComponent {
            component,
            node,
            kind,
            query,
            messages,
            params,
        } => {
            // 深审 M-3：参数变量名与系统保留名冲突 → 跳过该参数 + WARN
            let kept: Vec<(String, Term)> = params
                .iter()
                .filter(|(k, _)| !RESERVED_PREBOUND.contains(&k.as_str()))
                .cloned()
                .collect();
            for (k, _) in params
                .iter()
                .filter(|(k, _)| RESERVED_PREBOUND.contains(&k.as_str()))
            {
                cx.warnings.push(format!(
                    "组件参数变量名 ${k} 与系统保留 prebound 变量冲突，跳过（深审 M-3）"
                ));
            }
            // SHACL 1.2（批 R T6，ADR-R9③）：validator sh:message {?param} 占位
            // 替换为参数绑定值（propertyValidator-select-001 实证：字面量 → 词法）
            let sub_msgs: Vec<Literal> = messages
                .iter()
                .map(|m| substitute_param_placeholders(m, &kept))
                .collect();
            eval_select_like(
                node, component, *kind, query, &sub_msgs, None, &kept, input, cx,
            )
        }
        _ => unreachable!("sparql_based::eval 仅接 SPARQL 变体"),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_select_like(
    source_constraint: &Term,
    component: &NamedNode,
    kind: ValidatorKind,
    query: &str,
    messages: &[Literal],
    severity: Option<&NamedNode>,
    params: &[(String, Term)],
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let Some(evaluator) = cx.sparql else {
        // ADR-N4：无注入 → 忽略 + WARN（每约束节点一次性）
        let key = crate::shape::term_key(source_constraint);
        if !cx.warnings.iter().any(|w| w.contains(&key)) {
            cx.warnings.push(format!(
                "SPARQL 约束未求值（无 SparqlEvaluator 注入，ADR-N4）: {key}"
            ));
        }
        return Vec::new();
    };

    let effective_query = match &input.shape.path {
        Some(p) if !matches!(p, PathExpr::Predicate(_)) => substitute_sparql_path(query, p),
        _ => query.to_string(),
    };
    let query = effective_query.as_str();

    // $value 口径定案（头注）：Select 形态单求值不预绑 $value；Ask 形态
    // node 形状单求值（$value=focus）/ property 形状逐值节点预绑
    let mut out = Vec::new();
    match kind {
        ValidatorKind::Select => {
            let prebound = build_prebound(input.shape, input.focus, None, params);
            let rows = match evaluator.select(cx.data, query, &prebound) {
                Ok(r) => r,
                Err(e) => {
                    cx.failure = Some(format!("SPARQL 约束求值失败: {e}"));
                    return Vec::new();
                }
            };
            // sparql-failure-001 / solution-declared-failure：解行绑定 ?failure = true → EvalError
            for row in &rows {
                if row.get("failure").is_some_and(|t| {
                    matches!(
                        t,
                        Term::Literal(l)
                            if (l.lexical == "true" || l.lexical == "1")
                                && l.datatype
                                    .as_ref()
                                    .is_none_or(|d| *d == crate::shape::xsd_nn("boolean"))
                    )
                }) {
                    cx.failure = Some("SPARQL 约束解行绑定 ?failure=true（fail-closed）".into());
                    return Vec::new();
                }
            }
            // 深审 M-4①：按 max_results 早截断（全量物化行集不再逐行构造
            // 超限条目——截断标注由 push_result 消费侧统一口径）
            for row in rows.iter().take(cx.max_results) {
                out.push(row_to_result(
                    row,
                    source_constraint,
                    component,
                    messages,
                    severity,
                    input,
                ));
            }
        }
        ValidatorKind::Ask => {
            let value_nodes: Vec<Term> = if input.shape.is_property_shape() {
                input.value_nodes.to_vec()
            } else {
                vec![input.focus.clone()]
            };
            for value in value_nodes {
                let prebound = build_prebound(input.shape, input.focus, Some(&value), params);
                match evaluator.ask(cx.data, query, &prebound) {
                    Ok(true) => {}
                    Ok(false) => {
                        out.push(mk_result(
                            source_constraint,
                            component,
                            messages,
                            severity,
                            input,
                            Some(value),
                        ));
                    }
                    Err(e) => {
                        cx.failure = Some(format!("SPARQL ASK validator 求值失败: {e}"));
                        return Vec::new();
                    }
                }
            }
        }
    }
    out
}

/// prebound 种子构造（$this/$currentShape/$shapesGraph/$PATH/$value + 组件参数）
fn build_prebound(
    shape: &Shape,
    focus: &Term,
    value: Option<&Term>,
    params: &[(String, Term)],
) -> HashMap<String, Term> {
    let mut m: HashMap<String, Term> = HashMap::new();
    m.insert("this".to_string(), focus.clone());
    m.insert("currentShape".to_string(), shape.id.clone());
    m.insert(
        "shapesGraph".to_string(),
        Term::NamedNode(NamedNode::new(SHAPES_GRAPH_IRI)),
    );
    // $PATH：属性形状的简单谓语路径（复合路径不预绑——SPARQL 侧无合法 IRI 表达）
    if let Some(PathExpr::Predicate(p)) = &shape.path {
        m.insert("PATH".to_string(), Term::NamedNode(p.clone()));
    }
    if let Some(v) = value {
        m.insert("value".to_string(), v.clone());
    }
    for (k, t) in params {
        m.insert(k.clone(), t.clone());
    }
    m
}

/// 系统保留 prebound 变量名集（§6.4.1；组件参数同名不覆写，深审 M-3）
pub(crate) const RESERVED_PREBOUND: [&str; 5] =
    ["this", "currentShape", "shapesGraph", "PATH", "value"];

/// SELECT 解行 → ValidationResult（M-1：?value 未投影/未绑定回退 focus）
fn row_to_result(
    row: &HashMap<String, Term>,
    source_constraint: &Term,
    component: &NamedNode,
    messages: &[Literal],
    severity: Option<&NamedNode>,
    input: &ConstraintInput,
) -> ValidationResult {
    // resultPath：?path 投影 IRI 优先；无则属性形状 path
    let result_path = match row.get("path") {
        Some(Term::NamedNode(n)) => Some(PathExpr::Predicate(n.clone())),
        _ => input.shape.path.clone(),
    };
    let value = row
        .get("value")
        .cloned()
        .or_else(|| Some(input.focus.clone()));
    // sparql-message-001 / solution-message-priority：解行绑定 ?message 优先于声明 sh:message
    let out_messages = match row.get("message") {
        Some(Term::Literal(l)) => vec![l.clone()],
        _ => messages.to_vec(),
    };
    ValidationResult {
        focus_node: input.focus.clone(),
        result_path,
        value,
        source_shape: input.shape.id.clone(),
        source_constraint_component: component.clone(),
        // 批 R T5：sourceConstraint 字段落地（1.1 sparql/ 期望报告原文实证——
        // sh:sparql 约束节点本身，sparql-001/pre-binding-001 锚）
        source_constraint: Some(source_constraint.clone()),
        detail: Vec::new(),
        // 约束节点级 sh:severity 覆写（批 R T6，ADR-R9①；None = 形状级）
        severity: severity
            .cloned()
            .unwrap_or_else(|| input.shape.severity.clone()),
        messages: out_messages,
    }
}

fn path_to_sparql_syntax(p: &PathExpr) -> String {
    match p {
        PathExpr::Predicate(n) => format!("<{}>", n.0),
        PathExpr::Inverse(inner) => match inner.as_ref() {
            PathExpr::Predicate(n) => format!("^<{}>", n.0),
            other => format!("^({})", path_to_sparql_syntax(other)),
        },
        PathExpr::Sequence(steps) => {
            let parts: Vec<String> = steps.iter().map(path_to_sparql_syntax).collect();
            format!("({})", parts.join("/"))
        }
        PathExpr::Alternative(alts) => {
            let parts: Vec<String> = alts.iter().map(path_to_sparql_syntax).collect();
            format!("({})", parts.join("|"))
        }
        PathExpr::ZeroOrMore(inner) => format!("({})*", path_to_sparql_syntax(inner)),
        PathExpr::OneOrMore(inner) => format!("({})+", path_to_sparql_syntax(inner)),
        PathExpr::ZeroOrOne(inner) => format!("({})?", path_to_sparql_syntax(inner)),
    }
}

/// 将 SPARQL 文本中引号/注释/IRI 之外的 `$PATH` / `?PATH` 词法替换成复合属性路径语法
fn substitute_sparql_path(query: &str, path: &PathExpr) -> String {
    let replacement = path_to_sparql_syntax(path);
    let bytes = query.as_bytes();
    let mut out = String::with_capacity(query.len() + replacement.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // 跳过字符串字面量 / IRI / 注释
        if b == b'"' || b == b'\'' {
            let quote = b;
            let triple = i + 2 < bytes.len() && bytes[i + 1] == quote && bytes[i + 2] == quote;
            let start = i;
            i += if triple { 3 } else { 1 };
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if triple {
                    if i + 2 < bytes.len()
                        && bytes[i] == quote
                        && bytes[i + 1] == quote
                        && bytes[i + 2] == quote
                    {
                        i += 3;
                        break;
                    }
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&query[start..i.min(bytes.len())]);
            continue;
        }
        if b == b'#' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&query[start..i]);
            continue;
        }
        if (b == b'$' || b == b'?') && query[i + 1..].starts_with("PATH") {
            let after = i + 5;
            let boundary_ok = after >= bytes.len()
                || (!bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_');
            if boundary_ok {
                out.push_str(&replacement);
                i = after;
                continue;
            }
        }
        let ch = query[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// ASK false / 违例构造（无 ?value 行语境）
fn mk_result(
    source_constraint: &Term,
    component: &NamedNode,
    messages: &[Literal],
    severity: Option<&NamedNode>,
    input: &ConstraintInput,
    value: Option<Term>,
) -> ValidationResult {
    ValidationResult {
        focus_node: input.focus.clone(),
        result_path: input.shape.path.clone(),
        value,
        source_shape: input.shape.id.clone(),
        source_constraint_component: component.clone(),
        source_constraint: Some(source_constraint.clone()),
        detail: Vec::new(),
        severity: severity
            .cloned()
            .unwrap_or_else(|| input.shape.severity.clone()),
        messages: messages.to_vec(),
    }
}

/// validator message `{?param}` 占位替换（SHACL 1.2，批 R T6，ADR-R9③）：
/// `{?name}` → 参数绑定值（Literal → 词法 / NamedNode → IRI；其余形态不替换）。
/// 替换后字面量继承原 message 的 datatype/lang/dir
fn substitute_param_placeholders(m: &Literal, params: &[(String, Term)]) -> Literal {
    let mut lexical = m.lexical.clone();
    for (name, value) in params {
        let placeholder = format!("{{?{name}}}");
        if !lexical.contains(&placeholder) {
            continue;
        }
        let replacement = match value {
            Term::Literal(l) => l.lexical.clone(),
            Term::NamedNode(n) => n.0.clone(),
            _ => continue,
        };
        lexical = lexical.replace(&placeholder, &replacement);
    }
    if lexical == m.lexical {
        m.clone()
    } else {
        Literal {
            lexical,
            ..m.clone()
        }
    }
}
