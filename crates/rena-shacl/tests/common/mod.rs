//! 测试夹具：Turtle 文本 → MemoryDataset（tenant=1，不变量 5）→ CoreValidator::validate

// 本模块被多个集成测试二进制各自编译（engine_targets 用 parse_quads、
// constraint_value 仅用 validate_str），未消费到的辅助函数按夹具惯例放行
#![allow(dead_code)]

use rena_rdf::parser::{turtle::TurtleParser, turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::Quad;
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::report::ValidationReport;
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

pub fn parse_quads(ttl: &str) -> Vec<Quad> {
    TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("turtle 解析")
}

/// RDF 1.2 Turtle-star 装载（`<< >>`/`{| |}` 语句注解词法；批 R T2 注解语义测试面）
pub fn parse_quads_star(ttl: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("turtle-star 解析")
}

pub fn validate_str(data: &str, shapes: &str) -> ValidationReport {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in parse_quads(data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&parse_quads(shapes)).expect("shapes 解析");
    let g = ds.default_graph().expect("default_graph");
    CoreValidator::new().validate(&g, &sg).expect("validate")
}

/// star 双图变体（数据图含 {| |} 语句注解时走此夹具；批 R T2）
pub fn validate_str_star(data: &str, shapes: &str) -> ValidationReport {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in parse_quads_star(data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&parse_quads_star(shapes)).expect("shapes 解析");
    let g = ds.default_graph().expect("default_graph");
    CoreValidator::new().validate(&g, &sg).expect("validate")
}

// ==================== 批 N：SHACL-SPARQL 委托桥（ADR-N1，共享夹具） ====================

use rena_rdf::term::{NamedNode, Term};
use rena_shacl::error::ShaclError;
use rena_shacl::fnexpr::{self, ExprFnBody, ExprFnIndex};
use rena_shacl::sparql_eval::{GraphViewShim, SnapshotDataset, SparqlEvaluator, SHAPES_GRAPH_IRI};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra_with_config, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::ReadOnlySnapshot;
use std::collections::HashMap;

/// SHACL-SPARQL 生产同构桥（rena-sparql 执行器承载；SHACL 1.2 prebinding lint 口径——
/// 命中即 EvalError → validate Err → sht:Failure 语义，ADR-N3）
pub struct ShaclSparqlBridge;

/// SHACL 1.1 历史兼容桥（w3c_shacl_suite 专用：启用 rena-sparql 的 SHACL 1.1 严格 prebinding lint，
/// 满足 unsupported-sparql-004 与 1.2 admission-hidden-prebound-subquery-draft 的互斥要求）
pub struct ShaclSparqlBridge11;

/// 自定义函数递归深度护栏（批 R T6-A3，ADR-R10）：函数体 SELECT/sparqlExpr
/// 内再调用自定义函数的嵌套封顶（自调用/互调用环防爆栈）
const MAX_FN_DEPTH: u32 = 32;

/// 函数体求值解析器（rena-sparql CustomFnResolver 实现；索引每次 run 自
/// $shapesGraph 命名图重建——桥零状态自新）
struct FnResolver {
    index: ExprFnIndex,
    depth: u32,
}

impl rena_sparql::exec::CustomFnResolver for FnResolver {
    fn knows(&self, iri: &str) -> bool {
        self.index.resolve(iri).is_some()
    }

    fn call(
        &self,
        graph: &dyn rena_storage::Graph,
        iri: &str,
        args: &[Term],
    ) -> Result<Option<Term>, rena_sparql::error::ExprError> {
        use rena_sparql::error::ExprError;
        if self.depth >= MAX_FN_DEPTH {
            return Err(ExprError::Value(format!(
                "自定义函数递归深度超限（{MAX_FN_DEPTH}）: {iri}"
            )));
        }
        // SHACL 1.2 §7.2（blankNodeArgument-001）：空白节点实参一律报错（行级值错误）
        if args.iter().any(|a| matches!(a, Term::BlankNode(_))) {
            return Err(ExprError::Value(format!(
                "自定义 SPARQL 函数 {iri} 禁止空白节点实参"
            )));
        }
        let decl = self
            .index
            .resolve(iri)
            .ok_or_else(|| ExprError::UnknownFunction(iri.to_string()))?;
        // 体求值错误一律行级值错误回落（BIND 不绑定/FILTER false——函数无值语义）
        let bound =
            fnexpr::bind_fn_args(decl, args).map_err(|e| ExprError::Value(e.to_string()))?;
        let shim = GraphViewShim(graph);
        match &decl.body {
            ExprFnBody::Shnex(node) => fnexpr::eval_fn_shnex_body(
                &self.index,
                decl,
                node,
                &shim,
                &bound,
                Some(&ShaclSparqlBridge),
            )
            .map_err(|e| ExprError::Value(e.to_string())),
            ExprFnBody::Select(text) => {
                let pb: HashMap<String, Term> = bound.iter().cloned().collect();
                let rows =
                    ShaclSparqlBridge::run_depth(text, &shim, &pb, "select", self.depth + 1, false)
                        .map_err(|e| ExprError::Value(e.to_string()))?;
                // singleInstanceOf-001：SELECT 体须恰产生 1 个非空解，0 解或多解均报错
                if rows.len() != 1 {
                    return Err(ExprError::Value(format!(
                        "自定义函数 {iri} SELECT 体须恰返回 1 个解（实际 {} 个）",
                        rows.len()
                    )));
                }
                let pb_keys: Vec<String> = bound.into_iter().map(|(k, _)| k).collect();
                fnexpr::extract_fn_result(&rows, &pb_keys)
                    .map(Some)
                    .ok_or_else(|| {
                        ExprError::Value(format!("自定义函数 {iri} SELECT 体结果未绑定"))
                    })
            }
            ExprFnBody::SparqlExpr(text) => {
                let q = fnexpr::sparql_expr_as_select(&decl.body_header, text);
                let pb: HashMap<String, Term> = bound.into_iter().collect();
                let rows =
                    ShaclSparqlBridge::run_depth(&q, &shim, &pb, "select", self.depth + 1, false)
                        .map_err(|e| ExprError::Value(e.to_string()))?;
                Ok(rows
                    .first()
                    .and_then(|r| r.get(fnexpr::FN_EXPR_OUT_VAR).cloned()))
            }
        }
    }
}

/// Term → TermPat（用于将 Term::Triple 预绑变量直接代入 BGP/Path 的 TripleTermPat）
fn term_to_pat(t: &Term) -> rena_sparql::ast::TermPat {
    use rena_sparql::ast::{TermPat, TripleTermPat};
    match t {
        Term::NamedNode(n) => TermPat::Iri(n.0.clone()),
        Term::BlankNode(b) => TermPat::BlankNode(b.clone()),
        Term::Literal(l) => {
            TermPat::Literal(l.lexical.clone(), l.datatype.clone(), l.lang.clone(), l.dir)
        }
        Term::Triple(tt) => TermPat::TripleTerm(Box::new(TripleTermPat {
            s: term_to_pat(tt.s()),
            p: TermPat::Iri(tt.p.0.clone()),
            o: term_to_pat(tt.o()),
        })),
    }
}

fn rewrite_triple_term_pat(tp: &mut rena_sparql::ast::TermPat, triples: &HashMap<String, Term>) {
    use rena_sparql::ast::{ReifiedTrail, TermPat};
    match tp {
        TermPat::Var(v) => {
            if let Some(t) = triples.get(v) {
                *tp = term_to_pat(t);
            }
        }
        TermPat::TripleTerm(tt) => {
            rewrite_triple_term_pat(&mut tt.s, triples);
            rewrite_triple_term_pat(&mut tt.p, triples);
            rewrite_triple_term_pat(&mut tt.o, triples);
        }
        TermPat::Reified(rt) => {
            rewrite_triple_term_pat(&mut rt.s, triples);
            rewrite_triple_term_pat(&mut rt.p, triples);
            rewrite_triple_term_pat(&mut rt.o, triples);
            for tr in &mut rt.trail {
                match tr {
                    ReifiedTrail::Reifier(r) => rewrite_triple_term_pat(r, triples),
                    ReifiedTrail::Block(pats) => {
                        for p in pats {
                            rewrite_triple_term_pat(&mut p.s, triples);
                            rewrite_triple_term_pat(&mut p.o, triples);
                        }
                    }
                }
            }
        }
        TermPat::Iri(_) | TermPat::Literal(..) | TermPat::BlankNode(_) => {}
    }
}

fn rewrite_triple_expr(expr: &mut algebra::Expr, triples: &HashMap<String, Term>) {
    use algebra::Expr;
    match expr {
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
        | Expr::Div(a, b) => {
            rewrite_triple_expr(a, triples);
            rewrite_triple_expr(b, triples);
        }
        Expr::Not(a) => rewrite_triple_expr(a, triples),
        Expr::FunctionCall { args, .. } => {
            for a in args {
                rewrite_triple_expr(a, triples);
            }
        }
        Expr::Exists(gp) | Expr::NotExists(gp) => rewrite_triple_prebound(gp, triples),
        Expr::Variable(_) | Expr::Term(_) => {}
    }
}

/// 若预绑映射含 `Term::Triple`（如 quoted focus），将 BGP/Path 中的变量项直接改写为
/// `TermPat::TripleTerm`，弥补 `rena-sparql` `substitute_term_pat` 暂不替换 Triple 变量的空隙
fn rewrite_triple_prebound(pat: &mut algebra::GraphPattern, prebound: &HashMap<String, Term>) {
    let triples: HashMap<String, Term> = prebound
        .iter()
        .filter(|(_, v)| matches!(v, Term::Triple(_)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if triples.is_empty() {
        return;
    }
    rewrite_triple_pat_inner(pat, &triples);
}

fn rewrite_triple_pat_inner(pat: &mut algebra::GraphPattern, triples: &HashMap<String, Term>) {
    use algebra::GraphPattern;
    match pat {
        GraphPattern::Bgp(tps) => {
            for tp in tps {
                rewrite_triple_term_pat(&mut tp.s, triples);
                rewrite_triple_term_pat(&mut tp.o, triples);
            }
        }
        GraphPattern::Path {
            subject, object, ..
        } => {
            rewrite_triple_term_pat(subject, triples);
            rewrite_triple_term_pat(object, triples);
        }
        GraphPattern::Filter { expr, inner } => {
            rewrite_triple_expr(expr, triples);
            rewrite_triple_pat_inner(inner, triples);
        }
        GraphPattern::LeftJoin { left, right, expr } => {
            rewrite_triple_pat_inner(left, triples);
            rewrite_triple_pat_inner(right, triples);
            if let Some(e) = expr {
                rewrite_triple_expr(e, triples);
            }
        }
        GraphPattern::Join(a, b) | GraphPattern::Union(a, b) | GraphPattern::Minus(a, b) => {
            rewrite_triple_pat_inner(a, triples);
            rewrite_triple_pat_inner(b, triples);
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Subquery { algebra: inner, .. }
        | GraphPattern::Distinct(inner)
        | GraphPattern::Reduced(inner)
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Service { inner, .. } => {
            rewrite_triple_pat_inner(inner, triples);
        }
        GraphPattern::Group { inner, .. } => {
            rewrite_triple_pat_inner(inner, triples);
        }
        GraphPattern::Extend { inner, expr, .. } => {
            rewrite_triple_expr(expr, triples);
            rewrite_triple_pat_inner(inner, triples);
        }
        GraphPattern::OrderBy { inner, conditions } => {
            for (e, _) in conditions {
                rewrite_triple_expr(e, triples);
            }
            rewrite_triple_pat_inner(inner, triples);
        }
        GraphPattern::Values { .. } | GraphPattern::Empty => {}
        _ => {}
    }
}

/// SHACL 1.2 prebinding 静态 lint：禁止 MINUS、SERVICE、含预绑变量的 VALUES，
/// 以及通过 BIND / 聚合 AS 重绑定预绑变量；允许局部 VALUES 与不重投影预绑变量的子查询
fn lint_shacl12_prebound(
    pat: &algebra::GraphPattern,
    pb: &std::collections::HashSet<String>,
) -> Result<(), String> {
    use algebra::GraphPattern;
    fn check_expr(
        expr: &algebra::Expr,
        pb: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        use algebra::Expr;
        match expr {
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
            | Expr::Div(a, b) => {
                check_expr(a, pb)?;
                check_expr(b, pb)
            }
            Expr::Not(a) => check_expr(a, pb),
            Expr::FunctionCall { args, .. } => {
                for a in args {
                    check_expr(a, pb)?;
                }
                Ok(())
            }
            Expr::Exists(gp) | Expr::NotExists(gp) => lint_shacl12_prebound(gp, pb),
            Expr::Variable(_) | Expr::Term(_) => Ok(()),
        }
    }
    match pat {
        GraphPattern::Minus(..) => Err("SHACL 1.2 prebinding 禁止 MINUS 子句".into()),
        GraphPattern::Service { .. } => Err("SHACL 1.2 prebinding 禁止 SERVICE 子句".into()),
        GraphPattern::Values { vars, .. } => {
            if let Some(v) = vars.iter().find(|v| pb.contains(&v.0)) {
                return Err(format!(
                    "SHACL 1.2 prebinding 禁止 VALUES 提及预绑变量 ?{}",
                    v.0
                ));
            }
            Ok(())
        }
        GraphPattern::Extend { inner, var, expr } => {
            if pb.contains(&var.0) {
                return Err(format!(
                    "SHACL 1.2 prebinding 禁止 BIND 重绑定预绑变量 ?{}",
                    var.0
                ));
            }
            check_expr(expr, pb)?;
            lint_shacl12_prebound(inner, pb)
        }
        GraphPattern::Group {
            inner,
            aggregations,
            ..
        } => {
            if let Some((v, _)) = aggregations.iter().find(|(v, _)| pb.contains(&v.0)) {
                return Err(format!(
                    "SHACL 1.2 prebinding 禁止聚合重绑定预绑变量 ?{}",
                    v.0
                ));
            }
            lint_shacl12_prebound(inner, pb)
        }
        GraphPattern::Filter { expr, inner } => {
            check_expr(expr, pb)?;
            lint_shacl12_prebound(inner, pb)
        }
        GraphPattern::LeftJoin { left, right, expr } => {
            lint_shacl12_prebound(left, pb)?;
            lint_shacl12_prebound(right, pb)?;
            if let Some(e) = expr {
                check_expr(e, pb)?;
            }
            Ok(())
        }
        GraphPattern::Join(a, b) | GraphPattern::Union(a, b) => {
            lint_shacl12_prebound(a, pb)?;
            lint_shacl12_prebound(b, pb)
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Subquery { algebra: inner, .. }
        | GraphPattern::Distinct(inner)
        | GraphPattern::Reduced(inner)
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Slice { inner, .. } => lint_shacl12_prebound(inner, pb),
        GraphPattern::OrderBy { inner, conditions } => {
            for (e, _) in conditions {
                check_expr(e, pb)?;
            }
            lint_shacl12_prebound(inner, pb)
        }
        GraphPattern::Bgp(_) | GraphPattern::Path { .. } | GraphPattern::Empty => Ok(()),
        _ => Ok(()),
    }
}

fn lint_prebound(
    pat: &algebra::GraphPattern,
    pb: &std::collections::HashSet<String>,
    legacy_11: bool,
) -> Result<(), ShaclError> {
    if legacy_11 {
        rena_sparql::exec::prebound::lint_prebound_query(pat, pb).map_err(ShaclError::EvalError)
    } else {
        lint_shacl12_prebound(pat, pb).map_err(ShaclError::EvalError)
    }
}

fn build_custom_fn(
    data: &dyn ReadOnlySnapshot,
    depth: u32,
) -> Result<Option<std::sync::Arc<dyn rena_sparql::exec::CustomFnResolver + Send + Sync>>, ShaclError>
{
    let shapes_quads: Vec<_> = data
        .quads_in_graph(&NamedNode::new(SHAPES_GRAPH_IRI), None, None, None)
        .collect();
    let fn_index = fnexpr::expression_fn_index(&shapes_quads)?;
    if fn_index.is_empty() {
        Ok(None)
    } else {
        Ok(Some(std::sync::Arc::new(FnResolver {
            index: fn_index,
            depth,
        })))
    }
}

impl ShaclSparqlBridge {
    fn run(
        query: &str,
        data: &dyn ReadOnlySnapshot,
        prebound: &HashMap<String, Term>,
        want_form: &str, // 深审 M-2：形态一致性（"select"/"ask"）
    ) -> Result<Vec<rena_sparql::exec::Bindings>, ShaclError> {
        Self::run_depth(query, data, prebound, want_form, 0, false)
    }

    /// 深度种子变体（批 R T6-A3）：函数体求值的递归调用携带嵌套深度
    fn run_depth(
        query: &str,
        data: &dyn ReadOnlySnapshot,
        prebound: &HashMap<String, Term>,
        want_form: &str,
        depth: u32,
        legacy_11: bool,
    ) -> Result<Vec<rena_sparql::exec::Bindings>, ShaclError> {
        let ds = SnapshotDataset::new(data, 1);
        let q =
            parse_query(query).map_err(|e| ShaclError::EvalError(format!("SPARQL 解析: {e}")))?;
        let mut alg = algebra::translate(&q)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL 翻译: {e}")))?;
        // 深审 M-2：查询形态与调用形态一致性校验（sh:select 必 SELECT /
        // sh:ask 必 ASK——CONSTRUCT/DESCRIBE 文本不静默按 WHERE 执行）
        let form_ok = matches!(
            (&alg.form, want_form),
            (rena_sparql::algebra::QueryForm::Select { .. }, "select")
                | (rena_sparql::algebra::QueryForm::Ask, "ask")
                | (
                    rena_sparql::algebra::QueryForm::Construct { .. },
                    "construct"
                )
        );
        if !form_ok {
            return Err(ShaclError::EvalError(format!(
                "查询形态与调用形态不符（期望 {want_form}）"
            )));
        }
        let pb: std::collections::HashSet<String> = prebound.keys().cloned().collect();
        lint_prebound(&alg.pattern, &pb, legacy_11)?;
        rewrite_triple_prebound(&mut alg.pattern, prebound);
        let custom_fn = build_custom_fn(data, depth)?;
        let cfg = ExecConfig {
            union_default: false,
            prebound: if prebound.is_empty() {
                None
            } else {
                Some(prebound.clone())
            },
            custom_fn,
            embedding_index: None,
            // 批 AQ（ADR-AQ3）：rena-sparql ExecConfig 加字段的机械编译修复
            //（SHACL 委托面无神经打分注入——零行为改动；台账 batchAQ 边界注记）
            score_registry: None,
            // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
            stats: None,
            score_stats_sink: None,
            score_cache_probe: None,
            service_executor: None,
            disable_wcoj: false,
        };
        execute_algebra_with_config(&ds, &alg, &cfg)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL 执行: {e}")))
    }

    fn construct_with_mode(
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
        legacy_11: bool,
    ) -> Result<Vec<Quad>, ShaclError> {
        let q =
            parse_query(query).map_err(|e| ShaclError::EvalError(format!("SPARQL 解析: {e}")))?;
        let mut alg = algebra::translate(&q)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL 翻译: {e}")))?;
        if !matches!(&alg.form, rena_sparql::algebra::QueryForm::Construct { .. }) {
            return Err(ShaclError::EvalError(
                "查询形态与调用形态不符（期望 construct）".into(),
            ));
        }
        let pb: std::collections::HashSet<String> = prebound.keys().cloned().collect();
        lint_prebound(&alg.pattern, &pb, legacy_11)?;
        rewrite_triple_prebound(&mut alg.pattern, prebound);
        let custom_fn = build_custom_fn(data, 0)?;
        let ds = SnapshotDataset::new(data, 1);
        let cfg = ExecConfig {
            union_default: false,
            prebound: if prebound.is_empty() {
                None
            } else {
                Some(prebound.clone())
            },
            custom_fn,
            embedding_index: None,
            // 批 AQ（ADR-AQ3）：rena-sparql ExecConfig 加字段的机械编译修复
            //（SHACL 委托面无神经打分注入——零行为改动；台账 batchAQ 边界注记）
            score_registry: None,
            // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
            stats: None,
            score_stats_sink: None,
            score_cache_probe: None,
            service_executor: None,
            disable_wcoj: false,
        };
        let rows = execute_algebra_with_config(&ds, &alg, &cfg)
            .map_err(|e| ShaclError::EvalError(format!("SPARQL 执行: {e}")))?;
        Ok(rena_sparql::results::construct_to_quads(&alg, &rows))
    }
}

impl SparqlEvaluator for ShaclSparqlBridge {
    fn select(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<HashMap<String, Term>>, ShaclError> {
        Self::run(query, data, prebound, "select")
    }

    fn ask(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<bool, ShaclError> {
        let rows = Self::run(query, data, prebound, "ask")?;
        Ok(!rows.is_empty())
    }

    /// CONSTRUCT 委托（批 S T5，ADR-S4）：sh:SPARQLRule 执行面——绑定行经
    /// construct_to_quads 实例化（fresh reifier/annotation 批 Q1 通路内建）
    fn construct(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<Quad>, ShaclError> {
        Self::construct_with_mode(data, query, prebound, false)
    }

    /// shnex-sparql 单函数委托（批 R T4 / ADR-R3 修订①）：常量项表达式通路
    /// （bnode/triple term 不经查询文本序列化）→ rena-sparql 求值单源
    fn eval_fn(
        &self,
        data: &dyn ReadOnlySnapshot,
        fn_local: &str,
        args: &[Option<Term>],
    ) -> Result<Option<Term>, ShaclError> {
        let mapped_fn = match fn_local {
            "encode-for-uri" => "encode",
            "now" if args.is_empty() => {
                let rows = self.select(data, "SELECT (NOW() AS ?out) WHERE {}", &HashMap::new())?;
                return Ok(rows.first().and_then(|r| r.get("out").cloned()));
            }
            "rand" if args.is_empty() => {
                let rows =
                    self.select(data, "SELECT (RAND() AS ?out) WHERE {}", &HashMap::new())?;
                return Ok(rows.first().and_then(|r| r.get("out").cloned()));
            }
            other => other,
        };
        let ds = SnapshotDataset::new(data, 1);
        let g = ds
            .default_graph()
            .map_err(|e| ShaclError::EvalError(format!("数据集快照: {e}")))?;
        rena_sparql::exec::eval_shnex_sparql_fn(&g, mapped_fn, args.to_vec())
            .map_err(|e| ShaclError::EvalError(format!("sparql:{fn_local} 求值: {e}")))
    }
}

impl SparqlEvaluator for ShaclSparqlBridge11 {
    fn select(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<HashMap<String, Term>>, ShaclError> {
        ShaclSparqlBridge::run_depth(query, data, prebound, "select", 0, true)
    }

    fn ask(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<bool, ShaclError> {
        let rows = ShaclSparqlBridge::run_depth(query, data, prebound, "ask", 0, true)?;
        Ok(!rows.is_empty())
    }

    fn construct(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<Quad>, ShaclError> {
        ShaclSparqlBridge::construct_with_mode(data, query, prebound, true)
    }

    fn eval_fn(
        &self,
        data: &dyn ReadOnlySnapshot,
        fn_local: &str,
        args: &[Option<Term>],
    ) -> Result<Option<Term>, ShaclError> {
        ShaclSparqlBridge.eval_fn(data, fn_local, args)
    }
}
