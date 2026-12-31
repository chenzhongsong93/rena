//! SHACL 1.2 自定义表达式函数（批 R T6-A3，ADR-R10）：
//! `sh:ListParameterExpressionFunction` 声明解析 + 调用面求值助手。
//!
//! 形态锚（sparql/functions 三例实读）：
//! - 声明 = `a sh:ListParameterExpressionFunction` 节点；参数经
//!   `sh:parameter [ sh:path shnex:argN ]` 声明（N = 位序索引；sh:optional true
//!   + sh:defaultValue 支持，langLabelCount 实证）；
//! - 调用位 = SPARQL 文本内 IRI 函数调用（`BIND(ex:instanceCount(ex:Name) AS
//!   ?value)`）——rena-sparql CustomFnResolver 钩放行+求值，桥承载本模块；
//! - 体三形态（sh:bodyExpression 节点）：
//!   ① shnex 表达式体（instanceCount：`[ shnex:count [ shnex:instancesOf
//!      [ shnex:arg 0 ] ] ]`——`shnex:arg <i>` 引用第 i 实参，nodeexpr 求值）；
//!   ② sh:select 体（langLabelCount：完整 SELECT，`$argN` 预绑实参，
//!   首行首个非预绑变量绑定 = 返回值）；
//!   ③ sh:sparqlExpr 体（spacedConcat：表达式文本，合成
//!   `SELECT (<expr> AS ?rena_fnexpr_out) WHERE {}` 求值）。
//! - 实参缺省：optional+defaultValue → 绑默认值；optional 无默认 → 不绑；
//!   非 optional 缺省/调用位实参未绑 → 调用整体无值（v4 `bound(?v4)=false`
//!   实证——未绑实参在 eval_expr 层已按值错误回落，不达本模块）。
//!
//! 装配：桥（tests/common + rena-fuseki）在每次 select/ask 前从数据快照的
//! $shapesGraph 命名图（SHAPES_GRAPH_IRI）收集四元组调 `expression_fn_index`
//! 构建索引——桥零状态、索引随图自新；空索引（1.1 全语料）→ 不装钩零行为变化。

use crate::error::ShaclError;
use crate::nodeexpr::{eval_node_expr, Scope};
use crate::shape::{objects, sh, term_key, ShapesGraph};
use crate::sparql_eval::SparqlEvaluator;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::HashMap;

const SHNEX: &str = "http://www.w3.org/ns/shacl-node-expr#";

/// 函数参数声明（sh:parameter [ sh:path shnex:argN ] 形态）
#[derive(Debug, Clone, PartialEq)]
pub struct ExprFnParam {
    /// 位序索引（shnex:argN 的 N）
    pub index: usize,
    /// sh:optional true（缺省不绑/吃 defaultValue；false 缺省 → 调用无值）
    pub optional: bool,
    /// sh:defaultValue（optional 缺省时绑此值，langLabelCount "en" 实证）
    pub default: Option<Term>,
}

/// 函数体形态（sh:bodyExpression 节点内容分派）
#[derive(Debug, Clone, PartialEq)]
pub enum ExprFnBody {
    /// shnex 表达式体（结构面在 index.quads 内，nodeexpr 求值）
    Shnex(Term),
    /// sh:select 完整体（前缀头已展开；$argN 预绑）
    Select(String),
    /// sh:sparqlExpr 表达式文本（裸文本；前缀头在 decl.body_header，
    /// 调用时经 sparql_expr_as_select 合成 SELECT 求值）
    SparqlExpr(String),
}

/// 单个 ListParameterExpressionFunction 声明
#[derive(Debug, Clone, PartialEq)]
pub struct ExprFnDecl {
    /// 函数 IRI（调用位函数名）
    pub iri: String,
    /// 参数声明（按 index 升序）
    pub params: Vec<ExprFnParam>,
    /// 体
    pub body: ExprFnBody,
    /// 体节点前缀头（sh:prefixes 展开；Select/SparqlExpr 体合成用）
    pub body_header: String,
}

/// 函数索引（桥每次 run 从 $shapesGraph 命名图重建——桥零状态自新口径）
#[derive(Debug, Clone)]
pub struct ExprFnIndex {
    /// 声明集（IRI 排序，确定性）
    pub fns: Vec<ExprFnDecl>,
    /// shapes 图原始四元组（shnex 体结构面：函数 bnode 谓宾/列表链）
    pub quads: Vec<Quad>,
    /// 重建的 ShapesGraph（nodeexpr 形状引用面——conformsToShape/filterShape 等）
    pub shapes: ShapesGraph,
}

impl ExprFnIndex {
    /// IRI 查声明
    pub fn resolve(&self, iri: &str) -> Option<&ExprFnDecl> {
        self.fns.iter().find(|d| d.iri == iri)
    }

    /// 是否空索引（空 → 桥不装钩，1.1/无函数图零行为变化）
    pub fn is_empty(&self) -> bool {
        self.fns.is_empty()
    }
}

/// sh:ListParameterExpressionFunction 声明解析（shapes 图四元组 → 索引）。
/// 非函数图（无该类型声明）→ 空索引 Ok；声明畸形（体缺失/多体/参数索引
/// 非整数）→ Err fail-closed。
pub fn expression_fn_index(quads: &[Quad]) -> Result<ExprFnIndex, ShaclError> {
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let rdf_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let fn_class = sh("ListParameterExpressionFunction");
    let mut fns: Vec<ExprFnDecl> = Vec::new();
    // 确定性序：subject 键排序
    let mut keys: Vec<&String> = by_subject.keys().collect();
    keys.sort();
    for key in keys {
        let sq = &by_subject[key];
        let is_fn = objects(sq, &rdf_type)
            .iter()
            .any(|t| matches!(t, Term::NamedNode(n) if *n == fn_class));
        if !is_fn {
            continue;
        }
        let Term::NamedNode(iri) = &sq[0].s else {
            return Err(ShaclError::MalformedShape(
                "ListParameterExpressionFunction 声明主体须为 IRI".into(),
            ));
        };
        // 参数声明
        let mut params: Vec<ExprFnParam> = Vec::new();
        for p in objects(sq, &sh("parameter")) {
            let Some(psq) = by_subject.get(&term_key(&p)) else {
                continue;
            };
            let Some(path) = objects(psq, &sh("path")).first().cloned() else {
                continue;
            };
            let Term::NamedNode(path_nn) = path else {
                continue;
            };
            // shnex:argN → 位序索引
            let Some(idx_str) = path_nn
                .0
                .strip_prefix(SHNEX)
                .and_then(|l| l.strip_prefix("arg"))
            else {
                continue;
            };
            let index: usize = idx_str.parse().map_err(|_| {
                ShaclError::MalformedShape(format!("函数参数索引非整数: {}", path_nn.0))
            })?;
            let optional = objects(psq, &sh("optional"))
                .iter()
                .any(|t| matches!(t, Term::Literal(l) if l.lexical == "true"));
            let default = objects(psq, &sh("defaultValue")).first().cloned();
            params.push(ExprFnParam {
                index,
                optional,
                default,
            });
        }
        params.sort_by_key(|p| p.index);
        // 体（sh:bodyExpression 恰一条）
        let bodies = objects(sq, &sh("bodyExpression"));
        if bodies.len() != 1 {
            return Err(ShaclError::MalformedShape(format!(
                "函数 {} 须恰一条 sh:bodyExpression（{} 条）",
                iri.0,
                bodies.len()
            )));
        }
        let body_node = bodies[0].clone();
        let Some(bsq) = by_subject.get(&term_key(&body_node)) else {
            return Err(ShaclError::MalformedShape(format!(
                "函数 {} 体节点未定义: {}",
                iri.0,
                term_key(&body_node)
            )));
        };
        let header = crate::shape::sparql::resolve_prefix_header(&by_subject, &body_node);
        let selects = objects(bsq, &sh("select"));
        let exprs = objects(bsq, &sh("sparqlExpr"));
        let body_header = header.clone();
        let body = match (selects.len(), exprs.len()) {
            (1, 0) => match &selects[0] {
                Term::Literal(l) => ExprFnBody::Select(format!("{header}{}", l.lexical)),
                other => {
                    return Err(ShaclError::MalformedShape(format!(
                        "函数 {} 体 sh:select 非字面量: {}",
                        iri.0,
                        term_key(other)
                    )))
                }
            },
            (0, 1) => match &exprs[0] {
                Term::Literal(l) => ExprFnBody::SparqlExpr(l.lexical.clone()),
                other => {
                    return Err(ShaclError::MalformedShape(format!(
                        "函数 {} 体 sh:sparqlExpr 非字面量: {}",
                        iri.0,
                        term_key(other)
                    )))
                }
            },
            (0, 0) => ExprFnBody::Shnex(body_node),
            _ => {
                return Err(ShaclError::MalformedShape(format!(
                    "函数 {} 体 sh:select 与 sh:sparqlExpr 互斥",
                    iri.0
                )))
            }
        };
        fns.push(ExprFnDecl {
            iri: iri.0.clone(),
            params,
            body,
            body_header,
        });
    }
    fns.sort_by_key(|d| d.iri.clone());
    // shnex 体求值面：重建 ShapesGraph（同 quad 集外层 runner 已解析成功——
    // 重建失败 = 数据图版本偏差，fail-closed Err）
    let shapes = ShapesGraph::from_quads(quads)?;
    Ok(ExprFnIndex {
        fns,
        quads: quads.to_vec(),
        shapes,
    })
}

/// 实参位绑定（调用位已求值实参 → 按参数声明位序对齐）：
/// 位内 → 绑；缺省 optional+default → 绑默认；缺省 optional 无默认 → 不绑；
/// 缺省非 optional / 实参多于声明位 → Err（调用无值语义由调用侧回落）
pub fn bind_fn_args(
    decl: &ExprFnDecl,
    call_args: &[Term],
) -> Result<Vec<(String, Term)>, ShaclError> {
    if call_args.len() > decl.params.len() {
        return Err(ShaclError::EvalError(format!(
            "函数 {} 实参数 {} 超声明位数 {}",
            decl.iri,
            call_args.len(),
            decl.params.len()
        )));
    }
    let mut out: Vec<(String, Term)> = Vec::new();
    for (i, arg) in call_args.iter().enumerate() {
        out.push((format!("arg{i}"), arg.clone()));
    }
    for p in &decl.params {
        if p.index < call_args.len() {
            continue; // 已由实参位绑定
        }
        match (&p.default, p.optional) {
            (Some(d), _) => out.push((format!("arg{}", p.index), d.clone())),
            (None, true) => {} // optional 缺省 → 不绑
            (None, false) => {
                return Err(ShaclError::EvalError(format!(
                    "函数 {} 非 optional 参数 arg{} 缺省",
                    decl.iri, p.index
                )))
            }
        }
    }
    Ok(out)
}

/// shnex 体求值（instanceCount 形态）：Scope.vars = argN 绑定集，
/// eval_node_expr 消费体结构；0 结果 → None（调用位 unbound）；
/// 1 → Some；>1 → Err fail-closed（SPARQL 调用位须标量）
pub fn eval_fn_shnex_body(
    index: &ExprFnIndex,
    decl: &ExprFnDecl,
    body_node: &Term,
    data: &dyn rena_storage::ReadOnlySnapshot,
    args: &[(String, Term)],
    sparql: Option<&dyn SparqlEvaluator>,
) -> Result<Option<Term>, ShaclError> {
    let scope = Scope {
        focus: None,
        vars: args
            .iter()
            .map(|(k, v)| (k.clone(), vec![v.clone()]))
            .collect(),
    };
    let results = eval_node_expr(body_node, data, &index.shapes, &index.quads, &scope, sparql)?;
    match results.len() {
        0 => Ok(None),
        1 => Ok(results.into_iter().next()),
        _ => Err(ShaclError::EvalError(format!(
            "函数 {} 体多结果 {} 个（SPARQL 调用位须标量）",
            decl.iri,
            results.len()
        ))),
    }
}

/// sh:sparqlExpr 体 → SELECT 合成（spacedConcat 形态）：表达式文本外套
/// 投影，$argN 经 prebound 代入；结果变量名固定 __rena_fnexpr_out
// 命名不得带  前缀（批 Q1b parser 内部名空间词法护栏）
pub const FN_EXPR_OUT_VAR: &str = "rena_fnexpr_out";

pub fn sparql_expr_as_select(header: &str, expr_text: &str) -> String {
    // 头注：PREFIX 头必须在 SELECT 前；表达式文本仅嵌投影位
    format!("{header}SELECT ({expr_text} AS ?{FN_EXPR_OUT_VAR}) WHERE {{}}")
}

/// 从 SELECT 体结果行提取函数返回值：跳过 argN 预绑键，排序取首（确定性）；
/// 空行集/首行无值 → None（调用位 unbound）
pub fn extract_fn_result(rows: &[HashMap<String, Term>], prebound_keys: &[String]) -> Option<Term> {
    let row = rows.first()?;
    let mut keys: Vec<&String> = row.keys().filter(|k| !prebound_keys.contains(k)).collect();
    keys.sort();
    keys.first().and_then(|k| row.get(*k)).cloned()
}

/// shnex:arg 位序索引字面量解析（nodeexpr arg 臂复用）：Term → usize
pub fn parse_arg_index(t: &Term) -> Result<usize, ShaclError> {
    match t {
        Term::Literal(Literal { lexical, .. }) => lexical
            .parse()
            .map_err(|_| ShaclError::MalformedShape(format!("shnex:arg 索引非整数: {lexical}"))),
        other => Err(ShaclError::MalformedShape(format!(
            "shnex:arg 参数须为整数字面量: {}",
            term_key(other)
        ))),
    }
}
