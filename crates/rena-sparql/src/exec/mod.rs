//! 执行器入口：Algebra→PhysicalOp→执行（批 D T4 重写，volcano 迭代器模型 §3.2.3）
//!
//! 双路径并存：
//! - `execute_select`（`legacy` 模块）：P0 兼容入口，AST 直连嵌套循环，
//!   rena-fuseki / rena 在用，行为冻结；
//! - `execute_algebra` / `execute_algebra_with_service`：T4 新路径，
//!   Algebra→优化（T5 Optimizer 三 pass 管线，启发式权重表）→物理计划
//!   （`physical::plan`）→执行。
//!
//! 模块：legacy（P0 兼容）→ physical（物理算子+计划+执行分发）→ join（join 算法，
//! 含 WCOJ 占位 ADR-D7）→ service（SERVICE 联邦 mock，ADR-D9）→ path（Property Path
//! v1 BFS，T6，ADR-D8）。

pub mod analyze;
pub(crate) mod batch_decode;
pub(crate) mod distinct_topk;
pub(crate) mod dyn_range_filter;
pub mod explain;
pub mod guard;
pub mod join;
pub mod legacy;
pub(crate) mod morsel;
pub mod numtower;
pub mod path;
pub mod physical;
pub(crate) mod pos_group_topk;
pub mod ppr;
pub mod prebound;
pub mod range_pushdown;
pub(crate) mod semi_join;
pub(crate) mod semi_join_shared_attr;
pub mod service;
// 批 CE-A1（ADR-CE2）：SERVICE inner 计划 → SPARQL 文本序列化（子集，
// fail-closed）——service.rs 的远端查询文本单源
pub(crate) mod service_serialize;
pub(crate) mod simd_ops;
pub mod slot;
pub(crate) mod slot_expr;
pub(crate) mod stream;
pub(crate) mod vec_agg;
pub(crate) mod vec_batch;
pub(crate) mod vec_filter;
pub(crate) mod vec_inl;
pub(crate) mod vec_join;
pub(crate) mod vec_sort;
pub(crate) mod wcoj;

pub use legacy::{execute_select, Bindings};
// 批 R T4（ADR-R3）：shnex-sparql 委托求值入口——rena-shacl SparqlEvaluator::eval_fn
// 双桥（tests/common + rena-fuseki）单源承载；
// 批 S2 T1（ADR-S2-2）：eval_srl_fn——rena-owl SrlFnEvaluator 双桥同构单源
pub use physical::{eval_shnex_sparql_fn, eval_srl_fn, CustomFnResolver};

use crate::algebra::{Algebra, QueryForm};
use crate::error::QueryError;
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph};

/// 执行配置（批 I T2，ADR-I1）：数据集级 unionDefaultGraph 开关。
///
/// 默认关（标准 SPARQL 语义，回归底盘）；开时无 GRAPH 的 BGP / Property Path
/// 扫描在「默认图 ∪ 全部命名图」上匹配（同 (s,p,o) 去重）；GRAPH 子句语义
/// 不变（GRAPH <g> 只扫 g，GRAPH ?g 仍逐图绑定枚举命名图），写语义不变
/// （INSERT 不带 GRAPH 仍写默认图；delete/update 不经 union 视图——
/// update.rs WHERE 求值走 `execute_algebra` 默认配置，见 L224）。
#[derive(Clone, Default)]
pub struct ExecConfig {
    /// unionDefaultGraph：true = 裸 BGP 匹并集；false（默认）= 只匹默认图
    pub union_default: bool,
    /// 预绑定种子行（批 N T1，Debt #14 委托通路，ADR-N2）：SHACL-SPARQL
    /// pre-binding（§6.4.1）机制——Some(非空) 时计划外裹 Join(Values(种子行),
    /// plan) 单子行连接（种子变量在模式中 → 等值过滤；不在 → 逐行携带；
    /// 冲突 → 零行）；None/空 = 现状。SPQ-112 锁
    pub prebound: Option<Bindings>,
    /// 自定义函数解析钩（批 R T6-A3，ADR-R10）：SHACL 1.2
    /// sh:ListParameterExpressionFunction 宿主桥注入；None = 未知函数恒
    /// UnknownFunction 静态拒绝（现状）。SPQ-180 锁
    pub custom_fn: Option<std::sync::Arc<dyn CustomFnResolver + Send + Sync>>,
    /// 批 AK（ADR-AK3）：HNSW 索引注入缓存（rena:knn_ann 跨查询复用）——
    /// Some 时 KnnAnnScan 算子先经此解析共享索引（(图, 维度) → 索引）；
    /// 解析 None 或图上下文不适用（显式数据集/union 视图下的默认图、
    /// FROM NAMED 不可达图）→ 回退算子内建惰性路径（批 AH 行为不变）。
    /// rena-sparql 不依赖装配层类型——闭包注入（fuseki AppState per-dataset
    /// 缓存装配点在 routes.rs ExecConfig 组装处；解析器可携世代惰性重建）
    pub embedding_index: Option<std::sync::Arc<physical::HnswIndexProvider>>,
    /// 批 AQ（ADR-AQ3）：rena:score 神经打分解析器注入——"name@version" →
    /// physical::ScoreHandle；None = 无注入（ScoreScan 算子 ScorerNotFound
    /// **报错不静默退化**，深查 §6.1）。rena-sparql 不依赖 rena-neurosym
    /// 类型（依赖方向相反——NeuralScorer 适配闭包的装配点在 fuseki/测试侧，
    /// 同 embedding_index/custom_fn 注入模式）
    pub score_registry: Option<std::sync::Arc<physical::ScoreResolver>>,
    /// 批 BB（ADR-BB2）：基数估计统计注入——Some 时 execute 装配点的
    /// optimizer estimator 用注入统计（统计驱动基数映射——批 BA 映射生效）；
    /// None = 现状逐字（HeuristicEstimator stats None 权重表路径不动）。
    /// 装配点 = fuseki AppState per-dataset 统计缓存（世代惰性对齐）
    pub stats: Option<std::sync::Arc<dyn crate::optimize::StatisticsProvider + Send + Sync>>,
    /// 批 BB（ADR-BB3）：scorer 调用运行时统计收集槽（EXPLAIN ANALYZE 面）；
    /// None = 零开销现状；Some 时 ScoreScan/ScorePipe 的 handle.call 处逐批
    /// 记录（model/候选数/耗时）——查询后可读（explain_analyze 消费）
    pub score_stats_sink: Option<std::sync::Arc<physical::ScoreExecStats>>,
    /// 批 BC（ADR-BC3）：打分缓存命中率探针（(hits, misses) 累计——装配层
    /// 注入读 CachedScorer::CacheCounters）；None = analyze 输出省略 cache 字段
    pub score_cache_probe: Option<std::sync::Arc<ScoreCacheProbe>>,
    /// 批 CE-A1（ADR-CE2，P3 #4 移门回拉）：SERVICE 远端执行器注入——
    /// Some 时 inner 计划序列化为 SPARQL 文本经其求值（零网络红线：
    /// HTTP 实现归 rena-fuseki 装配层；w3c runner 注入 loopback 自宿主
    /// 实现）；None = SERVICE 非 SILENT fail-closed Err、SILENT 单位空解
    /// （W3C service6/7 语义锚）
    pub service_executor: Option<std::sync::Arc<dyn service::ServiceExecutor>>,
    /// 批 CE-A1（P2 #17 移门回拉）：WCOJ 路由开关——false（默认）= 环形
    /// BGP 满足 AGM×4 < 二元估计时改写 Leapfrog 多路 join；true = 禁用
    /// （对拍/回归锚通道——结果集与二元路径逐字一致由 SPQ-285~290 锁）
    pub disable_wcoj: bool,
}

/// 批 BD（ADR-BD3）：缓存命中率探针形态——(model, hits, misses) 列表
pub type ScoreCacheProbe = dyn Fn() -> Vec<(String, u64, u64)> + Send + Sync;

impl std::fmt::Debug for ExecConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecConfig")
            .field("union_default", &self.union_default)
            .field("prebound", &self.prebound)
            .field("custom_fn", &self.custom_fn.as_ref().map(|_| "<resolver>"))
            .field(
                "embedding_index",
                &self.embedding_index.as_ref().map(|_| "<hnsw>"),
            )
            .field(
                "score_registry",
                &self.score_registry.as_ref().map(|_| "<resolver>"),
            )
            .field("stats", &self.stats.as_ref().map(|_| "<stats>"))
            .field(
                "score_stats_sink",
                &self.score_stats_sink.as_ref().map(|_| "<sink>"),
            )
            .field(
                "score_cache_probe",
                &self.score_cache_probe.as_ref().map(|_| "<probe>"),
            )
            .field(
                "service_executor",
                &self.service_executor.as_ref().map(|_| "<service>"),
            )
            .field("disable_wcoj", &self.disable_wcoj)
            .finish()
    }
}

/// 执行结果枚举（批 D T7，ADR-D11：按 QueryForm 路由序列化）
///
/// SELECT→绑定行；ASK→布尔；CONSTRUCT/DESCRIBE→实例化/描述出的 Quad 列表
/// （RDF 序列化由调用方按批 C `RdfSerializer` 完成）。
#[derive(Debug)]
pub enum QueryResult {
    Select(Vec<Bindings>),
    Ask(bool),
    Construct(Vec<Quad>),
    Describe(Vec<Quad>),
}

/// 按 QueryForm 分派结果形态的执行入口（T7）：
/// 底层仍走 `execute_algebra` 产绑定行，再按形态折叠——
/// Ask 判行非空；Construct 模板实例化；Describe 对称闭合。
pub fn execute_query<D: Dataset>(ds: &D, alg: &Algebra) -> Result<QueryResult, QueryError> {
    execute_query_with_config(ds, alg, &ExecConfig::default())
}

/// 带执行配置的形态分派入口（批 I T2）：形态折叠与 `execute_query` 同路，
/// 底层绑定行求值按 `cfg` 注入 union 视图
pub fn execute_query_with_config<D: Dataset>(
    ds: &D,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<QueryResult, QueryError> {
    let rows = execute_algebra_with_config(ds, alg, cfg)?;
    Ok(match &alg.form {
        QueryForm::Select { .. } => QueryResult::Select(rows),
        QueryForm::Ask => QueryResult::Ask(!rows.is_empty()),
        QueryForm::Construct { .. } => {
            let quads = crate::results::construct_to_quads(alg, &rows);
            if crate::exec::guard::current_memory_lease().is_some() {
                let mut quad_bytes = 0u64;
                for q in &quads {
                    quad_bytes =
                        quad_bytes.saturating_add(crate::exec::guard::estimate_quad_bytes(q));
                }
                crate::exec::guard::charge_current_memory(quad_bytes).map_err(QueryError::from)?;
            }
            QueryResult::Construct(quads)
        }
        QueryForm::Describe { .. } => {
            let quads = crate::results::describe_to_quads(ds, alg, &rows);
            if crate::exec::guard::current_memory_lease().is_some() {
                let mut quad_bytes = 0u64;
                for q in &quads {
                    quad_bytes =
                        quad_bytes.saturating_add(crate::exec::guard::estimate_quad_bytes(q));
                }
                crate::exec::guard::charge_current_memory(quad_bytes).map_err(QueryError::from)?;
            }
            QueryResult::Describe(quads)
        }
    })
}

/// Algebra→物理计划→执行（无 SERVICE executor：SERVICE 非 SILENT fail-closed
/// Err、SILENT 单位空解——批 CE-A1 mock 退役后语义）
pub fn execute_algebra<D: Dataset>(ds: &D, alg: &Algebra) -> Result<Vec<Bindings>, QueryError> {
    execute_algebra_full(ds, alg, &ExecConfig::default())
}

/// 带执行配置的 Algebra 执行入口（批 I T2）：与 `execute_algebra` 同一装配点，
/// 仅 ExecCtx.union_default 按 `cfg` 注入
pub fn execute_algebra_with_config<D: Dataset>(
    ds: &D,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<Vec<Bindings>, QueryError> {
    execute_algebra_full(ds, alg, cfg)
}

/// 执行装配唯一点（named_graphs 收集 → ExecCtx 构造 → optimizer 三 pass →
/// physical::plan → physical::execute）。批 I T2 注：ExecCtx 生产构造点仅此
/// 一处（grep 实锤；测试构造另有两处：tests/optimize.rs、
/// tests/spq_k_exists_profile.rs——T2 双审修复 A 观察回刷），union 开关经此
/// 注入即全链路生效，update 侧 WHERE 求值经 `execute_algebra` 默认配置自然
/// 不经 union 视图（评审 I-4，无 update 分派改动）。
/// 批 CE-A1（ADR-CE2）：mock 闭包通路退役——SERVICE 经
/// `ExecConfig.service_executor` trait 注入（零网络红线保持）。
fn execute_algebra_full<D: Dataset>(
    ds: &D,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<Vec<Bindings>, QueryError> {
    let g = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    execute_algebra_on_graph(&g, alg, cfg)
}

/// 预编译可复用物理执行计划（仅承接只读 SELECT / ASK；每次执行重建 fresh `ExecCtx`）。
pub struct CompiledSelectAskPlan {
    pub is_ask: bool,
    pub vars: Vec<String>,
    pub physical: std::sync::Arc<physical::PhysicalOp>,
    pub var_layout: std::sync::Arc<slot::VarLayout>,
    pub from_default: Vec<NamedNode>,
    pub from_named: Vec<NamedNode>,
    pub needs_hnsw: bool,
    pub needs_custom_fn: bool,
    pub needs_score: bool,
    pub needs_service: bool,
    pub needs_named_graphs: bool,
    pub needs_now: bool,
}

/// 判断给定物理执行计划子树是否包含 `HNSW` 近似向量检索节点（用于 `rena-fuseki` 路由分派）。
#[inline]
pub fn plan_needs_hnsw(op: &physical::PhysicalOp) -> bool {
    inspect_plan_capabilities(op).needs_hnsw
}

#[derive(Default)]
struct PlanCapabilities {
    needs_hnsw: bool,
    needs_custom_fn: bool,
    needs_score: bool,
    needs_service: bool,
    needs_named_graphs: bool,
    needs_now: bool,
}

fn pattern_has_knn_ann_and_collect_exprs<'a>(
    root: &'a crate::algebra::GraphPattern,
    expr_stack: &mut Vec<&'a crate::algebra::Expr>,
) -> bool {
    use crate::algebra::{AggExpr, GraphPattern};
    use crate::ast::PredicatePat;
    let mut stack = vec![root];
    let mut has_ann = false;
    while let Some(pat) = stack.pop() {
        match pat {
            GraphPattern::Bgp(triples) => {
                for t in triples {
                    if let PredicatePat::Iri(iri) = &t.p {
                        if iri == physical::RENA_KNN_ANN {
                            has_ann = true;
                        }
                    }
                }
            }
            GraphPattern::Filter { expr, inner } => {
                expr_stack.push(expr);
                stack.push(inner);
            }
            GraphPattern::LeftJoin { left, right, expr } => {
                if let Some(e) = expr {
                    expr_stack.push(e);
                }
                stack.push(right);
                stack.push(left);
            }
            GraphPattern::Join(a, b)
            | GraphPattern::Union(a, b)
            | GraphPattern::Minus(a, b)
            | GraphPattern::SemiJoin { left: a, right: b }
            | GraphPattern::AntiJoin { left: a, right: b } => {
                stack.push(b);
                stack.push(a);
            }
            GraphPattern::Graph { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Service { inner, .. } => stack.push(inner),
            GraphPattern::Subquery { algebra, .. } => stack.push(algebra),
            GraphPattern::Extend { inner, expr, .. } => {
                expr_stack.push(expr);
                stack.push(inner);
            }
            GraphPattern::OrderBy { inner, conditions } => {
                for (e, _) in conditions {
                    expr_stack.push(e);
                }
                stack.push(inner);
            }
            GraphPattern::Group {
                inner,
                aggregations,
                ..
            } => {
                for (_, agg) in aggregations {
                    match agg {
                        AggExpr::Count { expr: Some(e), .. }
                        | AggExpr::Sum { expr: e, .. }
                        | AggExpr::Avg { expr: e, .. }
                        | AggExpr::Min { expr: e, .. }
                        | AggExpr::Max { expr: e, .. }
                        | AggExpr::GroupConcat { expr: e, .. }
                        | AggExpr::Sample { expr: e, .. } => expr_stack.push(e),
                        AggExpr::Count { expr: None, .. } => {}
                    }
                }
                stack.push(inner);
            }
            GraphPattern::Path { .. } | GraphPattern::Values { .. } | GraphPattern::Empty => {}
        }
    }
    has_ann
}

fn inspect_plan_capabilities(root: &physical::PhysicalOp) -> PlanCapabilities {
    use crate::algebra::{AggExpr, Expr, GraphName};
    use physical::PhysicalOp;

    let mut caps = PlanCapabilities::default();
    let mut op_stack: Vec<&PhysicalOp> = vec![root];
    let mut expr_stack: Vec<&Expr> = Vec::new();
    let check_graph = |g: &GraphName, caps: &mut PlanCapabilities| {
        if matches!(g, GraphName::Variable(_) | GraphName::Enumerate { .. }) {
            caps.needs_named_graphs = true;
        }
    };

    while let Some(op) = op_stack.pop() {
        match op {
            PhysicalOp::IndexScan { graph, .. }
            | PhysicalOp::KnnScan { graph, .. }
            | PhysicalOp::PprScan { graph, .. }
            | PhysicalOp::BestCandidateScan { graph, .. }
            | PhysicalOp::PathScan { graph, .. }
            | PhysicalOp::Leapfrog { graph, .. } => check_graph(graph, &mut caps),
            PhysicalOp::IndexRangeScan {
                graph,
                constraints,
                residual,
                filter_graph,
                ..
            } => {
                check_graph(graph, &mut caps);
                check_graph(filter_graph, &mut caps);
                for c in constraints {
                    expr_stack.push(&c.expr);
                }
                if let Some(res) = residual {
                    expr_stack.push(res);
                }
            }
            PhysicalOp::KnnAnnScan { graph, .. } => {
                caps.needs_hnsw = true;
                check_graph(graph, &mut caps);
            }
            PhysicalOp::PprPipe { input, graph, .. } => {
                check_graph(graph, &mut caps);
                op_stack.push(input);
            }
            PhysicalOp::ScoreScan { graph, .. } => {
                caps.needs_score = true;
                check_graph(graph, &mut caps);
            }
            PhysicalOp::ScorePipe { input, graph, .. } => {
                caps.needs_score = true;
                check_graph(graph, &mut caps);
                op_stack.push(input);
            }
            PhysicalOp::Join { left, right, .. } | PhysicalOp::Union(left, right) => {
                op_stack.push(left);
                op_stack.push(right);
            }
            PhysicalOp::LeftJoin {
                left,
                right,
                expr,
                graph,
            } => {
                check_graph(graph, &mut caps);
                op_stack.push(left);
                op_stack.push(right);
                if let Some(e) = expr {
                    expr_stack.push(e);
                }
            }
            PhysicalOp::Minus { left, right, graph }
            | PhysicalOp::SemiJoin {
                left, right, graph, ..
            }
            | PhysicalOp::AntiJoin {
                left, right, graph, ..
            } => {
                check_graph(graph, &mut caps);
                op_stack.push(left);
                op_stack.push(right);
            }
            PhysicalOp::Filter { input, expr, graph }
            | PhysicalOp::Extend {
                input, expr, graph, ..
            } => {
                check_graph(graph, &mut caps);
                op_stack.push(input);
                expr_stack.push(expr);
            }
            PhysicalOp::Group {
                input,
                aggregations,
                ..
            } => {
                op_stack.push(input);
                for (_, agg) in aggregations {
                    match agg {
                        AggExpr::Count { expr, .. } => {
                            if let Some(e) = expr {
                                expr_stack.push(e);
                            }
                        }
                        AggExpr::Sum { expr, .. }
                        | AggExpr::Min { expr, .. }
                        | AggExpr::Max { expr, .. }
                        | AggExpr::Avg { expr, .. }
                        | AggExpr::GroupConcat { expr, .. }
                        | AggExpr::Sample { expr, .. } => expr_stack.push(expr),
                    }
                }
            }
            PhysicalOp::OrderBy { input, conditions } => {
                op_stack.push(input);
                for (e, _) in conditions {
                    expr_stack.push(e);
                }
            }
            PhysicalOp::Project { input, .. }
            | PhysicalOp::Distinct(input)
            | PhysicalOp::Reduced(input)
            | PhysicalOp::Slice { input, .. }
            | PhysicalOp::BackfillGraphVar { input, .. } => op_stack.push(input),
            PhysicalOp::Service { inner, .. } => {
                caps.needs_service = true;
                caps.needs_named_graphs = true;
                op_stack.push(inner);
            }
            PhysicalOp::GraphNames { .. } => {
                caps.needs_named_graphs = true;
            }
            PhysicalOp::ForEachGraph { graph, inner } => {
                caps.needs_named_graphs = true;
                check_graph(graph, &mut caps);
                op_stack.push(inner);
            }
            PhysicalOp::Values { .. } | PhysicalOp::Empty => {}
        }
    }

    while let Some(expr) = expr_stack.pop() {
        match expr {
            Expr::Variable(_) | Expr::Term(_) => {}
            Expr::Not(a) => expr_stack.push(a),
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
                expr_stack.push(a);
                expr_stack.push(b);
            }
            Expr::FunctionCall { iri, args } => {
                if iri.0.eq_ignore_ascii_case("NOW") {
                    caps.needs_now = true;
                }
                if iri.0.contains(':') {
                    caps.needs_custom_fn = true;
                }
                for a in args {
                    expr_stack.push(a);
                }
            }
            Expr::Exists(p) | Expr::NotExists(p) => {
                caps.needs_named_graphs = true;
                caps.needs_now = true;
                caps.needs_custom_fn = true;
                if pattern_has_knn_ann_and_collect_exprs(p, &mut expr_stack) {
                    caps.needs_hnsw = true;
                }
            }
        }
    }

    caps
}

/// 将已解析的 SELECT / ASK 查询编译为物理执行计划，用于跨请求缓存复用。
pub fn compile_select_ask_plan(
    q: &crate::ast::Query,
    cfg: &ExecConfig,
) -> Result<Option<CompiledSelectAskPlan>, QueryError> {
    let (is_ask, vars) = match &q.form {
        crate::ast::QueryForm::Select { .. } => {
            let Some(vars) = q.select_projection_vars() else {
                return Ok(None);
            };
            (false, vars)
        }
        crate::ast::QueryForm::Ask => (true, Vec::new()),
        _ => return Ok(None),
    };
    let alg = crate::algebra::translate(q)?;
    let (op, _) = compile_final_plan_in(&alg, cfg)?;
    let caps = inspect_plan_capabilities(&op);
    let var_layout = std::sync::Arc::new(slot::VarLayout::from_plan(&op, &vars));
    Ok(Some(CompiledSelectAskPlan {
        is_ask,
        vars,
        physical: std::sync::Arc::new(op),
        var_layout,
        from_default: alg.dataset.default,
        from_named: alg.dataset.named,
        needs_hnsw: caps.needs_hnsw,
        needs_custom_fn: caps.needs_custom_fn,
        needs_score: caps.needs_score,
        needs_service: caps.needs_service,
        needs_named_graphs: caps.needs_named_graphs,
        needs_now: caps.needs_now,
    }))
}

/// 使用新鲜请求级 `ExecCtx`（含 `NOW()`、`rows_seen`、`exec_deadline`）执行预编译计划。
pub fn execute_compiled_select_ask<D: Dataset>(
    ds: &D,
    plan: &CompiledSelectAskPlan,
    cfg: &ExecConfig,
) -> Result<QueryResult, QueryError> {
    let g = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    let collect_named = plan.needs_named_graphs || cfg.union_default;
    let rows = execute_physical_on_graph_with_hints(
        &g,
        &plan.from_default,
        &plan.from_named,
        &plan.physical,
        cfg,
        collect_named,
        plan.needs_now,
    )?;
    Ok(if plan.is_ask {
        QueryResult::Ask(!rows.is_empty())
    } else {
        QueryResult::Select(rows)
    })
}

/// 在调用方已经取得的图上执行。Update 据此把读版本与 WHERE 实际使用的图绑定。
pub(crate) fn execute_algebra_on_graph<G: Graph>(
    g: &G,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<Vec<Bindings>, QueryError> {
    let (physical, _) = compile_final_plan_in(alg, cfg)?;
    execute_physical_on_graph_with_hints_and_analyze(
        g,
        &alg.dataset.default,
        &alg.dataset.named,
        &physical,
        cfg,
        true,
        true,
        None,
    )
}

/// Issue `#147` + `#20` + `#155`：真正的 Pull 式延迟物化 SELECT 行流（`G: Send + Sync` 时自动 `Send`）。
///
/// **Drop 顺序红线**：`stream` 必须声明在 `graph` 之前，保证流持有的 `NativeReadHandle` / 游标
/// 先于 `DiskGraph` (`SnapshotRootLease`) 析构，触发立即退休。
pub struct SelectRowStream<G: Graph> {
    stream: stream::RowStream<G>,
    graph: G,
    env_state: slot::SlotEnvState,
    vars: Vec<String>,
    proj_slots: Vec<Option<usize>>,
    row_buf: slot::SlotRow,
    finished: bool,
    batch: Option<batch_decode::AdaptiveSelectBatch>,
}

impl<G: Graph> SelectRowStream<G> {
    #[inline]
    pub fn vars(&self) -> &[String] {
        &self.vars
    }

    #[inline]
    pub fn rows_seen(&self) -> u64 {
        self.env_state.rows_seen
    }

    /// 拉取下一投影行并仅按投影变量槽位延迟解码写入 `buf`（返回 `false` 表示流结束）。
    pub fn next_decoded_row(
        &mut self,
        buf: &mut Vec<Option<rena_rdf::term::Term>>,
    ) -> Result<bool, QueryError> {
        buf.clear();
        if self.finished {
            return Ok(false);
        }
        let mut env = slot::SlotEvalEnv {
            graph: &self.graph,
            state: &mut self.env_state,
            embedding_index: None,
            knn_ann_cache: std::rc::Rc::default(),
        };
        if let Some(ref mut batch) = self.batch {
            let has_row = batch
                .next_decoded_row_from(
                    |e, b| self.stream.next_row(e, b),
                    &self.proj_slots,
                    None,
                    &mut env,
                    buf,
                )
                .map_err(QueryError::from)?;
            env.check_graph_error().map_err(QueryError::from)?;
            if !has_row {
                self.finished = true;
            }
            return Ok(has_row);
        }
        if let Some(has_row) = self
            .stream
            .next_predecoded_row(&mut env, &self.proj_slots, buf)
            .map_err(QueryError::from)?
        {
            env.check_graph_error().map_err(QueryError::from)?;
            if !has_row {
                self.finished = true;
            }
            return Ok(has_row);
        }
        if !self
            .stream
            .next_row(&mut env, &mut self.row_buf)
            .map_err(QueryError::from)?
        {
            env.check_graph_error().map_err(QueryError::from)?;
            self.finished = true;
            return Ok(false);
        }
        buf.reserve(self.proj_slots.len());
        for slot_opt in &self.proj_slots {
            match slot_opt {
                Some(slot) => {
                    let val = self.row_buf.get(*slot);
                    if val.is_unbound() {
                        buf.push(None);
                    } else {
                        let term = env.decode_slot(val).map_err(QueryError::from)?;
                        buf.push(Some(term));
                    }
                }
                None => buf.push(None),
            }
        }
        env.check_graph_error().map_err(QueryError::from)?;
        Ok(true)
    }
}

/// 基于预编译计划打开端到端 SELECT 流（转移游标/表快照所有权 `graph: G` 以支撑跨线程后台输出）。
pub fn open_compiled_select_stream<G: Graph>(
    graph: G,
    plan: &CompiledSelectAskPlan,
    cfg: &ExecConfig,
) -> Result<SelectRowStream<G>, QueryError> {
    let collect_named = plan.needs_named_graphs || cfg.union_default;
    open_select_stream(
        graph,
        plan.from_default.clone(),
        plan.from_named.clone(),
        &plan.physical,
        plan.vars.clone(),
        std::sync::Arc::clone(&plan.var_layout),
        collect_named,
        plan.needs_now,
        cfg,
    )
}

/// 基于 `Algebra` 打开端到端 SELECT 流（供未走编译缓存路径如 `?version=` / 含写前重写代数使用；
/// 若计划含 HNSW 近似向量算子则返回 `Ok(None)`，由调用方退回同步物化路径）。
pub fn open_algebra_select_stream<G: Graph>(
    graph: G,
    alg: &Algebra,
    vars: Vec<String>,
    cfg: &ExecConfig,
) -> Result<Option<SelectRowStream<G>>, QueryError> {
    let (op, _) = compile_final_plan_in(alg, cfg)?;
    let caps = inspect_plan_capabilities(&op);
    if caps.needs_hnsw {
        return Ok(None);
    }
    let var_layout = std::sync::Arc::new(slot::VarLayout::from_plan(&op, &vars));
    let collect_named = caps.needs_named_graphs || cfg.union_default;
    open_select_stream(
        graph,
        alg.dataset.default.clone(),
        alg.dataset.named.clone(),
        &op,
        vars,
        var_layout,
        collect_named,
        caps.needs_now,
        cfg,
    )
    .map(Some)
}

/// 对任意物理计划与显式槽位布局打开延迟物化 SELECT 行流。
#[allow(clippy::too_many_arguments)]
pub fn open_select_stream<G: Graph>(
    graph: G,
    from_default: Vec<NamedNode>,
    from_named: Vec<NamedNode>,
    op: &physical::PhysicalOp,
    vars: Vec<String>,
    var_layout: std::sync::Arc<slot::VarLayout>,
    collect_named_graphs: bool,
    eval_now: bool,
    cfg: &ExecConfig,
) -> Result<SelectRowStream<G>, QueryError> {
    let mut cancelled = false;
    crate::exec::guard::check(&mut cancelled).map_err(QueryError::from)?;
    let named_graphs: Vec<_> = if collect_named_graphs {
        graph.named_graphs().collect()
    } else {
        Vec::new()
    };
    let proj_slots: Vec<Option<usize>> = vars.iter().map(|v| var_layout.slot_of(v)).collect();
    let total_slots = var_layout.total_len();
    let mut env_state = slot::SlotEnvState::new(
        var_layout,
        named_graphs,
        from_default,
        from_named,
        eval_now,
        cfg,
    );
    let mut stream = {
        let mut env = slot::SlotEvalEnv {
            graph: &graph,
            state: &mut env_state,
            embedding_index: None,
            knn_ann_cache: std::rc::Rc::default(),
        };
        stream::RowStream::build(op, &mut env, 0).map_err(QueryError::from)?
    };
    let batch = if stream.supports_predecode() {
        stream.configure_predecode(&proj_slots);
        None
    } else {
        Some(batch_decode::AdaptiveSelectBatch::new(total_slots))
    };
    Ok(SelectRowStream {
        stream,
        graph,
        env_state,
        vars,
        proj_slots,
        row_buf: slot::SlotRow::new(total_slots),
        finished: false,
        batch,
    })
}

fn execute_physical_on_graph_with_hints<G: Graph>(
    g: &G,
    from_default: &[NamedNode],
    from_named: &[NamedNode],
    op: &physical::PhysicalOp,
    cfg: &ExecConfig,
    collect_named_graphs: bool,
    eval_now: bool,
) -> Result<Vec<Bindings>, QueryError> {
    execute_physical_on_graph_with_hints_and_analyze(
        g,
        from_default,
        from_named,
        op,
        cfg,
        collect_named_graphs,
        eval_now,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_physical_on_graph_with_hints_and_analyze<G: Graph>(
    g: &G,
    from_default: &[NamedNode],
    from_named: &[NamedNode],
    op: &physical::PhysicalOp,
    cfg: &ExecConfig,
    collect_named_graphs: bool,
    eval_now: bool,
    analyze: Option<std::sync::Arc<analyze::AnalyzeCollector>>,
) -> Result<Vec<Bindings>, QueryError> {
    if !plan_needs_hnsw(op) || analyze.is_some() {
        let mut cancelled = false;
        crate::exec::guard::check(&mut cancelled).map_err(QueryError::from)?;
        let named_graphs: Vec<_> = if collect_named_graphs {
            g.named_graphs().collect()
        } else {
            Vec::new()
        };
        let var_layout = std::sync::Arc::new(slot::VarLayout::from_plan(op, &[]));
        let total_slots = var_layout.total_len();
        let var_names = var_layout.vars().to_vec();
        let mut env_state = slot::SlotEnvState::new(
            var_layout,
            named_graphs,
            from_default.to_vec(),
            from_named.to_vec(),
            eval_now,
            cfg,
        );
        env_state.analyze = analyze;
        let mut mem = crate::exec::guard::MemoryScopeGuard::new();
        let track = mem.has_lease();
        let mut out_rows = Vec::new();
        {
            let mut env = slot::SlotEvalEnv {
                graph: g,
                state: &mut env_state,
                embedding_index: cfg.embedding_index.as_deref(),
                knn_ann_cache: std::rc::Rc::default(),
            };
            let mut stream = stream::RowStream::build(op, &mut env, 0).map_err(QueryError::from)?;
            let mut row_buf = slot::SlotRow::new(total_slots);
            while stream
                .next_row(&mut env, &mut row_buf)
                .map_err(QueryError::from)?
            {
                let mut map = Bindings::new();
                for (slot, val) in row_buf.as_slice().iter().copied().enumerate() {
                    if !val.is_unbound() {
                        if let Some(name) = var_names.get(slot) {
                            let term = env.decode_slot_uncached(val).map_err(QueryError::from)?;
                            map.insert(name.clone(), term);
                        }
                    }
                }
                if track {
                    let row_bytes = crate::exec::guard::estimate_bindings_bytes(&map);
                    mem.charge(row_bytes).map_err(QueryError::from)?;
                }
                out_rows.push(map);
            }
            env.check_graph_error().map_err(QueryError::from)?;
        }
        let retained = if track {
            crate::exec::guard::estimate_rows_bytes(&out_rows)
        } else {
            0
        };
        mem.transfer_to_retained(retained)
            .map_err(QueryError::from)?;
        return Ok(out_rows);
    }

    let named_graphs: Vec<_> = if collect_named_graphs {
        g.named_graphs().collect()
    } else {
        Vec::new()
    };
    // 批 J T3（ADR-J5）：读 alg.dataset 构造查询级数据集 override——FROM/FROM NAMED
    // 显式数据选择覆盖数据集级 unionDefaultGraph 开关（union 不叠加）；无 dataset
    // 子句时维持既有行为（union 开关生效）。update 侧 USING 经 eval_where 合成
    // 查询 dataset 字段走同一通路（单 USING = 默认图替换、多 USING = 并集、
    // USING NAMED = 命名图集替换，且内层显式 GRAPH 不命中被排除图）
    // 批 K T2（Debt #57 护栏路线，ADR-K3）：查询级 EXISTS 求值计数器——
    // exists_match 每次调用 +1，超 MAX_EXISTS_EVALS → ResourceLimit 静态传播
    // （400 语义）；with_active_graph 影子 ctx 引用共享（总预算口径）
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    // 批 BJ（ADR-BJ4，工单 R3）：物化行计数器（row_checkpoint 消费——
    // 线程局部 QueryGuard 由装配层设置时启三检）
    let rows_seen_cell = std::cell::Cell::new(0u64);
    let now_lexical = if eval_now {
        rena_rdf::datetime::DateTime::now_utc().to_lexical()
    } else {
        String::new()
    };
    let ctx = physical::ExecCtx {
        graph: g,
        named_graphs: &named_graphs,
        service_executor: cfg.service_executor.as_deref(),
        union_default: cfg.union_default,
        // 批 J T1 评审修复（B-M-2）：NOW() 缓存构造期求值一次——
        // 同一查询执行内所有 NOW() 调用同值（§17.4.5.1）；跨查询自然新值
        now_lexical,
        // 批 J T2：顶层活动图恒为默认图；GRAPH 上下文由算子字段经影子 ctx 派生
        active_graph: crate::algebra::GraphName::Default,
        active_default_graph: None,
        from_default: from_default.to_vec(),
        from_named: from_named.to_vec(),
        exists_evals: &exists_evals,
        max_exists_evals: physical::MAX_EXISTS_EVALS,
        // 批 L T3（Debt #59②，ADR-L2）：执行级墙钟 deadline——检查点
        // exists_match 入口 + transitive_closure 每轮（MAX_EXEC_WALLCLOCK 定标注）
        rows_seen: &rows_seen_cell,
        exec_deadline: physical::WallInstant::now() + physical::MAX_EXEC_WALLCLOCK,
        // 批 Q2 T6（Debt #63，ADR-Q2-6）：union 视图查询级缓存——union_default
        // 开态首次访问一次性物化（旧 = 每调用重建 HashSet 全扫，Debt #63 放大面）
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: cfg.custom_fn.as_deref(),
        // 批 AK（ADR-AK3）：HNSW 注入解析钩（rena:knn_ann 跨查询缓存）——
        // Arc 解引用透传（同 custom_fn 模式）
        embedding_index: cfg.embedding_index.as_deref(),
        // 批 AQ（ADR-AQ3）：score 解析钩（rena:score 神经打分）——
        // Arc 解引用透传（同 custom_fn/embedding_index 模式）
        score_registry: cfg.score_registry.as_deref(),
        // 批 BB（ADR-BB3）：scorer 调用统计收集槽引用透传（影子 ctx 同口径）
        score_stats: cfg.score_stats_sink.as_deref(),
    };
    let tracked = physical::execute_guarded(op, &ctx).map_err(QueryError::from)?;
    ctx.check_graph_error().map_err(QueryError::from)?;
    // `#148` + `#151` (`Blocker-1`）：仅按 `retained` 与算子已持 `charged` 的净差额迁移给结果留存期，
    // 消除 `2×retained` 假性 OOM 与中间归零窗口；空集 (`retained = 0`) 亦无条件迁移核销。
    let retained = if tracked.mem.has_lease() {
        crate::exec::guard::estimate_rows_bytes(&tracked.rows)
    } else {
        0
    };
    tracked
        .mem
        .transfer_to_retained(retained)
        .map_err(QueryError::from)?;
    Ok(tracked.rows)
}

/// 单源编译管线：`optimize_in_with_opts` → `plan_with_estimator_in` → 物理改写 → `finalize_physical_plan`。
fn compile_final_plan_in(
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<(physical::PhysicalOp, crate::optimize::cbo::PlanCostTable), QueryError> {
    let pattern = match &cfg.prebound {
        Some(seed) if !seed.is_empty() => physical::substitute_prebound(&alg.pattern, seed),
        _ => alg.pattern.clone(),
    };
    physical::precheck_unknown_functions(&pattern, cfg.custom_fn.as_deref())
        .map_err(QueryError::UnknownFunction)?;
    let default_opt_graph = if alg.dataset.default.len() == 1 {
        crate::algebra::GraphName::DefaultSource(alg.dataset.default[0].clone())
    } else {
        crate::algebra::GraphName::Default
    };
    let optimizer = crate::optimize::Optimizer {
        estimator: Some(Box::new(crate::optimize::HeuristicEstimator {
            stats: cfg.stats.clone(),
        })),
    };
    let est_ref = optimizer.estimator.as_deref();
    let optimized = optimizer.optimize_in_with_opts(pattern, &default_opt_graph, !cfg.disable_wcoj);
    let physical = physical::plan_with_estimator_in(
        &optimized,
        est_ref,
        !cfg.disable_wcoj,
        &default_opt_graph,
    )?;
    let physical = physical::rewrite_push_filters(physical);
    let physical = physical::rewrite_range_scans(physical);
    let physical = physical::rewrite_ppr_pipes(physical);
    let physical = physical::rewrite_score_joins(physical);
    Ok(
        crate::optimize::cbo::physical_select::finalize_physical_plan(
            physical,
            est_ref,
            &default_opt_graph,
            !cfg.disable_wcoj,
        ),
    )
}

/// 批 BA（ADR-BA3）：EXPLAIN 计划导出——单源编译后序列化计划与 CBO 代价（不执行）。
pub fn explain_plan<D: Dataset>(
    ds: &D,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<String, QueryError> {
    let _ = ds;
    let (op, costs) = compile_final_plan_in(alg, cfg)?;
    Ok(explain::op_to_json_with_costs(&op, &costs))
}

/// 批 BB + Issue `#146`：EXPLAIN ANALYZE——单次编译 + 执行全节点采样，返回 `{"plan":..., "score_calls":[...], "summary":{...}}`。
pub fn explain_analyze<D: Dataset>(
    ds: &D,
    alg: &Algebra,
    cfg: &ExecConfig,
) -> Result<String, QueryError> {
    let (op, costs) = compile_final_plan_in(alg, cfg)?;
    let collector = std::sync::Arc::new(analyze::AnalyzeCollector::new(&op));
    let sink = std::sync::Arc::new(physical::ScoreExecStats::new());
    let mut cfg2 = cfg.clone();
    cfg2.score_stats_sink = Some(std::sync::Arc::clone(&sink));

    let g = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    let exec_t0 = physical::WallInstant::now();
    let rows = execute_physical_on_graph_with_hints_and_analyze(
        &g,
        &alg.dataset.default,
        &alg.dataset.named,
        &op,
        &cfg2,
        true,
        true,
        Some(std::sync::Arc::clone(&collector)),
    )?;
    match &alg.form {
        QueryForm::Select { .. } | QueryForm::Ask => {}
        QueryForm::Construct { .. } => {
            let quads = crate::results::construct_to_quads(alg, &rows);
            if crate::exec::guard::current_memory_lease().is_some() {
                let mut quad_bytes = 0u64;
                for q in &quads {
                    quad_bytes =
                        quad_bytes.saturating_add(crate::exec::guard::estimate_quad_bytes(q));
                }
                crate::exec::guard::charge_current_memory(quad_bytes).map_err(QueryError::from)?;
            }
        }
        QueryForm::Describe { .. } => {
            let quads = crate::results::describe_to_quads(ds, alg, &rows);
            if crate::exec::guard::current_memory_lease().is_some() {
                let mut quad_bytes = 0u64;
                for q in &quads {
                    quad_bytes =
                        quad_bytes.saturating_add(crate::exec::guard::estimate_quad_bytes(q));
                }
                crate::exec::guard::charge_current_memory(quad_bytes).map_err(QueryError::from)?;
            }
        }
    }
    let exec_ns = analyze::wall_elapsed_nanos(exec_t0);

    let mut order: Vec<String> = Vec::new();
    let mut agg: std::collections::HashMap<String, (usize, usize, f64)> =
        std::collections::HashMap::new();
    for r in sink.records() {
        let e = agg.entry(r.model.clone()).or_insert_with(|| {
            order.push(r.model.clone());
            (0, 0, 0.0)
        });
        e.0 += 1;
        e.1 += r.candidates;
        e.2 += r.elapsed_ms;
    }
    let cache_map: std::collections::HashMap<String, (u64, u64)> = cfg
        .score_cache_probe
        .as_ref()
        .map(|probe| probe().into_iter().map(|(m, h, ms)| (m, (h, ms))).collect())
        .unwrap_or_default();
    let calls: Vec<String> = order
        .iter()
        .map(|m| {
            let (c, n, ms) = agg[m];
            let cache_field = match cache_map.get(m) {
                Some((h, misses)) => format!(",\"cache\":{{\"hits\":{h},\"misses\":{misses}}}"),
                None => String::new(),
            };
            format!(
                "{{\"model\":\"{}\",\"calls\":{},\"candidates\":{},\"elapsed_ms\":{:.3}{cache_field}}}",
                physical::json_escape_str(m),
                c,
                n,
                ms
            )
        })
        .collect();
    Ok(explain::render_explain_analyze(
        &op,
        &costs,
        &collector,
        exec_ns,
        &calls.join(","),
    ))
}
