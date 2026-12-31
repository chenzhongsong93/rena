//! SHACL 1.2 node expressions 求值器（批 R T3，ADR-R2 / v2-B 主体）：shnex 25 函数族。
//!
//! 表达式 = RDF 项，四种书写位（套件 node-expr/shnex/ 25 文件实证）：
//! ① 常量（IRI/字面量/triple term `<<( )>>`）→ 单元素列表；空表 `()` = rdf:nil 常量
//! ② 列表表达式 `( expr* )`（rdf:first/rest 链）→ 成员逐求值拼接
//! ③ 空 bnode `[]`（无任何谓语）→ 空列表
//! ④ 函数 bnode `[ shnex:FN ... ]` → 函数分派；**`[ sparql:FN ( arg* ) ]` →
//!    SPARQL 函数委托**（批 R T4 / ADR-R3 修订①，SparqlEvaluator::eval_fn）
//!
//! 引擎复用：conforms_to（filterShape/matchAll/conformsToShape/findFirst/nodesMatching）、
//! eval_path（pathValues）、subclass_closure（instancesOf）、compare_terms（max/min/
//! orderBy 值比较）。未知 shnex:/sparql: 谓语/畸形形态一律 fail-closed Err（不静默
//! 空结果）。递归护栏 MAX_EXPR_DEPTH（批 K 军规「递归必护栏」延伸——表达式嵌套深度
//! 预算）。

use crate::constraint::range::compare_terms;
use crate::engine::{conforms_to, subclass_closure, EvalCx};
use crate::error::ShaclError;
use crate::shape::property_shape::{parse_path, PathExpr};
use crate::shape::{objects, rdf_nn, sh, shnex, term_key, walk_list, xsd_nn, ShapesGraph};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::ReadOnlySnapshot;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// 表达式嵌套深度预算（批 K 护栏纪律；套件最深 ~5 层，预算宽余）
pub(crate) const MAX_EXPR_DEPTH: u32 = 1024;

/// sparql: 函数命名空间（批 R T4 / ADR-R3：`[ sparql:FN ( arg* ) ]` 形态识别面）
const SPARQL_NS: &str = "http://www.w3.org/ns/sparql#";

/// 求值作用域：focusNode + 动态变量绑定（sht:scope-* / shnex:var 读取面；
/// flatMap/orderBy 内层逐元素覆写 focus）
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// 当前焦点节点（sht:focusNode / shnex:var "focusNode" 语义位）
    pub focus: Option<Term>,
    /// 变量绑定（名 → 节点列表；未绑定 → 空列表）
    pub vars: HashMap<String, Vec<Term>>,
}

/// node expression 求值入口：表达式项 → 节点列表（套件 EvalNodeExpr 判定协议）。
/// `quads` = 表达式所在图（结构面：函数 bnode 谓宾/列表链/path bnode 经此解析——
/// 与数据图同图，套件条目文件内联形态）；`data` = 数据图快照（pathValues 求值/
/// conforms_to 校验/全图枚举面）。`sparql` = SPARQL 函数委托（批 R T4：sparql:
/// 谓语臂消费；None 时装配面 fail-closed Err，不静默空结果）。
pub fn eval_node_expr(
    expr: &Term,
    data: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    quads: &[Quad],
    scope: &Scope,
    sparql: Option<&dyn crate::sparql_eval::SparqlEvaluator>,
) -> Result<Vec<Term>, ShaclError> {
    eval_node_expr_seeded(expr, data, shapes, quads, scope, sparql, 0)
}

/// 种子深度变体（批 R T5，ADR-R6）：约束位 expression/nodeByExpression 组件经
/// EvalCx.expr_depth 接力——引擎校验 → 表达式求值 → conforms_to → 引擎校验 的
/// 跨边界循环与表达式自递归共享同一 MAX_EXPR_DEPTH 预算，防跨层 ping-pong 栈溢出
pub(crate) fn eval_node_expr_seeded(
    expr: &Term,
    data: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    quads: &[Quad],
    scope: &Scope,
    sparql: Option<&dyn crate::sparql_eval::SparqlEvaluator>,
    seed: u32,
) -> Result<Vec<Term>, ShaclError> {
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let mut cx = EvalCx::for_node_expr(data, shapes, sparql);
    let out = eval_inner(expr, scope, &by_subject, &mut cx, seed)?;
    // conforms_to 嵌套求值里的引擎级失败（如约束位表达式组件）穿透上报
    if let Some(f) = cx.failure.take() {
        return Err(ShaclError::EvalError(f));
    }
    Ok(out)
}

/// 递归求值核（深度护栏）
fn eval_inner(
    expr: &Term,
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    if depth > MAX_EXPR_DEPTH {
        return Err(ShaclError::MalformedShape(format!(
            "node expression 嵌套深度超预算 {MAX_EXPR_DEPTH}"
        )));
    }
    // 跨边界接力位（批 R T5）：约束位表达式组件再入求值时以此为种子 +1
    cx.expr_depth = depth;
    match expr {
        // 常量三形（①；rdf:nil 空表走 NamedNode 常量臂——list-empty 锚）
        Term::NamedNode(_) | Term::Literal(_) | Term::Triple(_) => Ok(vec![expr.clone()]),
        Term::BlankNode(_) => {
            let props: &[Quad] = by_subject
                .get(&term_key(expr))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if props.is_empty() {
                // ③ 空 bnode [] → 空列表（empty 锚）
                return Ok(Vec::new());
            }
            let first = rdf_nn("first");
            if props.iter().any(|q| q.p == first) {
                // ② 列表表达式：成员逐求值拼接（concat-nested 锚）
                let mut out = Vec::new();
                for m in walk_list(by_subject, expr)? {
                    out.extend(eval_inner(&m, scope, by_subject, cx, depth + 1)?);
                }
                return Ok(out);
            }
            // ④ 函数 bnode 分派
            eval_function(expr, props, scope, by_subject, cx, depth)
        }
    }
}

/// 取谓语首宾语
fn obj<'a>(props: &'a [Quad], pred: &NamedNode) -> Option<&'a Term> {
    props.iter().find(|q| q.p == *pred).map(|q| &q.o)
}

/// 函数 bnode 分派（shnex: 谓语识别；无 shnex 谓语/表外形态 → fail-closed）
fn eval_function(
    expr: &Term,
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let has = |local: &str| props.iter().any(|q| q.p == shnex(local));
    // 修饰器组合（nodes + orderBy/desc/offset/limit）判定沉底——nodes 可与其他
    // 函数谓语共挂（remove/filterShape/matchAll/findFirst/flatMap 均经 nodes 取输入）
    let r = if let Some(local) = sparql_fn_pred(props)? {
        // 批 R T4（ADR-R3 修订①）：sparql:FN 谓语 → SPARQL 函数委托臂
        eval_sparql_fn(&local, props, scope, by_subject, cx, depth)
    } else if has("var") {
        eval_var(props, scope)
    } else if has("arg") {
        // shnex:arg <i>（ListParameter）或 shnex:arg <paramIri>（NamedParameter）
        let arg_spec = param_term(props, "arg")?;
        match arg_spec {
            Term::Literal(_) => {
                let idx = crate::fnexpr::parse_arg_index(arg_spec)?;
                Ok(scope
                    .vars
                    .get(&format!("arg{idx}"))
                    .cloned()
                    .unwrap_or_default())
            }
            Term::NamedNode(n) => Ok(scope
                .vars
                .get(&format!("\0named:{}", n.0))
                .cloned()
                .unwrap_or_default()),
            other => Err(ShaclError::MalformedShape(format!(
                "shnex:arg 参数须为整数字面量或参数 IRI: {}",
                term_key(other)
            ))),
        }
    } else if has("exists") {
        let input = eval_param(props, "exists", scope, by_subject, cx, depth)?;
        Ok(vec![bool_lit(!input.is_empty())])
    } else if has("count") {
        let input = eval_param(props, "count", scope, by_subject, cx, depth)?;
        Ok(vec![int_lit(input.len() as i128)])
    } else if has("sum") || has("max") || has("min") || has("distinct") {
        eval_aggregate(props, scope, by_subject, cx, depth)
    } else if has("concat") {
        let mut out = Vec::new();
        for m in param_list(props, "concat", by_subject)? {
            out.extend(eval_inner(&m, scope, by_subject, cx, depth + 1)?);
        }
        Ok(out)
    } else if has("intersection") {
        eval_intersection(props, scope, by_subject, cx, depth)
    } else if has("remove") {
        let removed = eval_param(props, "remove", scope, by_subject, cx, depth)?;
        let input = eval_nodes_param(props, scope, by_subject, cx, depth)?;
        Ok(input.into_iter().filter(|n| !removed.contains(n)).collect())
    } else if has("if") {
        eval_if(props, scope, by_subject, cx, depth)
    } else if has("filterShape") {
        let shape = param_term(props, "filterShape")?.clone();
        let input = eval_nodes_param(props, scope, by_subject, cx, depth)?;
        Ok(input
            .into_iter()
            .filter(|n| conforms_to(n, &shape, None, cx))
            .collect())
    } else if has("matchAll") {
        let shape = param_term(props, "matchAll")?.clone();
        let input = eval_nodes_param(props, scope, by_subject, cx, depth)?;
        // 空输入 → true（matchAll-empty 锚：空集全称量化恒真）
        Ok(vec![bool_lit(
            input.iter().all(|n| conforms_to(n, &shape, None, cx)),
        )])
    } else if has("conformsToShape") {
        eval_conforms_to_shape(props, scope, by_subject, cx, depth)
    } else if has("findFirst") {
        let shape = param_term(props, "findFirst")?.clone();
        let input = eval_nodes_param(props, scope, by_subject, cx, depth)?;
        Ok(input
            .into_iter()
            .find(|n| conforms_to(n, &shape, None, cx))
            .into_iter()
            .collect())
    } else if has("flatMap") {
        eval_flat_map(props, scope, by_subject, cx, depth)
    } else if has("instancesOf") {
        eval_instances_of(props, scope, by_subject, cx, depth)
    } else if has("nodesMatching") {
        let shape = param_term(props, "nodesMatching")?.clone();
        // 全图节点枚举（主语+宾语去重）逐 conforms 过滤——nodesMatching 锚
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for q in cx.data.quads(None, None, None) {
            for n in [&q.s, &q.o] {
                if seen.insert(term_key(n)) && conforms_to(n, &shape, None, cx) {
                    out.push(n.clone());
                }
            }
        }
        Ok(out)
    } else if has("pathValues") {
        eval_path_values(props, scope, by_subject, cx, depth)
    } else if has("nodes") {
        eval_modifier(props, scope, by_subject, cx, depth)
    } else if let Some(res) = try_eval_custom_fn(props, scope, by_subject, cx, depth)? {
        Ok(res)
    } else {
        Err(ShaclError::MalformedShape(format!(
            "未知/无法识别的 node expression 形态（fail-closed，ADR-R2）: {}",
            term_key(expr)
        )))
    };
    if cx.failure.is_some() {
        return Err(ShaclError::EvalError(cx.failure.take().unwrap_or_default()));
    }
    r
}

/// sparql: 函数谓语识别（唯一性校验——多 sparql: 谓语 = 形态越界 fail-closed）
fn sparql_fn_pred(props: &[Quad]) -> Result<Option<String>, ShaclError> {
    let hits: Vec<&str> = props
        .iter()
        .filter_map(|q| q.p.0.strip_prefix(SPARQL_NS))
        .collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).to_string())),
        _ => Err(ShaclError::MalformedShape(format!(
            "node expression 函数 bnode 多 sparql: 谓语: {hits:?}"
        ))),
    }
}

enum ArgEval {
    Unbound,
    One(Term),
    Fail(ShaclError),
}

fn eval_arg_outcome(
    expr: &Term,
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> ArgEval {
    match eval_inner(expr, scope, by_subject, cx, depth + 1) {
        Ok(mut v) => match v.len() {
            0 => ArgEval::Unbound,
            1 => ArgEval::One(v.pop().unwrap()),
            n => ArgEval::Fail(ShaclError::EvalError(format!(
                "SPARQL 函数参数求值多值（{n} 员）"
            ))),
        },
        Err(e) => ArgEval::Fail(e),
    }
}

/// 解析 list-parameter 调用参数：() → []，RDF 列表 → 逐员表达式，单非列表项 → [expr]
fn parse_list_call_args(
    by_subject: &HashMap<String, Vec<Quad>>,
    arg_term: &Term,
) -> Result<Vec<Term>, ShaclError> {
    if *arg_term == Term::NamedNode(rdf_nn("nil")) {
        return Ok(Vec::new());
    }
    if matches!(arg_term, Term::BlankNode(_)) {
        let first = rdf_nn("first");
        if by_subject
            .get(&term_key(arg_term))
            .is_some_and(|qs| qs.iter().any(|q| q.p == first))
        {
            return walk_list(by_subject, arg_term);
        }
    }
    Ok(vec![arg_term.clone()])
}

fn sparql_ebv(t: &Term) -> Result<bool, ShaclError> {
    let Term::Literal(l) = t else {
        return Err(ShaclError::EvalError(format!(
            "SPARQL EBV 类型错误: {}",
            term_key(t)
        )));
    };
    let dt = l.datatype.as_ref().map(|d| d.0.as_str());
    let xsd_bool = xsd_nn("boolean").0;
    let xsd_str = xsd_nn("string").0;
    if dt == Some(xsd_bool.as_str()) {
        return match l.lexical.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(ShaclError::EvalError(format!(
                "非法 xsd:boolean: {}",
                l.lexical
            ))),
        };
    }
    if dt.is_none() || dt == Some(xsd_str.as_str()) {
        return Ok(!l.lexical.is_empty());
    }
    let local = dt.and_then(|s| s.strip_prefix(crate::shape::XSD));
    if matches!(
        local,
        Some(
            "integer"
                | "decimal"
                | "float"
                | "double"
                | "long"
                | "int"
                | "short"
                | "byte"
                | "nonNegativeInteger"
                | "nonPositiveInteger"
                | "positiveInteger"
                | "negativeInteger"
                | "unsignedLong"
                | "unsignedInt"
                | "unsignedShort"
                | "unsignedByte"
        )
    ) {
        let f: f64 = l
            .lexical
            .parse()
            .map_err(|_| ShaclError::EvalError(format!("非法数值字面量: {}", l.lexical)))?;
        return Ok(f != 0.0 && !f.is_nan());
    }
    Err(ShaclError::EvalError(format!(
        "SPARQL EBV 不支持的字面量类型: {}",
        term_key(t)
    )))
}

enum TriBool {
    True,
    False,
    Err(ShaclError),
}

fn eval_tri_bool(
    expr: &Term,
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
    fn_name: &str,
) -> TriBool {
    match eval_arg_outcome(expr, scope, by_subject, cx, depth) {
        ArgEval::Fail(e) => TriBool::Err(e),
        ArgEval::Unbound => TriBool::Err(ShaclError::EvalError(format!(
            "sparql:{fn_name} 参数未绑定（SPARQL 错误）"
        ))),
        ArgEval::One(t) => match sparql_ebv(&t) {
            Ok(true) => TriBool::True,
            Ok(false) => TriBool::False,
            Err(e) => TriBool::Err(e),
        },
    }
}

/// sparql:FN 委托求值（SHACL 1.2 shnex-sparql 全错误语义）：
/// 1) 列表或单值简写参数；2) bound/coalesce/if/logical-and/logical-or 惰性与三值表；
/// 3) 普通函数：任一失败优先于 unbound 报错；无失败且任一 unbound → []；全绑定但 SPARQL 返回 None → EvalError
fn eval_sparql_fn(
    local: &str,
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let pred = NamedNode::new(format!("{SPARQL_NS}{local}"));
    let arg_term = obj(props, &pred).ok_or_else(|| {
        ShaclError::MalformedShape(format!("node expression 缺 sparql:{local} 参数表"))
    })?;
    let members = parse_list_call_args(by_subject, arg_term)?;

    match local {
        "bound" => {
            if members.len() != 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "sparql:bound 须 1 个参数，实 {}",
                    members.len()
                )));
            }
            return match eval_arg_outcome(&members[0], scope, by_subject, cx, depth) {
                ArgEval::Fail(e) => Err(e),
                ArgEval::Unbound => Ok(vec![bool_lit(false)]),
                ArgEval::One(_) => Ok(vec![bool_lit(true)]),
            };
        }
        "coalesce" => {
            for m in &members {
                if let ArgEval::One(t) = eval_arg_outcome(m, scope, by_subject, cx, depth) {
                    return Ok(vec![t]);
                }
            }
            return Err(ShaclError::EvalError(
                "sparql:coalesce 所有参数未绑定或失败".into(),
            ));
        }
        "if" => {
            if members.len() != 3 {
                return Err(ShaclError::MalformedShape(format!(
                    "sparql:if 须 3 个参数，实 {}",
                    members.len()
                )));
            }
            let cond = match eval_arg_outcome(&members[0], scope, by_subject, cx, depth) {
                ArgEval::Fail(e) => return Err(e),
                ArgEval::Unbound => {
                    return Err(ShaclError::EvalError("sparql:if 条件未绑定".into()))
                }
                ArgEval::One(t) => sparql_ebv(&t)?,
            };
            let branch = if cond { &members[1] } else { &members[2] };
            return match eval_arg_outcome(branch, scope, by_subject, cx, depth) {
                ArgEval::Fail(e) => Err(e),
                ArgEval::Unbound => Err(ShaclError::EvalError("sparql:if 选中分支未绑定".into())),
                ArgEval::One(t) => Ok(vec![t]),
            };
        }
        "logical-and" => {
            if members.len() != 2 {
                return Err(ShaclError::MalformedShape(format!(
                    "sparql:logical-and 须 2 个参数，实 {}",
                    members.len()
                )));
            }
            let a = eval_tri_bool(&members[0], scope, by_subject, cx, depth, "logical-and");
            let b = eval_tri_bool(&members[1], scope, by_subject, cx, depth, "logical-and");
            return match (a, b) {
                (TriBool::False, _) | (_, TriBool::False) => Ok(vec![bool_lit(false)]),
                (TriBool::True, TriBool::True) => Ok(vec![bool_lit(true)]),
                (TriBool::Err(e), _) | (_, TriBool::Err(e)) => Err(e),
            };
        }
        "logical-or" => {
            if members.len() != 2 {
                return Err(ShaclError::MalformedShape(format!(
                    "sparql:logical-or 须 2 个参数，实 {}",
                    members.len()
                )));
            }
            let a = eval_tri_bool(&members[0], scope, by_subject, cx, depth, "logical-or");
            let b = eval_tri_bool(&members[1], scope, by_subject, cx, depth, "logical-or");
            return match (a, b) {
                (TriBool::True, _) | (_, TriBool::True) => Ok(vec![bool_lit(true)]),
                (TriBool::False, TriBool::False) => Ok(vec![bool_lit(false)]),
                (TriBool::Err(e), _) | (_, TriBool::Err(e)) => Err(e),
            };
        }
        _ => {}
    }

    let mut args: Vec<Option<Term>> = Vec::with_capacity(members.len());
    let mut has_unbound = false;
    for m in &members {
        match eval_arg_outcome(m, scope, by_subject, cx, depth) {
            ArgEval::Fail(e) => return Err(e),
            ArgEval::Unbound => {
                has_unbound = true;
                args.push(None);
            }
            ArgEval::One(t) => args.push(Some(t)),
        }
    }
    if has_unbound {
        return Ok(Vec::new());
    }
    let Some(ev) = cx.sparql else {
        return Err(ShaclError::EvalError(format!(
            "sparql:{local} 求值委托未装配（SparqlEvaluator 缺失，fail-closed）"
        )));
    };
    match ev.eval_fn(cx.data, local, &args)? {
        Some(t) => Ok(vec![t]),
        None => Err(ShaclError::EvalError(format!(
            "sparql:{local} 求值错误（类型错误或零除等）"
        ))),
    }
}

/// shnex:var：作用域读取（focusNode 特名 → 焦点；未绑定 → 空）
fn eval_var(props: &[Quad], scope: &Scope) -> Result<Vec<Term>, ShaclError> {
    let name = match param_term(props, "var")? {
        Term::Literal(l) => l.lexical.clone(),
        other => {
            return Err(ShaclError::MalformedShape(format!(
                "shnex:var 参数须为字符串字面量: {}",
                term_key(other)
            )))
        }
    };
    if name == "focusNode" {
        return Ok(scope.focus.clone().into_iter().collect());
    }
    Ok(scope.vars.get(&name).cloned().unwrap_or_default())
}

/// 聚合四族（sum/max/min/distinct：直挂输入表达式）
fn eval_aggregate(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    for local in ["sum", "max", "min", "distinct"] {
        if let Some(t) = obj(props, &shnex(local)) {
            let input = eval_inner(t, scope, by_subject, cx, depth + 1)?;
            return match local {
                "sum" => sum_nodes(&input).map(|t| vec![t]),
                "max" | "min" => max_min(&input, local == "max"),
                "distinct" => {
                    let mut out: Vec<Term> = Vec::new();
                    for n in input {
                        if !out.contains(&n) {
                            out.push(n);
                        }
                    }
                    Ok(out)
                }
                _ => unreachable!(),
            };
        }
    }
    unreachable!("eval_aggregate 分派不变量（has 已检）")
}

/// shnex:intersection（n 元列表参数交集 + 去重；首员序为基准——three-lists 锚）
fn eval_intersection(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let members = param_list(props, "intersection", by_subject)?;
    let mut sets: Vec<Vec<Term>> = Vec::new();
    for m in &members {
        sets.push(eval_inner(m, scope, by_subject, cx, depth + 1)?);
    }
    let Some(first) = sets.first() else {
        return Ok(Vec::new());
    };
    let rest: Vec<&[Term]> = sets.iter().skip(1).map(Vec::as_slice).collect();
    let mut out: Vec<Term> = Vec::new();
    for n in first {
        if rest.iter().all(|s| s.contains(n)) && !out.contains(n) {
            out.push(n.clone());
        }
    }
    Ok(out)
}

fn is_strict_bool_true(t: &Term) -> bool {
    let bool_dt = xsd_nn("boolean");
    matches!(
        t,
        Term::Literal(l)
            if l.datatype.as_ref() == Some(&bool_dt) && (l.lexical == "true" || l.lexical == "1")
    )
}

/// shnex:if/then/else（条件须恰好为单值 [true]，否则走 else / 空；then/else 均可选）
fn eval_if(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let cond = eval_param(props, "if", scope, by_subject, cx, depth)?;
    let truthy = cond.len() == 1 && is_strict_bool_true(&cond[0]);
    let branch = if truthy {
        obj(props, &shnex("then")).cloned()
    } else {
        obj(props, &shnex("else")).cloned()
    };
    match branch {
        Some(b) => eval_inner(&b, scope, by_subject, cx, depth + 1),
        None => Ok(Vec::new()),
    }
}

/// shnex:conformsToShape（二元列表参数：节点表达式 + shape 表达式；
/// 节点或 shape 参数空 → 整体空结果）
fn eval_conforms_to_shape(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let members = param_list(props, "conformsToShape", by_subject)?;
    if members.len() != 2 {
        return Err(ShaclError::MalformedShape(format!(
            "shnex:conformsToShape 须为二元列表参数，实 {} 员",
            members.len()
        )));
    }
    let nodes = eval_inner(&members[0], scope, by_subject, cx, depth + 1)?;
    let Some(node) = nodes.into_iter().next() else {
        return Ok(Vec::new()); // 节点参数空 → ()
    };
    let shapes = eval_inner(&members[1], scope, by_subject, cx, depth + 1)?;
    let Some(shape) = shapes.into_iter().next() else {
        return Ok(Vec::new()); // shape 参数空 → ()（conformsToShape-empty-shape 实证）
    };
    let ok = conforms_to(&node, &shape, None, cx);
    if let Some(f) = cx.failure.take() {
        return Err(ShaclError::EvalError(f));
    }
    Ok(vec![bool_lit(ok)])
}

/// shnex:flatMap（nodes 逐元素覆写 focus 求内层表达式拼接；保重复——allSkills 锚）
fn eval_flat_map(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let inner = param_term(props, "flatMap")?.clone();
    let input = eval_nodes_param(props, scope, by_subject, cx, depth)?;
    let mut out = Vec::new();
    for n in input {
        let mut inner_scope = scope.clone();
        inner_scope.focus = Some(n);
        out.extend(eval_inner(&inner, &inner_scope, by_subject, cx, depth + 1)?);
    }
    Ok(out)
}

/// shnex:instancesOf（支持零/单/多类，类节点须为 IRI；去重按 term_key）
fn eval_instances_of(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let vals = eval_param(props, "instancesOf", scope, by_subject, cx, depth)?;
    if vals.is_empty() {
        return Ok(Vec::new());
    }
    let mut closures: Vec<HashSet<String>> = Vec::with_capacity(vals.len());
    for c in &vals {
        if !matches!(c, Term::NamedNode(_)) {
            return Err(ShaclError::EvalError(format!(
                "shnex:instancesOf 类参数须为 IRI: {}",
                term_key(c)
            )));
        }
        closures.push(subclass_closure(cx.data, c));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for q in cx.data.quads(None, Some(&rdf_nn("type")), None) {
        let ok = term_key(&q.o);
        if closures.iter().any(|cl| cl.contains(&ok)) && seen.insert(term_key(&q.s)) {
            out.push(q.s);
        }
    }
    Ok(out)
}

/// shnex:pathValues（path 求值；shnex:focusNode 可选覆写——常量/表达式两形态）
fn eval_path_values(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let path_term = param_term(props, "pathValues")?.clone();
    let path = match &path_term {
        Term::NamedNode(n) => PathExpr::Predicate(n.clone()),
        Term::BlankNode(_) => parse_path(
            by_subject,
            &path_term,
            &mut cx.warnings,
            &mut HashSet::new(),
        )?,
        other => {
            return Err(ShaclError::MalformedShape(format!(
                "shnex:pathValues 参数须为谓语 IRI 或 path bnode: {}",
                term_key(other)
            )))
        }
    };
    let Some(focus) = effective_focus(props, scope, by_subject, cx, depth)? else {
        return Ok(Vec::new());
    };
    Ok(crate::engine::eval_path_cx(cx, &focus, &path))
}

/// 修饰器组合（shnex:nodes + 可选 orderBy/desc/offset/limit）：
/// 输入求值 → orderBy 稳定排序（键=逐节点 focus 覆写求值首值；缺值最小 asc 排最前）
/// → offset 跳过 → limit 截断（SPARQL 语义序，offset-1-limit-2 嵌套锚）
fn eval_modifier(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let mut items = eval_nodes_param(props, scope, by_subject, cx, depth)?;
    if let Some(key_expr) = obj(props, &shnex("orderBy")) {
        let desc = obj(props, &shnex("desc")).is_some_and(is_strict_bool_true);
        let mut keyed: Vec<(Option<Term>, Term)> = Vec::new();
        for n in items {
            let mut key_scope = scope.clone();
            key_scope.focus = Some(n.clone());
            let keys = eval_inner(key_expr, &key_scope, by_subject, cx, depth + 1)?;
            keyed.push((keys.into_iter().next(), n));
        }
        let mut cmp_err: Option<ShaclError> = None;
        keyed.sort_by(|a, b| {
            if cmp_err.is_some() {
                return Ordering::Equal;
            }
            match cmp_key(&a.0, &b.0, desc) {
                Ok(o) => o,
                Err(e) => {
                    cmp_err = Some(e);
                    Ordering::Equal
                }
            }
        });
        if let Some(e) = cmp_err {
            return Err(e);
        }
        items = keyed.into_iter().map(|(_, n)| n).collect();
    }
    if let Some(t) = obj(props, &shnex("offset")) {
        let off = parse_usize(t, "shnex:offset")?;
        items = items.into_iter().skip(off).collect();
    }
    if let Some(t) = obj(props, &shnex("limit")) {
        let lim = parse_usize(t, "shnex:limit")?;
        items.truncate(lim);
    }
    Ok(items)
}

/// shnex:nodes 输入求值（缺省 shnex:nodes 时回落当前 focusNode）
fn eval_nodes_param(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let focus = effective_focus(props, scope, by_subject, cx, depth)?;
    let Some(t) = obj(props, &shnex("nodes")).cloned() else {
        return Ok(focus.into_iter().collect());
    };
    let mut s = scope.clone();
    s.focus = focus;
    eval_inner(&t, &s, by_subject, cx, depth + 1)
}

/// 有效焦点：shnex:focusNode 覆写（至多一值，多值 → EvalError）否则沿用作用域
fn effective_focus(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Option<Term>, ShaclError> {
    match obj(props, &shnex("focusNode")) {
        Some(fexpr) => {
            let v = eval_inner(&fexpr.clone(), scope, by_subject, cx, depth + 1)?;
            if v.len() > 1 {
                return Err(ShaclError::EvalError(format!(
                    "shnex:focusNode 表达式求值多值（{} 员）",
                    v.len()
                )));
            }
            Ok(v.into_iter().next())
        }
        None => Ok(scope.focus.clone()),
    }
}

/// 直挂单参数表达式求值（exists/count/sum/max/min/distinct/if 输入位）
fn eval_param(
    props: &[Quad],
    local: &str,
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    let t = param_term(props, local)?.clone();
    eval_inner(&t, scope, by_subject, cx, depth + 1)
}

/// 参数项（缺席 → MalformedShape fail-closed）
fn param_term<'a>(props: &'a [Quad], local: &str) -> Result<&'a Term, ShaclError> {
    obj(props, &shnex(local))
        .ok_or_else(|| ShaclError::MalformedShape(format!("node expression 缺 shnex:{local} 参数")))
}

/// 列表参数成员展开（rdf:first/rest 链；空表 () = rdf:nil → 零成员）
fn param_list(
    props: &[Quad],
    local: &str,
    by_subject: &HashMap<String, Vec<Quad>>,
) -> Result<Vec<Term>, ShaclError> {
    let t = param_term(props, local)?;
    walk_list(by_subject, t)
}

/// 键比较（SPARQL ORDER BY 全序：Unbound < BlankNode < IRI < Literal < Triple）
fn cmp_key(a: &Option<Term>, b: &Option<Term>, desc: bool) -> Result<Ordering, ShaclError> {
    let ord = match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => sparql_order_cmp(x, y).ok_or_else(|| {
            ShaclError::EvalError(format!(
                "orderBy 键不可比较: {} vs {}",
                term_key(x),
                term_key(y)
            ))
        })?,
    };
    Ok(if desc { ord.reverse() } else { ord })
}

fn term_rank(t: &Term) -> u8 {
    match t {
        Term::BlankNode(_) => 1,
        Term::NamedNode(_) => 2,
        Term::Literal(_) => 3,
        Term::Triple(_) => 4,
    }
}

fn sparql_order_cmp(a: &Term, b: &Term) -> Option<Ordering> {
    let ra = term_rank(a);
    let rb = term_rank(b);
    if ra != rb {
        return Some(ra.cmp(&rb));
    }
    match (a, b) {
        (Term::BlankNode(ba), Term::BlankNode(bb)) => Some(ba.cmp(bb)),
        (Term::NamedNode(na), Term::NamedNode(nb)) => Some(na.0.cmp(&nb.0)),
        (Term::Literal(_), Term::Literal(_)) => node_cmp(a, b),
        (Term::Triple(ta), Term::Triple(tb)) => Some(
            sparql_order_cmp(ta.s(), tb.s())
                .unwrap_or_else(|| term_key(ta.s()).cmp(&term_key(tb.s())))
                .then_with(|| ta.p.0.cmp(&tb.p.0))
                .then_with(|| {
                    sparql_order_cmp(ta.o(), tb.o())
                        .unwrap_or_else(|| term_key(ta.o()).cmp(&term_key(tb.o())))
                }),
        ),
        _ => unreachable!(),
    }
}

/// 自定义 ListParameterExpressionFunction / NamedParameterExpressionFunction 调用分派
fn try_eval_custom_fn(
    props: &[Quad],
    scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Option<Vec<Term>>, ShaclError> {
    let rdf_type = rdf_nn("type");
    let list_fn_ty = Term::NamedNode(sh("ListParameterExpressionFunction"));
    let named_fn_ty = Term::NamedNode(sh("NamedParameterExpressionFunction"));

    // 1) ListParameterExpressionFunction：bnode 带谓语 `fn_iri arg_or_list`
    for q in props {
        let Some(fsq) = by_subject.get(&format!("iri:{}", q.p.0)) else {
            continue;
        };
        if !objects(fsq, &rdf_type).contains(&list_fn_ty) {
            continue;
        }
        let arg_exprs = parse_list_call_args(by_subject, &q.o)?;
        let mut evaluated: Vec<Option<Term>> = Vec::with_capacity(arg_exprs.len());
        for ae in &arg_exprs {
            let vals = eval_inner(ae, scope, by_subject, cx, depth + 1)?;
            if vals.len() > 1 {
                return Err(ShaclError::EvalError(format!(
                    "自定义函数 {} 实参求值多值（{} 员）",
                    q.p.0,
                    vals.len()
                )));
            }
            evaluated.push(vals.into_iter().next());
        }
        let mut params: Vec<(usize, bool, Option<Term>)> = Vec::new();
        for p in objects(fsq, &sh("parameter")) {
            let Some(psq) = by_subject.get(&term_key(&p)) else {
                continue;
            };
            let Some(Term::NamedNode(path_nn)) = objects(psq, &sh("path")).into_iter().next()
            else {
                continue;
            };
            let Some(idx) = path_nn
                .0
                .strip_prefix(crate::shape::SHNEX)
                .and_then(|s| s.strip_prefix("arg"))
                .and_then(|s| s.parse::<usize>().ok())
            else {
                continue;
            };
            let optional = objects(psq, &sh("optional"))
                .iter()
                .any(is_strict_bool_true);
            let default = objects(psq, &sh("defaultValue")).into_iter().next();
            params.push((idx, optional, default));
        }
        let mut fn_vars: HashMap<String, Vec<Term>> = HashMap::new();
        if params.is_empty() {
            // listParameter-undeclared-parameters：未声明 parameter，按实参位逐一校验非空
            for (i, v) in evaluated.into_iter().enumerate() {
                let Some(val) = v else {
                    return Ok(Some(Vec::new()));
                };
                fn_vars.insert(format!("arg{i}"), vec![val]);
            }
        } else {
            if evaluated.len() > params.len() {
                return Err(ShaclError::EvalError(format!(
                    "自定义函数 {} 实参数 {} 超声明数 {}",
                    q.p.0,
                    evaluated.len(),
                    params.len()
                )));
            }
            for (idx, optional, default) in params {
                let supplied = evaluated.get(idx).and_then(|o| o.as_ref()).cloned();
                match (supplied, optional, default) {
                    (Some(v), _, _) => {
                        fn_vars.insert(format!("arg{idx}"), vec![v]);
                    }
                    (None, false, _) => return Ok(Some(Vec::new())),
                    (None, true, Some(d)) => {
                        fn_vars.insert(format!("arg{idx}"), vec![d]);
                    }
                    (None, true, None) => {}
                }
            }
        }
        let bodies = objects(fsq, &sh("bodyExpression"));
        if bodies.len() != 1 {
            return Err(ShaclError::MalformedShape(format!(
                "函数 {} 须恰一条 sh:bodyExpression",
                q.p.0
            )));
        }
        let body = &bodies[0];
        let fn_scope = Scope {
            focus: scope.focus.clone(),
            vars: fn_vars,
        };
        let res = eval_custom_body(body, &fn_scope, by_subject, cx, depth)?;
        if res.len() > 1 {
            return Err(ShaclError::EvalError(format!(
                "ListParameterExpressionFunction {} 体求值多值（{} 员）",
                q.p.0,
                res.len()
            )));
        }
        return Ok(Some(res));
    }

    // 2) NamedParameterExpressionFunction：bnode 谓语匹配某 NamedParameterExpressionFunction 的 parameter sh:path
    let mut keys: Vec<&String> = by_subject.keys().collect();
    keys.sort();
    for key in keys {
        let fsq = &by_subject[key];
        if !objects(fsq, &rdf_type).contains(&named_fn_ty) {
            continue;
        }
        let mut param_decls: Vec<(NamedNode, bool, bool, Option<Term>)> = Vec::new();
        for p in objects(fsq, &sh("parameter")) {
            let Some(psq) = by_subject.get(&term_key(&p)) else {
                continue;
            };
            let Some(Term::NamedNode(path_nn)) = objects(psq, &sh("path")).into_iter().next()
            else {
                continue;
            };
            let optional = objects(psq, &sh("optional"))
                .iter()
                .any(is_strict_bool_true);
            let is_key = objects(psq, &sh("keyParameter"))
                .iter()
                .any(is_strict_bool_true);
            let default = objects(psq, &sh("defaultValue")).into_iter().next();
            param_decls.push((path_nn, optional, is_key, default));
        }
        let has_key = param_decls.iter().any(|(_, _, k, _)| *k);
        let matched = param_decls
            .iter()
            .any(|(p, _, is_key, _)| (!has_key || *is_key) && props.iter().any(|q| q.p == *p));
        if !matched {
            continue;
        }
        let mut fn_vars: HashMap<String, Vec<Term>> = HashMap::new();
        // shnex:arg 求值空 vars 作用域（namedParameter-arg-ignores-outer-scope），保留 focusNode
        let arg_scope = Scope {
            focus: scope.focus.clone(),
            vars: HashMap::new(),
        };
        for (path_nn, optional, _, default) in &param_decls {
            if let Some(arg_expr) = obj(props, path_nn) {
                let vals = eval_inner(arg_expr, &arg_scope, by_subject, cx, depth + 1)?;
                fn_vars.insert(format!("\0named:{}", path_nn.0), vals);
            } else if !optional {
                return Err(ShaclError::EvalError(format!(
                    "NamedParameterExpressionFunction {} 缺非可选参数 {}",
                    key, path_nn.0
                )));
            } else if let Some(d) = default {
                fn_vars.insert(format!("\0named:{}", path_nn.0), vec![d.clone()]);
            }
        }
        let bodies = objects(fsq, &sh("bodyExpression"));
        if bodies.len() != 1 {
            return Err(ShaclError::MalformedShape(format!(
                "NamedParameterExpressionFunction {} 须恰一条 sh:bodyExpression",
                key
            )));
        }
        let fn_scope = Scope {
            focus: scope.focus.clone(),
            vars: fn_vars,
        };
        let res = eval_custom_body(&bodies[0], &fn_scope, by_subject, cx, depth)?;
        return Ok(Some(res));
    }
    Ok(None)
}

fn eval_custom_body(
    body: &Term,
    fn_scope: &Scope,
    by_subject: &HashMap<String, Vec<Quad>>,
    cx: &mut EvalCx,
    depth: u32,
) -> Result<Vec<Term>, ShaclError> {
    if matches!(body, Term::BlankNode(_)) {
        if let Some(bsq) = by_subject.get(&term_key(body)) {
            let selects = objects(bsq, &sh("select"));
            let exprs = objects(bsq, &sh("sparqlExpr"));
            if selects.len() == 1 || exprs.len() == 1 {
                let Some(ev) = cx.sparql else {
                    return Err(ShaclError::EvalError(
                        "自定义函数 SPARQL 体缺 SparqlEvaluator".into(),
                    ));
                };
                let header = crate::shape::sparql::resolve_prefix_header(by_subject, body);
                let query = if let [Term::Literal(l)] = selects.as_slice() {
                    format!("{header}{}", l.lexical)
                } else if let [Term::Literal(l)] = exprs.as_slice() {
                    crate::fnexpr::sparql_expr_as_select(&header, &l.lexical)
                } else {
                    return Err(ShaclError::MalformedShape(
                        "自定义函数体 sh:select/sh:sparqlExpr 非字面量".into(),
                    ));
                };
                let mut prebound: HashMap<String, Term> = HashMap::new();
                for (k, vs) in &fn_scope.vars {
                    if !k.starts_with('\0') {
                        if let Some(v) = vs.first() {
                            prebound.insert(k.clone(), v.clone());
                        }
                    }
                }
                let pb_keys: Vec<String> = prebound.keys().cloned().collect();
                let rows = ev.select(cx.data, &query, &prebound)?;
                if rows.len() > 1 {
                    return Err(ShaclError::EvalError(format!(
                        "自定义函数 SPARQL 体返回多行（{} 行）",
                        rows.len()
                    )));
                }
                return Ok(crate::fnexpr::extract_fn_result(&rows, &pb_keys)
                    .into_iter()
                    .collect());
            }
        }
    }
    eval_inner(body, fn_scope, by_subject, cx, depth + 1)
}

/// 节点值比较：compare_terms（数值 i128/f64、字符串、dateTime tz 感知）+
/// xsd:date 无 tz 词法序回退（定长 ISO 词法序=时间序——orderBy 语义面；
/// range 侧 C2 口径不动，ADR-R2 值比较最小面，T6 ADR-R5③ 下沉模块到位后收敛）
fn node_cmp(a: &Term, b: &Term) -> Option<Ordering> {
    if let Some(o) = compare_terms(a, b) {
        return Some(o);
    }
    if let (Term::Literal(la), Term::Literal(lb)) = (a, b) {
        let date_dt = crate::shape::xsd_nn("date");
        if la.datatype.as_ref() == Some(&date_dt)
            && lb.datatype.as_ref() == Some(&date_dt)
            && is_date_lex(&la.lexical)
            && is_date_lex(&lb.lexical)
        {
            return Some(la.lexical.cmp(&lb.lexical));
        }
    }
    None
}

/// xsd:date 词法形态（YYYY-MM-DD；前导符号年不收）
fn is_date_lex(lex: &str) -> bool {
    let mut it = lex.split('-');
    let (Some(y), Some(m), Some(d), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return false;
    };
    y.len() == 4
        && y.parse::<u32>().is_ok()
        && m.len() == 2
        && d.len() == 2
        && m.parse::<u32>().is_ok_and(|v| (1..=12).contains(&v))
        && d.parse::<u32>().is_ok_and(|v| (1..=31).contains(&v))
}

/// max/min：空 → ()（空集无极值）；逐员值比较，任一对不可比 → Err（fail-closed）
fn max_min(input: &[Term], want_max: bool) -> Result<Vec<Term>, ShaclError> {
    let Some(mut best) = input.first().cloned() else {
        return Ok(Vec::new());
    };
    for n in &input[1..] {
        let ord = node_cmp(n, &best).ok_or_else(|| {
            ShaclError::EvalError(format!(
                "shnex:max/min 成员不可比较: {} vs {}",
                term_key(n),
                term_key(&best)
            ))
        })?;
        let take = if want_max {
            ord == Ordering::Greater
        } else {
            ord == Ordering::Less
        };
        if take {
            best = n.clone();
        }
    }
    Ok(vec![best])
}

/// sum 数值塔（批 M/Q2 纪律的 SHACL 侧最小面——rena-shacl lib 零依赖 rena-sparql
/// 红线，自带定点十进制通路）：空 → xsd:integer 0；integer/decimal 族 i128 定标
/// 精确（结果 scale = 各员最大小数位——42.0/12.1 词法锚）；double/float 出现降级
/// f64（xsd:double）；非数值/溢出 → Err fail-closed
fn sum_nodes(input: &[Term]) -> Result<Term, ShaclError> {
    let mut acc_scaled: i128 = 0;
    let mut acc_scale: u32 = 0;
    let mut has_decimal = false;
    let mut float_acc: Option<f64> = None;
    for t in input {
        let Term::Literal(l) = t else {
            return Err(ShaclError::EvalError(format!(
                "shnex:sum 成员须为数值字面量: {}",
                term_key(t)
            )));
        };
        let dt = l
            .datatype
            .as_ref()
            .map(|d| d.0.clone())
            .unwrap_or_else(|| crate::shape::xsd_nn("string").0);
        let local = dt
            .strip_prefix(crate::shape::XSD)
            .unwrap_or_default()
            .to_string();
        match local.as_str() {
            // 整数族（含派生类型；boolean 不收——非数值语义）
            "integer" | "long" | "int" | "short" | "byte" | "nonNegativeInteger"
            | "nonPositiveInteger" | "positiveInteger" | "negativeInteger" | "unsignedLong"
            | "unsignedInt" | "unsignedShort" | "unsignedByte" => {
                let v: i128 = l.lexical.parse().map_err(|_| {
                    ShaclError::EvalError(format!("shnex:sum 整数词法非法/溢出: {}", l.lexical))
                })?;
                // 整数按既有 scale 升幂入定点累计（4 + 5.1 后 +3 → 3×10 计入，SHC-087 锚）
                let v_scaled = v
                    .checked_mul(10i128.pow(acc_scale))
                    .ok_or_else(|| ShaclError::EvalError("shnex:sum i128 溢出".into()))?;
                acc_scaled = acc_scaled
                    .checked_add(v_scaled)
                    .ok_or_else(|| ShaclError::EvalError("shnex:sum i128 溢出".into()))?;
            }
            "decimal" => {
                let (v, scale) = parse_decimal(&l.lexical).ok_or_else(|| {
                    ShaclError::EvalError(format!("shnex:sum decimal 词法非法: {}", l.lexical))
                })?;
                // 既有累计升幂到新 scale
                if scale > acc_scale {
                    acc_scaled = acc_scaled
                        .checked_mul(10i128.pow(scale - acc_scale))
                        .ok_or_else(|| ShaclError::EvalError("shnex:sum i128 溢出".into()))?;
                    acc_scale = scale;
                }
                let v_scaled = v
                    .checked_mul(10i128.pow(acc_scale - scale))
                    .ok_or_else(|| ShaclError::EvalError("shnex:sum i128 溢出".into()))?;
                acc_scaled = acc_scaled
                    .checked_add(v_scaled)
                    .ok_or_else(|| ShaclError::EvalError("shnex:sum i128 溢出".into()))?;
                has_decimal = true;
            }
            "double" | "float" => {
                let f: f64 = l.lexical.parse().map_err(|_| {
                    ShaclError::EvalError(format!("shnex:sum double 词法非法: {}", l.lexical))
                })?;
                float_acc = Some(float_acc.unwrap_or(0.0) + f);
            }
            _ => {
                return Err(ShaclError::EvalError(format!(
                    "shnex:sum 成员非数值 datatype: {dt}"
                )))
            }
        }
    }
    // double/float 出现 → 整体 f64 降级（既有定点累计折算）
    if let Some(f) = float_acc {
        let fixed = acc_scaled as f64 / 10f64.powi(acc_scale as i32);
        return Ok(Term::Literal(Literal {
            lexical: format!("{}", f + fixed),
            datatype: Some(crate::shape::xsd_nn("double")),
            lang: None,
            dir: None,
        }));
    }
    if !has_decimal {
        return Ok(Term::Literal(Literal {
            lexical: acc_scaled.to_string(),
            datatype: Some(crate::shape::xsd_nn("integer")),
            lang: None,
            dir: None,
        }));
    }
    Ok(Term::Literal(Literal {
        lexical: format_fixed(acc_scaled, acc_scale),
        datatype: Some(crate::shape::xsd_nn("decimal")),
        lang: None,
        dir: None,
    }))
}

/// xsd:decimal 词法 → (定点值, 小数位)（[+-]?(\d+(\.\d*)?|\.\d+)）
fn parse_decimal(lex: &str) -> Option<(i128, u32)> {
    let (neg, body) = match lex.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, lex.strip_prefix('+').unwrap_or(lex)),
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, f),
        None => (body, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let combined = format!("{int_part}{frac_part}");
    let v: i128 = if combined.is_empty() {
        0
    } else {
        combined.parse().ok()?
    };
    Some((if neg { -v } else { v }, frac_part.len() as u32))
}

/// 定点格式化（保 scale 位尾零——42.0/12.1 词法锚）
fn format_fixed(v: i128, scale: u32) -> String {
    if scale == 0 {
        return v.to_string();
    }
    let neg = v < 0;
    let digits = v.unsigned_abs().to_string();
    let pad = scale as usize + 1;
    let padded = format!("{digits:0>pad$}");
    let split = padded.len() - scale as usize;
    format!(
        "{}{}.{}",
        if neg { "-" } else { "" },
        &padded[..split],
        &padded[split..]
    )
}

/// xsd:integer 字面量构造
fn int_lit(v: i128) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(crate::shape::xsd_nn("integer")),
        lang: None,
        dir: None,
    })
}

/// xsd:boolean 字面量构造
fn bool_lit(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: if b { "true".into() } else { "false".into() },
        datatype: Some(crate::shape::xsd_nn("boolean")),
        lang: None,
        dir: None,
    })
}

/// 非负整数参数（shnex:limit/shnex:offset）
fn parse_usize(t: &Term, pred: &str) -> Result<usize, ShaclError> {
    match t {
        Term::Literal(l) => l.lexical.parse::<usize>().map_err(|_| {
            ShaclError::MalformedShape(format!("{pred} 须为非负整数字面量: {}", l.lexical))
        }),
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为非负整数字面量: {}",
            term_key(t)
        ))),
    }
}
