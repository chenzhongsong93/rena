//! Pull 式流式物理算子执行引擎（Issue `#147` + Issue `#20`）。
//!
//! - 所有算子实现 Pull 模型 `next_row(&mut self, env: &mut SlotEvalEnv<'_, G>, out: &mut SlotRow)`；
//! - `RowStream<G>` 为 `'static` 且在 `G: Send + Sync` 时自动 `Send`，不持有图引用或 `!Send` 细胞；
//! - 单纯谓词/多模式 BGP、INL 连接、Range Scan、WCOJ Leapfrog、HashJoin、LeftJoin、Minus、
//!   Distinct、OrderBy / Top-K 堆、流式 Group 均直接在 64-bit `SlotVal` / `CanonLangKey` 空间运行；
//! - 含属性路径、`SERVICE`、`KnnScan`/`KnnAnnScan`/`Ppr*`/`Score*`/`BestCandidate` 或 `UnionDefault`/多 `FROM`
//!   的叶子片段通过 [`LegacyBridgeStream`] 构建短命栈上 `ExecCtx` 无缝桥接，绝不退化功能。

use crate::algebra::{AggExpr, Expr, GraphName, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::guard::{
    estimate_bindings_bytes, estimate_rows_bytes, estimate_term_bytes, MemoryScopeGuard,
};
use crate::exec::join::JoinAlgorithm;
use crate::exec::physical::{
    cmp_terms, count_scan, count_star_pattern_eligible, exact_of, exact_term, execute_guarded_at,
    execute_ppr_scan, execute_score_pipe_rows, graph_binding_var, inline_order_whitelist,
    int_literal, num_term, op_may_raise_query_error, phys_op_has_data_var, probe_num,
    try_execute_group_inline_fast_tracked, ConcreteGraph, Exact, Num, NumFamily, NumProbe,
    OrderedRangeStream, PhysicalOp, MAX_EXEC_DEPTH,
};
use crate::exec::range_pushdown::{
    compile_constraints, ActiveRangeSegments, ScalarRangeConstraint,
};
use crate::exec::slot::{
    slot_val_needs_canon_lookup, CanonLangKey, SlotEvalEnv, SlotRow, SlotVal, VarLayout,
    EPHEM_LANG_LITERAL, EPHEM_TRIPLE_TERM, SLOT_UNBOUND,
};
use crate::exec::slot_expr::{
    cmp_slot_order_rows, eval_slot_expr, eval_slot_expr_to_term_opt, eval_slot_filter,
    eval_slot_order_key, slot_cmp_terms, SlotOrderKey,
};
use num_bigint::BigInt;
use num_traits::Zero;
use rena_rdf::dict::{is_dict_term_id, is_inline_term_id};
use rena_rdf::inline_term::{decode_inline_decimal_scaled, decode_inline_f64, decode_inline_i64};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::{
    Graph, RawIdCursor, RawPredObjCursor, RawTripleCursor, ResolvedGraphId, ResolvedGraphPred,
    ResolvedTermId,
};
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// Top-K 融合算子的有界堆容量上限（防止极端 `LIMIT 10^9` 在堆内无界膨胀）。
const TOPK_HEAP_MAX: usize = 1_048_576;

/// 可 `Send` 的流式执行算子树（核心火山 pull 迭代器替代 `Vec<Bindings>`）。
pub(crate) enum RowStream<G: Graph> {
    Exhausted,
    UnitOnce(bool),
    Values(Box<ValuesStream>),
    IdScan(Box<IdScanStream<G>>),
    VecInl(Box<crate::exec::vec_inl::VecInlStream>),
    DynRangeScan(Box<crate::exec::dyn_range_filter::DynRangeScanStream<G>>),
    IdRangeScan(Box<IdRangeScanStream<G>>),
    OrderedIndexScan(Box<OrderedIndexStream>),
    InlChain(Box<InlChainStream<G>>),
    WcojLeapfrog(Box<WcojLeapfrogStream>),
    SeekWcoj(Box<crate::exec::wcoj::SeekWcojStream>),
    HashJoin(Box<HashJoinStream<G>>),
    LeftJoin(Box<LeftJoinStream<G>>),
    Minus(Box<MinusStream<G>>),
    SemiJoin(Box<crate::exec::semi_join::SemiJoinStream<G>>),
    Union(Box<UnionStream<G>>),
    TransformChain(Box<TransformChainStream<G>>),
    Project(Box<ProjectStream<G>>),
    Distinct(Box<DistinctStream<G>>),
    OrderBy(Box<OrderByStream<G>>),
    Slice(Box<SliceStream<G>>),
    TopK(Box<TopKStream<G>>),
    DistinctTopK(Box<crate::exec::distinct_topk::DistinctTopKStream<G>>),
    Group(Box<GroupStream<G>>),
    GraphNames(Box<GraphNamesStream>),
    ForEachGraph(Box<ForEachGraphStream<G>>),
    BackfillGraphVar(Box<BackfillGraphVarStream<G>>),
    ServiceJoin(Box<ServiceJoinStream<G>>),
    LegacyBridge(Box<LegacyBridgeStream>),
    PipeBridge(Box<PipeBridgeStream<G>>),
    Materialized(Box<MaterializedStream>),
    Analyzed(Box<AnalyzedStream<G>>),
}

pub(crate) struct AnalyzedStream<G: Graph> {
    collector: Arc<crate::exec::analyze::AnalyzeCollector>,
    node_id: usize,
    inner: RowStream<G>,
}

impl<G: Graph> AnalyzedStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        let t0 = crate::exec::physical::WallInstant::now();
        let res = self.inner.next_row(env, out);
        self.collector
            .record_time_ns(self.node_id, crate::exec::analyze::wall_elapsed_nanos(t0));
        if matches!(res, Ok(true)) {
            self.collector.record_row(self.node_id);
        }
        res
    }
}

#[inline]
fn wrap_analyzed<G: Graph>(
    analyze: Option<&Arc<crate::exec::analyze::AnalyzeCollector>>,
    node_id: usize,
    build_t0: Option<crate::exec::physical::WallInstant>,
    inner: RowStream<G>,
) -> RowStream<G> {
    if let (Some(col), Some(t0)) = (analyze, build_t0) {
        col.record_open(node_id);
        col.record_time_ns(node_id, crate::exec::analyze::wall_elapsed_nanos(t0));
        RowStream::Analyzed(Box::new(AnalyzedStream {
            collector: Arc::clone(col),
            node_id,
            inner,
        }))
    } else {
        inner
    }
}

struct InlTimer {
    target: Option<(Arc<crate::exec::analyze::AnalyzeCollector>, usize)>,
    t0: Option<crate::exec::physical::WallInstant>,
}

impl InlTimer {
    #[inline]
    fn new(target: Option<(Arc<crate::exec::analyze::AnalyzeCollector>, usize)>) -> Self {
        let t0 = target
            .as_ref()
            .map(|_| crate::exec::physical::WallInstant::now());
        Self { target, t0 }
    }
}

impl Drop for InlTimer {
    #[inline]
    fn drop(&mut self) {
        if let (Some((col, id)), Some(t0)) = (&self.target, self.t0) {
            col.record_time_ns(*id, crate::exec::analyze::wall_elapsed_nanos(t0));
        }
    }
}

impl<G: Graph> RowStream<G> {
    pub(crate) fn build(
        op: &PhysicalOp,
        env: &mut SlotEvalEnv<'_, G>,
        depth: usize,
    ) -> Result<Self, ExprError> {
        build_stream_inner_at(op, env, depth, 0)
    }

    pub(crate) fn build_at(
        op: &PhysicalOp,
        env: &mut SlotEvalEnv<'_, G>,
        depth: usize,
        base_node_id: usize,
    ) -> Result<Self, ExprError> {
        build_stream_inner_at(op, env, depth, base_node_id)
    }

    pub(crate) fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        match self {
            Self::Exhausted => Ok(false),
            Self::UnitOnce(emitted) => {
                if *emitted {
                    Ok(false)
                } else {
                    *emitted = true;
                    out.clear();
                    env.row_checkpoint()?;
                    Ok(true)
                }
            }
            Self::Values(s) => s.next_row(env, out),
            Self::IdScan(s) => s.next_row(env, out),
            Self::VecInl(s) => s.next_row(env, out),
            Self::DynRangeScan(s) => s.next_row(env, out),
            Self::IdRangeScan(s) => s.next_row(env, out),
            Self::OrderedIndexScan(s) => s.next_row(env, out),
            Self::InlChain(s) => s.next_row(env, out),
            Self::WcojLeapfrog(s) => s.next_row(env, out),
            Self::SeekWcoj(s) => s.next_row(env, out),
            Self::HashJoin(s) => s.next_row(env, out),
            Self::LeftJoin(s) => s.next_row(env, out),
            Self::Minus(s) => s.next_row(env, out),
            Self::SemiJoin(s) => s.next_row(env, out),
            Self::Union(s) => s.next_row(env, out),
            Self::TransformChain(s) => s.next_row(env, out),
            Self::Project(s) => s.next_row(env, out),
            Self::Distinct(s) => s.next_row(env, out),
            Self::OrderBy(s) => s.next_row(env, out),
            Self::Slice(s) => s.next_row(env, out),
            Self::TopK(s) => s.next_row(env, out),
            Self::DistinctTopK(s) => s.next_row(env, out),
            Self::Group(s) => s.next_row(env, out),
            Self::GraphNames(s) => s.next_row(env, out),
            Self::ForEachGraph(s) => s.next_row(env, out),
            Self::BackfillGraphVar(s) => s.next_row(env, out),
            Self::ServiceJoin(s) => s.next_row(env, out),
            Self::LegacyBridge(s) => s.next_row(env, out),
            Self::PipeBridge(s) => s.next_row(env, out),
            Self::Materialized(s) => s.next_row(env, out),
            Self::Analyzed(s) => s.next_row(env, out),
        }
    }

    pub(crate) fn supports_predecode(&self) -> bool {
        match self {
            Self::VecInl(_)
            | Self::OrderBy(_)
            | Self::TopK(_)
            | Self::DistinctTopK(_)
            | Self::Slice(_) => true,
            Self::Project(s) => s.input.supports_predecode(),
            _ => false,
        }
    }

    pub(crate) fn set_predecode_batch_cap(&mut self, cap: usize) {
        let cap = cap.clamp(1, 512);
        match self {
            Self::VecInl(s) => s.apply_limit_hint(cap),
            Self::OrderBy(s) => s.batch_cap = cap,
            Self::TopK(s) => s.batch_cap = cap,
            Self::DistinctTopK(s) => s.set_batch_cap(cap),
            Self::Project(s) => s.input.set_predecode_batch_cap(cap),
            Self::Slice(s) => s.input.set_predecode_batch_cap(cap),
            _ => {}
        }
    }

    pub(crate) fn configure_predecode(&mut self, proj_slots: &[Option<usize>]) {
        match self {
            Self::VecInl(s) => s.configure_predecode(proj_slots),
            Self::Project(s) => s.configure_predecode(proj_slots),
            Self::Slice(s) => s.input.configure_predecode(proj_slots),
            _ => {}
        }
    }

    pub(crate) fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        buf: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        match self {
            Self::VecInl(s) => s.next_predecoded_row(env, proj_slots, buf),
            Self::Project(s) => s.next_predecoded_row(env, proj_slots, buf),
            Self::Slice(s) => s.next_predecoded_row(env, proj_slots, buf),
            Self::OrderBy(s) => s.next_predecoded_row(env, proj_slots, buf),
            Self::TopK(s) => s.next_predecoded_row(env, proj_slots, buf),
            Self::DistinctTopK(s) => s.next_predecoded_row(env, proj_slots, buf),
            _ => Ok(None),
        }
    }

    pub(crate) fn apply_limit_hint(&mut self, hint: usize) {
        match self {
            Self::VecInl(s) => s.apply_limit_hint(hint),
            Self::HashJoin(s) => s.apply_limit_hint(hint),
            Self::Union(s) => s.apply_limit_hint(hint),
            Self::Project(s) => s.input.apply_limit_hint(hint),
            Self::TransformChain(s) => s.input.apply_limit_hint(hint),
            Self::Slice(s) => s.input.apply_limit_hint(hint),
            _ => {}
        }
    }
}

fn take_child_streams<G: Graph>(node: &mut RowStream<G>, out: &mut Vec<RowStream<G>>) {
    match node {
        RowStream::Exhausted
        | RowStream::UnitOnce(_)
        | RowStream::Values(_)
        | RowStream::IdScan(_)
        | RowStream::VecInl(_)
        | RowStream::IdRangeScan(_)
        | RowStream::OrderedIndexScan(_)
        | RowStream::WcojLeapfrog(_)
        | RowStream::SeekWcoj(_)
        | RowStream::GraphNames(_)
        | RowStream::LegacyBridge(_)
        | RowStream::Materialized(_) => {}
        RowStream::InlChain(s) => out.push(std::mem::replace(&mut s.base, RowStream::Exhausted)),
        RowStream::HashJoin(s) => {
            if let Some(l) = s.base.take() {
                out.push(l);
            }
            if let HashJoinState::Probing(p) = &mut s.state {
                out.push(std::mem::replace(&mut p.right_stream, RowStream::Exhausted));
            }
        }
        RowStream::LeftJoin(s) => out.push(std::mem::replace(&mut s.base, RowStream::Exhausted)),
        RowStream::Minus(s) => out.push(std::mem::replace(&mut s.left, RowStream::Exhausted)),
        RowStream::SemiJoin(s) => s.take_child_streams(out),
        RowStream::Union(s) => {
            if let Some(a) = s.active.take() {
                out.push(a);
            }
        }
        RowStream::TransformChain(s) => {
            out.push(std::mem::replace(&mut s.input, RowStream::Exhausted));
        }
        RowStream::Project(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::Distinct(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::OrderBy(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::Slice(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::TopK(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::DistinctTopK(s) => s.take_child_streams(out),
        RowStream::DynRangeScan(s) => s.take_child_streams(out),
        RowStream::Group(s) => out.push(std::mem::replace(&mut s.input, RowStream::Exhausted)),
        RowStream::ForEachGraph(s) => {
            if let Some((_, _, inner)) = s.cur_inner.take() {
                out.push(inner);
            }
        }
        RowStream::BackfillGraphVar(s) => {
            out.push(std::mem::replace(&mut s.input, RowStream::Exhausted));
        }
        RowStream::ServiceJoin(s) => {
            if let Some(l) = s.left.take() {
                out.push(l);
            }
        }
        RowStream::PipeBridge(s) => {
            if let Some(i) = s.input.take() {
                out.push(i);
            }
        }
        RowStream::Analyzed(s) => {
            out.push(std::mem::replace(&mut s.inner, RowStream::Exhausted));
        }
    }
}

impl<G: Graph> Drop for RowStream<G> {
    fn drop(&mut self) {
        let mut queue = Vec::new();
        take_child_streams(self, &mut queue);
        while let Some(mut child) = queue.pop() {
            take_child_streams(&mut child, &mut queue);
        }
    }
}

pub(crate) enum SpineFrame<'a> {
    Filter {
        expr: &'a Expr,
        graph: &'a GraphName,
    },
    Extend {
        var: &'a Variable,
        expr: &'a Expr,
        graph: &'a GraphName,
    },
    JoinRight {
        right: &'a PhysicalOp,
        algorithm: JoinAlgorithm,
    },
    UnionRight(&'a PhysicalOp),
    MinusRight {
        right: &'a PhysicalOp,
        graph: &'a GraphName,
        gv_shared: bool,
    },
    LeftJoinRight {
        right: &'a PhysicalOp,
        expr: Option<&'a Expr>,
        graph: &'a GraphName,
    },
    SemiJoinRight {
        right: &'a PhysicalOp,
        keys: &'a [Variable],
        graph: &'a GraphName,
        anti: bool,
    },
}

/// 迭代展开六脊柱算子构建流树（防左深 BGP/Filter/Extend 链爆栈）。
#[inline]
fn build_stream_inner<G: Graph>(
    op: &PhysicalOp,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
) -> Result<RowStream<G>, ExprError> {
    build_stream_inner_at(op, env, depth, 0)
}

fn with_active_limit_hint<G: Graph, T>(
    env: &mut SlotEvalEnv<'_, G>,
    next: Option<usize>,
    f: impl FnOnce(&mut SlotEvalEnv<'_, G>) -> T,
) -> T {
    let saved = std::mem::replace(&mut env.state.active_limit_hint, next);
    let out = f(env);
    env.state.active_limit_hint = saved;
    out
}

fn build_stream_inner_at<G: Graph>(
    op: &PhysicalOp,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    base_node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    if depth >= MAX_EXEC_DEPTH {
        return Err(ExprError::Value(format!(
            "execution depth exceeds limit {MAX_EXEC_DEPTH} (stream builder)"
        )));
    }

    let analyze = env.state.analyze.clone();
    let mut spine: Vec<(usize, SpineFrame<'_>)> = Vec::new();
    let mut tail = op;
    let mut cur_id = base_node_id;
    loop {
        match tail {
            PhysicalOp::Filter { input, expr, graph } => {
                spine.push((cur_id, SpineFrame::Filter { expr, graph }));
                cur_id += 1;
                tail = input;
            }
            PhysicalOp::Extend {
                input,
                var,
                expr,
                graph,
            } => {
                spine.push((cur_id, SpineFrame::Extend { var, expr, graph }));
                cur_id += 1;
                tail = input;
            }
            PhysicalOp::Join {
                left,
                right,
                algorithm,
            } => {
                spine.push((
                    cur_id,
                    SpineFrame::JoinRight {
                        right,
                        algorithm: algorithm.clone(),
                    },
                ));
                cur_id += 1;
                tail = left;
            }
            PhysicalOp::Union(left, right) => {
                spine.push((cur_id, SpineFrame::UnionRight(right)));
                cur_id += 1;
                tail = left;
            }
            PhysicalOp::Minus { left, right, graph } => {
                let gv_shared = graph_binding_var(graph).is_some_and(|gv| {
                    phys_op_has_data_var(left, &gv.0) && phys_op_has_data_var(right, &gv.0)
                });
                spine.push((
                    cur_id,
                    SpineFrame::MinusRight {
                        right,
                        graph,
                        gv_shared,
                    },
                ));
                cur_id += 1;
                tail = left;
            }
            PhysicalOp::LeftJoin {
                left,
                right,
                expr,
                graph,
            } => {
                spine.push((
                    cur_id,
                    SpineFrame::LeftJoinRight {
                        right,
                        expr: expr.as_ref(),
                        graph,
                    },
                ));
                cur_id += 1;
                tail = left;
            }
            PhysicalOp::SemiJoin {
                left,
                right,
                keys,
                graph,
            } => {
                spine.push((
                    cur_id,
                    SpineFrame::SemiJoinRight {
                        right,
                        keys,
                        graph,
                        anti: false,
                    },
                ));
                cur_id += 1;
                tail = left;
            }
            PhysicalOp::AntiJoin {
                left,
                right,
                keys,
                graph,
            } => {
                spine.push((
                    cur_id,
                    SpineFrame::SemiJoinRight {
                        right,
                        keys,
                        graph,
                        anti: true,
                    },
                ));
                cur_id += 1;
                tail = left;
            }
            _ => break,
        }
    }

    let tail_id = cur_id;
    let tail_t0 = analyze
        .as_ref()
        .map(|_| crate::exec::physical::WallInstant::now());
    let layout = env.state.var_layout.clone();
    let mut left_slots = HashSet::new();
    let spine_has_blocker = spine.iter().any(|(_, f)| {
        matches!(
            f,
            SpineFrame::MinusRight { .. } | SpineFrame::SemiJoinRight { .. }
        )
    });
    let next_hint = if spine_has_blocker {
        None
    } else {
        env.state.active_limit_hint
    };
    with_active_limit_hint(env, next_hint, |env| {
        let mut consumed_vec_inl = 0usize;
        let mut fused_acc: Option<RowStream<G>> = None;
        if analyze.is_none() {
            if let Some((dyn_stream, c)) =
                crate::exec::dyn_range_filter::try_consume_dyn_range_spine(
                    tail, &spine, env, depth, tail_id,
                )?
            {
                consumed_vec_inl = c;
                fused_acc = Some(dyn_stream);
            }
        }
        if fused_acc.is_none()
            && analyze.is_none()
            && crate::exec::morsel::vectorized_enabled()
            && env.graph.parallel_read_handle().is_some()
        {
            let mut fusable = Vec::new();
            for (_, f) in spine.iter().rev() {
                match f {
                    SpineFrame::Filter { expr, graph } => {
                        fusable.push(crate::exec::vec_inl::FusableFrame::Filter { expr, graph })
                    }
                    SpineFrame::JoinRight { right, algorithm } => fusable
                        .push(crate::exec::vec_inl::FusableFrame::JoinRight { right, algorithm }),
                    SpineFrame::LeftJoinRight { right, expr, graph } => {
                        fusable.push(crate::exec::vec_inl::FusableFrame::LeftJoinRight {
                            right,
                            expr: *expr,
                            graph,
                        })
                    }
                    _ => break,
                }
            }
            if let Some((vec_stream, c)) =
                crate::exec::vec_inl::try_fuse_vec_inl(tail, &fusable, env)?
            {
                consumed_vec_inl = c;
                fused_acc = Some(RowStream::VecInl(Box::new(vec_stream)));
            }
        }

        let mut acc = match fused_acc {
            Some(s) => s,
            None => wrap_analyzed(
                analyze.as_ref(),
                tail_id,
                tail_t0,
                build_leaf_stream_at(tail, env, depth, tail_id)?,
            ),
        };
        layout.collect_op_slots_into(tail, &mut left_slots);
        for (_, frame) in spine.iter().rev().take(consumed_vec_inl) {
            match frame {
                SpineFrame::Filter { expr, graph } => {
                    layout.collect_expr_slots_into(expr, &mut left_slots);
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                }
                SpineFrame::JoinRight { right, .. } => {
                    layout.collect_op_slots_into(right, &mut left_slots);
                }
                SpineFrame::LeftJoinRight { right, expr, graph } => {
                    layout.collect_op_slots_into(right, &mut left_slots);
                    if let Some(e) = expr {
                        layout.collect_expr_slots_into(e, &mut left_slots);
                        crate::exec::vec_filter::precheck_filter_const_terms(e, env)?;
                    }
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                }
                _ => {}
            }
        }

        for (frame_id, frame) in spine.into_iter().rev().skip(consumed_vec_inl) {
            let right_id = analyze
                .as_ref()
                .and_then(|c| c.meta.right_id(frame_id))
                .unwrap_or(0);
            let frame_t0 = analyze
                .as_ref()
                .map(|_| crate::exec::physical::WallInstant::now());
            acc = match frame {
                SpineFrame::Filter { expr, graph } => {
                    layout.collect_expr_slots_into(expr, &mut left_slots);
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                    let mut prechecked = false;
                    let fast = if crate::exec::morsel::vectorized_enabled() {
                        let h = env.graph.parallel_read_handle();
                        let pred = crate::exec::vec_filter::VecPredicate::compile(
                            expr,
                            &layout,
                            h.as_deref(),
                        )?;
                        prechecked = h.is_some();
                        Some(Arc::new(pred))
                    } else {
                        None
                    };
                    if !prechecked {
                        crate::exec::vec_filter::precheck_filter_const_terms(expr, env)?;
                    }
                    push_transform_step(
                        acc,
                        TransformStep::Filter {
                            expr: expr.clone(),
                            graph: graph.clone(),
                            fast,
                        },
                    )
                }
                SpineFrame::Extend { var, expr, graph } => {
                    if let Some(vs) = layout.slot_of(&var.0) {
                        left_slots.insert(vs);
                    }
                    layout.collect_expr_slots_into(expr, &mut left_slots);
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                    push_transform_step(
                        acc,
                        TransformStep::Extend {
                            var_slot: layout.slot_of(&var.0),
                            expr: expr.clone(),
                            graph: graph.clone(),
                        },
                    )
                }
                SpineFrame::JoinRight { right, algorithm } => build_join_stream_at(
                    acc,
                    &mut left_slots,
                    right,
                    algorithm,
                    env,
                    depth,
                    right_id,
                )?,
                SpineFrame::UnionRight(right) => {
                    layout.collect_op_slots_into(right, &mut left_slots);
                    if let RowStream::Union(u) = &mut acc {
                        u.pending_branches
                            .push_back((right.clone(), depth + 1, right_id));
                        acc
                    } else {
                        let mut pending = VecDeque::new();
                        pending.push_back((right.clone(), depth + 1, right_id));
                        RowStream::Union(Box::new(UnionStream {
                            active: Some(acc),
                            pending_branches: pending,
                            limit_hint: None,
                        }))
                    }
                }
                SpineFrame::MinusRight {
                    right,
                    graph,
                    gv_shared,
                } => {
                    let mut left_vars: Vec<usize> = left_slots.iter().copied().collect();
                    left_vars.sort_unstable();
                    layout.collect_op_slots_into(right, &mut left_slots);
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                    let excluded_gv_slot = if !gv_shared {
                        graph_binding_var(graph).and_then(|v| layout.slot_of(&v.0))
                    } else {
                        None
                    };
                    let stage = MinusStage {
                        right_op: right.clone(),
                        depth: depth + 1,
                        base_node_id: right_id,
                        excluded_gv_slot,
                        left_vars,
                        state: MinusState::Init,
                    };
                    if let RowStream::Minus(m) = &mut acc {
                        m.stages.push(stage);
                        acc
                    } else {
                        RowStream::Minus(Box::new(MinusStream {
                            left: acc,
                            stages: vec![stage],
                        }))
                    }
                }
                SpineFrame::LeftJoinRight { right, expr, graph } => {
                    let right_slots = collect_op_slots(right, &layout);
                    let common_slots: Vec<usize> = right_slots
                        .iter()
                        .copied()
                        .filter(|s| left_slots.contains(s))
                        .collect();
                    left_slots.extend(right_slots);
                    if let Some(e) = expr {
                        layout.collect_expr_slots_into(e, &mut left_slots);
                        crate::exec::vec_filter::precheck_filter_const_terms(e, env)?;
                    }
                    layout.collect_graph_slots_into(graph, &mut left_slots);
                    if let PhysicalOp::Service {
                        silent,
                        endpoint,
                        inner,
                    } = right
                    {
                        RowStream::ServiceJoin(Box::new(ServiceJoinStream::new(
                            acc,
                            *silent,
                            endpoint.clone(),
                            inner.as_ref().clone(),
                            Some((expr.cloned(), graph.clone())),
                            analyze.as_ref().map(|_| right_id),
                        )))
                    } else {
                        let inl_probe = if !common_slots.is_empty() {
                            if let PhysicalOp::IndexScan {
                                pattern,
                                graph: rgraph,
                            } = right
                            {
                                try_build_inl_stage(pattern, rgraph, env)?
                                    .filter(|inl| {
                                        matches!(
                                            inl.graph_target,
                                            InlGraphTarget::Empty | InlGraphTarget::Single(..)
                                        ) && (inl.s_slot.is_some_and(|s| common_slots.contains(&s))
                                            || inl
                                                .o_slot
                                                .is_some_and(|o| common_slots.contains(&o)))
                                    })
                                    .map(|mut inl| {
                                        inl.set_analyze(analyze.clone(), right_id);
                                        Box::new(inl)
                                    })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let stage = LeftJoinStage {
                            right_op: right.clone(),
                            depth: depth + 1,
                            base_node_id: right_id,
                            expr: expr.cloned(),
                            graph: graph.clone(),
                            common_slots,
                            inl_probe,
                            right_table: None,
                            cur_left: None,
                            candidates: Vec::new(),
                            cand_pos: 0,
                            matched_any: false,
                        };
                        if let RowStream::LeftJoin(lj) = &mut acc {
                            if lj.level == 0 && !lj.done {
                                lj.stages.push(stage);
                                acc
                            } else {
                                RowStream::LeftJoin(Box::new(LeftJoinStream {
                                    base: acc,
                                    stages: vec![stage],
                                    level: 0,
                                    any_left_seen: false,
                                    done: false,
                                }))
                            }
                        } else {
                            RowStream::LeftJoin(Box::new(LeftJoinStream {
                                base: acc,
                                stages: vec![stage],
                                level: 0,
                                any_left_seen: false,
                                done: false,
                            }))
                        }
                    }
                }
                SpineFrame::SemiJoinRight {
                    right,
                    keys,
                    graph,
                    anti,
                } => {
                    // 不变量 I-4：SemiJoin / AntiJoin 绝不把 right 槽位加入 left_slots，仅在探测作用域收集 keys
                    let _ = &left_slots;
                    crate::exec::semi_join::build_semi_join_stream_at(
                        acc, right, keys, graph, anti, env, depth, right_id,
                    )?
                }
            };
            acc = wrap_analyzed(analyze.as_ref(), frame_id, frame_t0, acc);
        }

        Ok(acc)
    })
}

pub(crate) fn build_leaf_stream_at_pub<G: Graph>(
    op: &PhysicalOp,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    build_leaf_stream_at(op, env, depth, node_id)
}

fn build_leaf_stream_at<G: Graph>(
    op: &PhysicalOp,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    match op {
        PhysicalOp::Empty => Ok(RowStream::UnitOnce(false)),
        PhysicalOp::Values { vars, rows } => {
            let slots: Vec<Option<usize>> = vars
                .iter()
                .map(|v| env.state.var_layout.slot_of(&v.0))
                .collect();
            Ok(RowStream::Values(Box::new(ValuesStream {
                slots,
                rows: rows.clone(),
                pos: 0,
            })))
        }
        PhysicalOp::IndexScan { pattern, graph } => open_id_scan_stream(pattern, graph, env, depth),
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var,
            constraints,
            residual,
            filter_graph,
        } => open_id_range_scan_stream(
            pattern,
            graph,
            target_var,
            constraints,
            residual.as_ref(),
            filter_graph,
            env,
            depth,
        ),
        PhysicalOp::Project { input, projection } => {
            if projection.iter().any(|v| v.0 == "*") {
                let child = build_stream_inner_at(input, env, depth + 1, node_id + 1)?;
                if env.state.analyze.is_some() {
                    return Ok(RowStream::Project(Box::new(ProjectStream {
                        input: child,
                        drop_slots: Vec::new(),
                    })));
                }
                return Ok(child);
            }
            let keep_set: HashSet<usize> = projection
                .iter()
                .filter_map(|v| env.state.var_layout.slot_of(&v.0))
                .collect();
            let drop_slots: Vec<usize> = (0..env.state.var_layout.total_len())
                .filter(|s| !keep_set.contains(s))
                .collect();
            let child = build_stream_inner_at(input, env, depth + 1, node_id + 1)?;
            Ok(RowStream::Project(Box::new(ProjectStream {
                input: child,
                drop_slots,
            })))
        }
        PhysicalOp::Distinct(inner) => {
            let active_slots = collect_op_slots(inner, &env.state.var_layout);
            let child = with_active_limit_hint(env, None, |env| {
                build_stream_inner_at(inner, env, depth + 1, node_id + 1)
            })?;
            Ok(RowStream::Distinct(Box::new(DistinctStream {
                input: child,
                active_slots,
                seen: HashSet::new(),
                mem: MemoryScopeGuard::new(),
            })))
        }
        PhysicalOp::Reduced(inner) => {
            let child = build_stream_inner_at(inner, env, depth + 1, node_id + 1)?;
            if env.state.analyze.is_some() {
                Ok(RowStream::Project(Box::new(ProjectStream {
                    input: child,
                    drop_slots: Vec::new(),
                })))
            } else {
                Ok(child)
            }
        }
        PhysicalOp::OrderBy { input, conditions } => {
            open_order_by_stream(input, conditions, env, depth + 1, node_id)
        }
        PhysicalOp::Slice {
            input,
            start,
            length,
        } => open_slice_stream(input, *start, *length, env, depth + 1, node_id),
        PhysicalOp::Group {
            input,
            group_vars,
            aggregations,
        } => open_group_stream(input, group_vars, aggregations, env, depth + 1, node_id),
        PhysicalOp::GraphNames { graph } => Ok(RowStream::GraphNames(Box::new(GraphNamesStream {
            graph: graph.clone(),
            var_slot: graph_binding_var(graph).and_then(|v| env.state.var_layout.slot_of(&v.0)),
            idx: 0,
            candidates: None,
        }))),
        PhysicalOp::ForEachGraph { graph, inner } => {
            Ok(RowStream::ForEachGraph(Box::new(ForEachGraphStream::new(
                graph.clone(),
                inner.as_ref().clone(),
                env,
                depth + 1,
                node_id + 1,
            ))))
        }
        PhysicalOp::BackfillGraphVar { input, var, hidden } => {
            let child = build_stream_inner_at(input, env, depth + 1, node_id + 1)?;
            Ok(RowStream::BackfillGraphVar(Box::new(
                BackfillGraphVarStream {
                    input: child,
                    var_slot: env.state.var_layout.slot_of(&var.0),
                    hidden_slot: env.state.var_layout.slot_of(&hidden.0),
                },
            )))
        }
        PhysicalOp::Leapfrog {
            atoms,
            var_order,
            graph,
        } => open_wcoj_leapfrog_stream(atoms, var_order, graph, env, depth),
        PhysicalOp::PprPipe {
            input,
            node_var,
            seed_var,
            damping,
            preds,
            graph,
        } => {
            let child = build_stream_inner_at(input, env, depth + 1, node_id + 1)?;
            Ok(RowStream::PipeBridge(Box::new(PipeBridgeStream {
                input: Some(child),
                kind: PipeBridgeKind::Ppr {
                    node_var: node_var.clone(),
                    seed_var: seed_var.clone(),
                    damping: *damping,
                    preds: preds.clone(),
                    graph: graph.clone(),
                },
                cursor: MaterializedBindingCursor::empty(),
            })))
        }
        PhysicalOp::ScorePipe {
            input,
            node_var,
            model,
            graph,
        } => {
            let child = build_stream_inner_at(input, env, depth + 1, node_id + 1)?;
            Ok(RowStream::PipeBridge(Box::new(PipeBridgeStream {
                input: Some(child),
                kind: PipeBridgeKind::Score {
                    node_var: node_var.clone(),
                    model: model.clone(),
                    graph: graph.clone(),
                },
                cursor: MaterializedBindingCursor::empty(),
            })))
        }
        PhysicalOp::PathScan { .. }
        | PhysicalOp::Service { .. }
        | PhysicalOp::KnnScan { .. }
        | PhysicalOp::KnnAnnScan { .. }
        | PhysicalOp::PprScan { .. }
        | PhysicalOp::ScoreScan { .. }
        | PhysicalOp::BestCandidateScan { .. } => Ok(RowStream::LegacyBridge(Box::new(
            LegacyBridgeStream::new(op.clone(), depth),
        ))),
        PhysicalOp::Filter { .. }
        | PhysicalOp::Extend { .. }
        | PhysicalOp::Join { .. }
        | PhysicalOp::Union(..)
        | PhysicalOp::Minus { .. }
        | PhysicalOp::LeftJoin { .. }
        | PhysicalOp::SemiJoin { .. }
        | PhysicalOp::AntiJoin { .. } => build_stream_inner_at(op, env, depth, node_id),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_join_stream_at<G: Graph>(
    mut left: RowStream<G>,
    left_slots: &mut HashSet<usize>,
    right: &PhysicalOp,
    algorithm: JoinAlgorithm,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    right_node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    let right_slots = collect_op_slots(right, &env.state.var_layout);
    let common_slots: Vec<usize> = right_slots
        .iter()
        .copied()
        .filter(|s| left_slots.contains(s))
        .collect();
    left_slots.extend(right_slots);

    if let PhysicalOp::Service {
        silent,
        endpoint,
        inner,
    } = right
    {
        let service_node_id = env.state.analyze.as_ref().map(|_| right_node_id);
        return Ok(RowStream::ServiceJoin(Box::new(ServiceJoinStream::new(
            left,
            *silent,
            endpoint.clone(),
            inner.as_ref().clone(),
            None,
            service_node_id,
        ))));
    }
    if matches!(algorithm, JoinAlgorithm::IndexNestedLoop { .. }) {
        if let PhysicalOp::IndexScan { pattern, graph } = right {
            if let Some(mut stage) = try_build_inl_stage(pattern, graph, env)? {
                stage.set_analyze(env.state.analyze.clone(), right_node_id);
                if let RowStream::InlChain(chain) = &mut left {
                    chain.stages.push(stage);
                    return Ok(left);
                }
                return Ok(RowStream::InlChain(Box::new(InlChainStream {
                    base: left,
                    stages: vec![stage],
                    cur_row: SlotRow::new(env.state.var_layout.total_len()),
                    level: 0,
                    need_undo_leaf: false,
                })));
            }
        }
    }
    let stage = HashJoinStage {
        right_op: right.clone(),
        depth: depth + 1,
        base_node_id: right_node_id,
        common_slots,
    };
    if let RowStream::HashJoin(hj) = &mut left {
        if matches!(hj.state, HashJoinState::BuildLeft) {
            hj.stages.push(stage);
            return Ok(left);
        }
    }
    Ok(RowStream::HashJoin(Box::new(HashJoinStream {
        base: Some(left),
        stages: vec![stage],
        state: HashJoinState::BuildLeft,
        limit_hint: None,
    })))
}

// ===========================================================================
// 1. ValuesStream & MaterializedStream & LegacyBridgeStream
// ===========================================================================

pub(crate) struct ValuesStream {
    slots: Vec<Option<usize>>,
    rows: Vec<Vec<Option<Term>>>,
    pos: usize,
}

impl ValuesStream {
    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.pos >= self.rows.len() {
            return Ok(false);
        }
        out.clear();
        let src = &self.rows[self.pos];
        self.pos += 1;
        for (idx, cell) in src.iter().enumerate() {
            if let (Some(slot), Some(term)) =
                (self.slots.get(idx).copied().flatten(), cell.as_ref())
            {
                let val = env.resolve_or_intern(term)?;
                out.set(slot, val);
            }
        }
        env.row_checkpoint()?;
        Ok(true)
    }
}

pub(crate) struct MaterializedStream {
    rows: Vec<SlotRow>,
    pos: usize,
    mem: MemoryScopeGuard,
}

impl MaterializedStream {
    pub(crate) fn from_rows(rows: Vec<SlotRow>, mem: MemoryScopeGuard) -> Self {
        Self { rows, pos: 0, mem }
    }

    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.pos >= self.rows.len() {
            self.rows.clear();
            self.mem.adjust_to(0)?;
            return Ok(false);
        }
        out.copy_from_row(&self.rows[self.pos]);
        self.pos += 1;
        env.row_checkpoint()?;
        Ok(true)
    }
}

struct MaterializedBindingCursor {
    rows_rev: Vec<crate::exec::Bindings>,
    mem: MemoryScopeGuard,
    remaining_bytes: u64,
    freed_since_adjust: u64,
}

impl MaterializedBindingCursor {
    fn empty() -> Self {
        Self {
            rows_rev: Vec::new(),
            mem: MemoryScopeGuard::new(),
            remaining_bytes: 0,
            freed_since_adjust: 0,
        }
    }

    fn set_rows(&mut self, mut rows: Vec<crate::exec::Bindings>, mem: MemoryScopeGuard) {
        rows.reverse();
        self.remaining_bytes = if mem.has_lease() {
            estimate_rows_bytes(&rows)
        } else {
            0
        };
        self.rows_rev = rows;
        self.mem = mem;
        self.freed_since_adjust = 0;
    }

    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        let Some(src) = self.rows_rev.pop() else {
            self.remaining_bytes = 0;
            self.freed_since_adjust = 0;
            self.mem.adjust_to(0)?;
            return Ok(false);
        };
        let track = self.mem.has_lease();
        let row_bytes = if track {
            estimate_bindings_bytes(&src)
        } else {
            0
        };
        out.clear();
        let layout = env.state.var_layout.clone();
        for (name, term) in &src {
            if let Some(slot) = layout.slot_of(name) {
                let val = env.resolve_or_intern(term)?;
                out.set(slot, val);
            }
        }
        drop(src);
        if track {
            self.remaining_bytes = self.remaining_bytes.saturating_sub(row_bytes);
            self.freed_since_adjust = self.freed_since_adjust.saturating_add(row_bytes);
            // 随行流式弹出同步下调旧行内存租约，防止与 `EphemeralTermArena` 产生双倍峰值叠加
            if self.freed_since_adjust >= 32 * 1024 || self.rows_rev.is_empty() {
                self.freed_since_adjust = 0;
                self.mem.adjust_to(self.remaining_bytes)?;
            }
        }
        Ok(true)
    }
}

pub(crate) struct ServiceJoinStream<G: Graph> {
    left: Option<RowStream<G>>,
    silent: bool,
    endpoint: TermPat,
    inner: PhysicalOp,
    left_join: Option<(Option<Expr>, GraphName)>,
    service_node_id: Option<usize>,
    cursor: MaterializedBindingCursor,
}

impl<G: Graph> ServiceJoinStream<G> {
    fn new(
        left: RowStream<G>,
        silent: bool,
        endpoint: TermPat,
        inner: PhysicalOp,
        left_join: Option<(Option<Expr>, GraphName)>,
        service_node_id: Option<usize>,
    ) -> Self {
        Self {
            left: Some(left),
            silent,
            endpoint,
            inner,
            left_join,
            service_node_id,
            cursor: MaterializedBindingCursor::empty(),
        }
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if let Some(mut left_stream) = self.left.take() {
            let row_len = env.state.var_layout.total_len();
            let mut tmp = SlotRow::new(row_len);
            let mut left_rows = Vec::new();
            let mut left_mem = MemoryScopeGuard::new();
            while left_stream.next_row(env, &mut tmp)? {
                let b = env.decode_row_to_bindings(&tmp)?;
                if left_mem.has_lease() {
                    left_mem.charge(estimate_bindings_bytes(&b))?;
                }
                left_rows.push(b);
            }
            drop(left_stream);
            let silent = self.silent;
            let endpoint = &self.endpoint;
            let inner = &self.inner;
            let svc_t0 = self
                .service_node_id
                .map(|_| crate::exec::physical::WallInstant::now());
            if let (Some(col), Some(sid)) = (env.state.analyze.as_ref(), self.service_node_id) {
                col.record_open(sid);
            }
            let rows_res = if let Some((expr_opt, active_graph)) = &self.left_join {
                env.with_temp_exec_ctx(active_graph, |ctx| {
                    crate::exec::service::execute_service_left_join(
                        &left_rows,
                        expr_opt.as_ref(),
                        silent,
                        endpoint,
                        inner,
                        ctx,
                    )
                })
            } else {
                env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
                    crate::exec::service::execute_service_join(
                        &left_rows, silent, endpoint, inner, ctx,
                    )
                })
            };
            if let (Some(col), Some(sid), Some(t0)) =
                (env.state.analyze.as_ref(), self.service_node_id, svc_t0)
            {
                col.record_time_ns(sid, crate::exec::analyze::wall_elapsed_nanos(t0));
                if let Ok(ref rows) = rows_res {
                    col.record_rows(sid, rows.len() as u64);
                }
            }
            let rows = rows_res?;
            env.check_graph_error()?;
            drop(left_rows);
            drop(left_mem);
            let mut mem = MemoryScopeGuard::new();
            if mem.has_lease() && !rows.is_empty() {
                mem.charge(estimate_rows_bytes(&rows))?;
                mem.flush_pending()?;
            }
            self.cursor.set_rows(rows, mem);
        }
        self.cursor.next_row(env, out)
    }
}

pub(crate) struct LegacyBridgeStream {
    op: Option<Box<PhysicalOp>>,
    depth: usize,
    cursor: MaterializedBindingCursor,
}

impl LegacyBridgeStream {
    fn new(op: PhysicalOp, depth: usize) -> Self {
        Self {
            op: Some(Box::new(op)),
            depth,
            cursor: MaterializedBindingCursor::empty(),
        }
    }

    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if let Some(op) = self.op.take() {
            let tracked = env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
                execute_guarded_at(&op, ctx, self.depth)
            })?;
            env.check_graph_error()?;
            self.cursor.set_rows(tracked.rows, tracked.mem);
        }
        self.cursor.next_row(env, out)
    }
}

pub(crate) enum PipeBridgeKind {
    Ppr {
        node_var: String,
        seed_var: String,
        damping: f64,
        preds: Option<Vec<String>>,
        graph: GraphName,
    },
    Score {
        node_var: String,
        model: String,
        graph: GraphName,
    },
}

pub(crate) struct PipeBridgeStream<G: Graph> {
    input: Option<RowStream<G>>,
    kind: PipeBridgeKind,
    cursor: MaterializedBindingCursor,
}

impl<G: Graph> PipeBridgeStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if let Some(mut input) = self.input.take() {
            let mut row_buf = SlotRow::new(env.state.var_layout.total_len());
            let mut input_rows: Vec<crate::exec::Bindings> = Vec::new();
            let mut in_mem = MemoryScopeGuard::new();
            let track = in_mem.has_lease();
            while input.next_row(env, &mut row_buf)? {
                let b = env.decode_row_to_bindings(&row_buf)?;
                if track {
                    in_mem.charge(estimate_bindings_bytes(&b))?;
                }
                input_rows.push(b);
            }
            env.check_graph_error()?;
            drop(input);
            match self.kind {
                PipeBridgeKind::Ppr {
                    ref node_var,
                    ref seed_var,
                    damping,
                    ref preds,
                    ref graph,
                } => {
                    let mut seen = HashSet::new();
                    let mut seeds = Vec::new();
                    for row in &input_rows {
                        if let Some(Term::NamedNode(nn)) = row.get(seed_var) {
                            if seen.insert(nn.0.clone()) {
                                seeds.push(nn.0.clone());
                            }
                        }
                    }
                    drop(input_rows);
                    drop(in_mem);
                    if !seeds.is_empty() {
                        let rows = env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
                            execute_ppr_scan(
                                node_var,
                                &seeds,
                                damping,
                                preds.as_deref(),
                                graph,
                                ctx,
                            )
                        });
                        env.check_graph_error()?;
                        let mut mem = MemoryScopeGuard::new();
                        if mem.has_lease() && !rows.is_empty() {
                            mem.charge(estimate_rows_bytes(&rows))?;
                            mem.flush_pending()?;
                        }
                        self.cursor.set_rows(rows, mem);
                    }
                }
                PipeBridgeKind::Score {
                    ref node_var,
                    ref model,
                    ref graph,
                } => {
                    if !input_rows.is_empty() {
                        let out_rows = env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
                            execute_score_pipe_rows(input_rows, node_var, model, graph, ctx)
                        })?;
                        env.check_graph_error()?;
                        if track {
                            in_mem.adjust_to(estimate_rows_bytes(&out_rows))?;
                        }
                        self.cursor.set_rows(out_rows, in_mem);
                    }
                }
            }
        }
        self.cursor.next_row(env, out)
    }
}
// ===========================================================================

#[inline]
pub(crate) fn pattern_is_simple_id_scan(pat: &TriplePattern) -> bool {
    let ok_term = |t: &TermPat| {
        matches!(
            t,
            TermPat::Var(_) | TermPat::Iri(_) | TermPat::Literal(..) | TermPat::BlankNode(_)
        )
    };
    let ok_pred = match &pat.p {
        PredicatePat::Iri(_) => true,
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => true,
        _ => false,
    };
    ok_pred && ok_term(&pat.s) && ok_term(&pat.o)
}

#[inline]
pub(crate) fn term_pat_const_to_term(pat: &TermPat) -> Option<Term> {
    match pat {
        TermPat::Iri(i) => Some(Term::NamedNode(NamedNode::new(i.as_str()))),
        TermPat::BlankNode(b) => Some(Term::BlankNode(b.clone())),
        TermPat::Literal(lex, dt, lang, dir) => Some(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        _ => None,
    }
}

#[derive(Clone)]
enum ConstOrVarSlot {
    Const(SlotVal),
    LangConst(CanonLangKey),
    Var(Option<usize>),
}

#[derive(Clone)]
enum PredSpec {
    ConstOrd(u32),
    Var(Option<usize>),
}

struct GraphCursorEntry {
    g_id: u64,
    g_val: SlotVal,
}

pub(crate) struct IdScanStream<G: Graph> {
    _marker: std::marker::PhantomData<G>,
    graphs: Vec<GraphCursorEntry>,
    graph_idx: usize,
    g_var_slot: Option<usize>,
    s_spec: ConstOrVarSlot,
    p_spec: PredSpec,
    o_spec: ConstOrVarSlot,
    s_const_id: Option<u64>,
    o_const_id: Option<u64>,
    cursor: Option<RawTripleCursor>,
    last_p_ord_cache: Option<(u32, SlotVal)>,
}

impl<G: Graph> IdScanStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        loop {
            if self.cursor.is_none() {
                if self.graph_idx >= self.graphs.len() {
                    return Ok(false);
                }
                let entry = &self.graphs[self.graph_idx];
                self.graph_idx += 1;
                let p_ord = match &self.p_spec {
                    PredSpec::ConstOrd(ord) => Some(*ord),
                    PredSpec::Var(_) => None,
                };
                self.cursor = env.graph.open_id_scan_cursor(
                    entry.g_id,
                    self.s_const_id,
                    p_ord,
                    self.o_const_id,
                );
                if self.cursor.is_none() {
                    env.check_graph_error()?;
                    return Err(ExprError::Storage(
                        "unexpected None cursor on native graph".into(),
                    ));
                }
            }

            let cur = self.cursor.as_mut().expect("cursor initialized");
            match cur.next() {
                Some(Ok((s_id, p_ord, o_id))) => {
                    env.tick_checkpoint()?;
                    let entry = &self.graphs[self.graph_idx - 1];

                    if let ConstOrVarSlot::LangConst(expected_key) = &self.s_spec {
                        if env.canon_key(SlotVal(s_id))? != *expected_key {
                            continue;
                        }
                    }
                    if let ConstOrVarSlot::LangConst(expected_key) = &self.o_spec {
                        if env.canon_key(SlotVal(o_id))? != *expected_key {
                            continue;
                        }
                    }

                    out.clear();
                    if let Some(gs) = self.g_var_slot {
                        out.set(gs, entry.g_val);
                    }
                    if let ConstOrVarSlot::Var(Some(ss)) = self.s_spec {
                        let existing = out.get(ss);
                        if !existing.is_unbound()
                            && !slot_same_id_or_canon(existing, SlotVal(s_id), env)?
                        {
                            continue;
                        }
                        out.set(ss, SlotVal(s_id));
                    }
                    if let PredSpec::Var(Some(ps)) = self.p_spec {
                        let p_val =
                            resolve_cached_p_ord(env.graph, &mut self.last_p_ord_cache, p_ord)?;
                        let existing = out.get(ps);
                        if !existing.is_unbound() && !slot_same_id_or_canon(existing, p_val, env)? {
                            continue;
                        }
                        out.set(ps, p_val);
                    }
                    if let ConstOrVarSlot::Var(Some(os)) = self.o_spec {
                        let existing = out.get(os);
                        if !existing.is_unbound()
                            && !slot_same_id_or_canon(existing, SlotVal(o_id), env)?
                        {
                            continue;
                        }
                        out.set(os, SlotVal(o_id));
                    }
                    env.row_checkpoint()?;
                    return Ok(true);
                }
                Some(Err(e)) => return Err(ExprError::from_storage(e)),
                None => {
                    self.cursor = None;
                    env.check_graph_error()?;
                }
            }
        }
    }
}

#[inline]
fn slot_same_id_or_canon<G: Graph>(
    a: SlotVal,
    b: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    if a.0 == b.0 {
        return Ok(true);
    }
    if !slot_val_needs_canon_lookup(a) && !slot_val_needs_canon_lookup(b) {
        return Ok(false);
    }
    Ok(env.canon_key(a)? == env.canon_key(b)?)
}

#[inline]
fn resolve_cached_p_ord<G: Graph>(
    graph: &G,
    cache: &mut Option<(u32, SlotVal)>,
    p_ord: u32,
) -> Result<SlotVal, ExprError> {
    if let Some((cached_ord, val)) = *cache {
        if cached_ord == p_ord {
            return Ok(val);
        }
    }
    let Some(tid) = graph
        .pred_ord_to_term_id(p_ord)
        .map_err(ExprError::from_storage)?
    else {
        return Err(ExprError::Storage(format!(
            "missing live predicate TermId for ordinal {p_ord}"
        )));
    };
    let val = SlotVal(tid);
    *cache = Some((p_ord, val));
    Ok(val)
}

pub(crate) fn open_id_scan_stream_pub<G: Graph>(
    pattern: &TriplePattern,
    graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
) -> Result<RowStream<G>, ExprError> {
    open_id_scan_stream(pattern, graph, env, depth)
}

fn open_id_scan_stream<G: Graph>(
    pattern: &TriplePattern,
    graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
) -> Result<RowStream<G>, ExprError> {
    let fallback = || -> RowStream<G> {
        RowStream::LegacyBridge(Box::new(LegacyBridgeStream::new(
            PhysicalOp::IndexScan {
                pattern: pattern.clone(),
                graph: graph.clone(),
            },
            depth,
        )))
    };

    if matches!(&pattern.s, TermPat::Literal(..)) {
        return Ok(RowStream::Exhausted);
    }
    if let PredicatePat::Path(p) = &pattern.p {
        if !matches!(p, PathExpr::Iri(v) if v.starts_with('?')) {
            return Ok(RowStream::Exhausted);
        }
    }
    if !env.graph.supports_native_term_ids() || !pattern_is_simple_id_scan(pattern) {
        return Ok(fallback());
    }

    enum ScanScope {
        Empty,
        Single(Option<NamedNode>),
        ComplexNamed,
        ComplexOther,
    }
    let scope = match env.state.effective_default(graph) {
        ConcreteGraph::Empty => ScanScope::Empty,
        ConcreteGraph::Single(g_opt) => ScanScope::Single(g_opt.cloned()),
        ConcreteGraph::Complex => match graph {
            GraphName::Variable(_) | GraphName::Enumerate { .. } => ScanScope::ComplexNamed,
            _ => ScanScope::ComplexOther,
        },
    };
    let mut graphs: Vec<GraphCursorEntry> = Vec::new();
    let mut single_g_opt: Option<Option<NamedNode>> = None;

    match scope {
        ScanScope::Empty => {
            env.check_graph_error()?;
            return Ok(RowStream::Exhausted);
        }
        ScanScope::Single(g_opt) => {
            single_g_opt = Some(g_opt);
        }
        ScanScope::ComplexNamed => {
            let Some(pairs) = env.dataset_named_graph_ids()? else {
                return Ok(fallback());
            };
            let need_g_val = graph_binding_var(graph).is_some();
            for (_gn, gid) in pairs {
                let g_val = if need_g_val {
                    SlotVal(gid)
                } else {
                    SLOT_UNBOUND
                };
                graphs.push(GraphCursorEntry { g_id: gid, g_val });
            }
            if graphs.is_empty() {
                return Ok(RowStream::Exhausted);
            }
        }
        ScanScope::ComplexOther => return Ok(fallback()),
    }

    // 谓语解析（保留 TrackingGraph OCC）
    let p_spec = match &pattern.p {
        PredicatePat::Iri(iri) => {
            let p_nn = NamedNode::new(iri.as_str());
            if let Some(ref g_opt) = single_g_opt {
                match env.graph.resolve_graph_pred_ids(g_opt.as_ref(), &p_nn) {
                    ResolvedGraphPred::Found(g_id, p_ord) => {
                        env.check_graph_error()?;
                        graphs.push(GraphCursorEntry {
                            g_id,
                            g_val: SLOT_UNBOUND,
                        });
                        PredSpec::ConstOrd(p_ord)
                    }
                    ResolvedGraphPred::NotFound => {
                        env.check_graph_error()?;
                        return Ok(RowStream::Exhausted);
                    }
                    ResolvedGraphPred::Unsupported => return Ok(fallback()),
                }
            } else {
                // 多命名图：解析一次 p_ord（不同图共享同一全局谓语表）
                match env.graph.resolve_term_id(&Term::NamedNode(p_nn)) {
                    ResolvedTermId::Found(pid) => {
                        env.check_graph_error()?;
                        let Some(p_ord) = env
                            .graph
                            .term_id_to_pred_ord(pid)
                            .map_err(ExprError::from_storage)?
                        else {
                            return Ok(RowStream::Exhausted);
                        };
                        PredSpec::ConstOrd(p_ord)
                    }
                    ResolvedTermId::NotFound => {
                        env.check_graph_error()?;
                        return Ok(RowStream::Exhausted);
                    }
                    ResolvedTermId::Unsupported => return Ok(fallback()),
                }
            }
        }
        PredicatePat::Path(PathExpr::Iri(v)) => {
            if let Some(ref g_opt) = single_g_opt {
                match env.graph.resolve_graph_id(g_opt.as_ref()) {
                    ResolvedGraphId::Found(g_id) => {
                        env.check_graph_error()?;
                        graphs.push(GraphCursorEntry {
                            g_id,
                            g_val: SLOT_UNBOUND,
                        });
                    }
                    ResolvedGraphId::NotFound => {
                        env.check_graph_error()?;
                        return Ok(RowStream::Exhausted);
                    }
                    ResolvedGraphId::Unsupported => return Ok(fallback()),
                }
            }
            let slot = env.state.var_layout.slot_of(&v[1..]);
            PredSpec::Var(slot)
        }
        PredicatePat::Path(_) => return Ok(RowStream::Exhausted),
    };

    // 主宾常量解析
    let mut s_const_id = None;
    let s_spec = match &pattern.s {
        TermPat::Var(v) => ConstOrVarSlot::Var(env.state.var_layout.slot_of(v)),
        other => {
            let term = term_pat_const_to_term(other).expect("simple term");
            match env.graph.resolve_term_id(&term) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    s_const_id = Some(id);
                    ConstOrVarSlot::Const(SlotVal(id))
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(RowStream::Exhausted);
                }
                _ => return Ok(fallback()),
            }
        }
    };

    let mut o_const_id = None;
    let o_spec = match &pattern.o {
        TermPat::Var(v) => ConstOrVarSlot::Var(env.state.var_layout.slot_of(v)),
        TermPat::Literal(lex, dt, Some(lang), dir) => {
            let term = Term::Literal(Literal {
                lexical: lex.clone(),
                datatype: dt.clone(),
                lang: Some(lang.to_ascii_lowercase()),
                dir: *dir,
            });
            let interned = env.state.ephemeral.intern(&term)?;
            let key = env.canon_key(interned)?;
            ConstOrVarSlot::LangConst(key)
        }
        other => {
            let term = term_pat_const_to_term(other).expect("simple term");
            match env.graph.resolve_term_id(&term) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    o_const_id = Some(id);
                    ConstOrVarSlot::Const(SlotVal(id))
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(RowStream::Exhausted);
                }
                _ => return Ok(fallback()),
            }
        }
    };

    Ok(RowStream::IdScan(Box::new(IdScanStream {
        _marker: std::marker::PhantomData,
        graphs,
        graph_idx: 0,
        g_var_slot: graph_binding_var(graph).and_then(|v| env.state.var_layout.slot_of(&v.0)),
        s_spec,
        p_spec,
        o_spec,
        s_const_id,
        o_const_id,
        cursor: None,
        last_p_ord_cache: None,
    })))
}

// ===========================================================================
// 3. IdRangeScanStream & OrderedIndexStream（#151 保序区间 + 零排序输出）
// ===========================================================================

pub(crate) struct IdRangeScanStream<G: Graph> {
    _marker: std::marker::PhantomData<G>,
    stream: OrderedRangeStream,
    segments: ActiveRangeSegments,
    constraints: Vec<ScalarRangeConstraint>,
    residual: Option<Expr>,
    filter_graph: GraphName,
    s_slot: Option<usize>,
    s_const: Option<u64>,
    o_slot: Option<usize>,
    same_so: bool,
}

impl<G: Graph> IdRangeScanStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        while let Some((s_id, o_id)) = self.stream.next_pair()? {
            env.tick_checkpoint()?;
            if let Some(sc) = self.s_const {
                if s_id != sc {
                    continue;
                }
            }
            if self.same_so && s_id != o_id {
                continue;
            }
            out.clear();
            if let Some(ss) = self.s_slot {
                out.set(ss, SlotVal(s_id));
            }
            if let Some(os) = self.o_slot {
                out.set(os, SlotVal(o_id));
            }
            if !self.segments.is_in_inner(o_id) {
                let mut ok = true;
                for c in &self.constraints {
                    if !eval_slot_filter(&c.expr, out, &self.filter_graph, env)? {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
            }
            if let Some(res) = &self.residual {
                if !eval_slot_filter(res, out, &self.filter_graph, env)? {
                    continue;
                }
            }
            env.row_checkpoint()?;
            return Ok(true);
        }
        env.check_graph_error()?;
        Ok(false)
    }
}

#[allow(clippy::too_many_arguments)]
fn open_id_range_scan_stream<G: Graph>(
    pattern: &TriplePattern,
    graph: &GraphName,
    target_var: &str,
    constraints: &[ScalarRangeConstraint],
    residual: Option<&Expr>,
    filter_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
) -> Result<RowStream<G>, ExprError> {
    let fallback_to_filter = |env: &mut SlotEvalEnv<'_, G>| -> Result<RowStream<G>, ExprError> {
        let mut s = open_id_scan_stream(pattern, graph, env, depth)?;
        for c in constraints {
            s = push_transform_step(
                s,
                TransformStep::Filter {
                    expr: c.expr.clone(),
                    graph: filter_graph.clone(),
                    fast: None,
                },
            );
        }
        if let Some(res) = residual {
            s = push_transform_step(
                s,
                TransformStep::Filter {
                    expr: res.clone(),
                    graph: filter_graph.clone(),
                    fast: None,
                },
            );
        }
        Ok(s)
    };

    if !env.graph.supports_inline_ordered_scalars() || matches!(&pattern.s, TermPat::Literal(..)) {
        return fallback_to_filter(env);
    }
    let PredicatePat::Iri(pred_iri) = &pattern.p else {
        return fallback_to_filter(env);
    };
    let TermPat::Var(ov) = &pattern.o else {
        return fallback_to_filter(env);
    };
    if ov != target_var
        || !matches!(
            &pattern.s,
            TermPat::Var(_) | TermPat::Iri(_) | TermPat::BlankNode(_)
        )
    {
        return fallback_to_filter(env);
    }
    let g_opt = match env.state.effective_default(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            env.check_graph_error()?;
            return Ok(RowStream::Exhausted);
        }
        ConcreteGraph::Complex => return fallback_to_filter(env),
    };
    let (g_id, p_ord) = match env
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri.as_str()))
    {
        ResolvedGraphPred::Found(g_id, p_ord) => {
            env.check_graph_error()?;
            (g_id, p_ord)
        }
        ResolvedGraphPred::NotFound => {
            env.check_graph_error()?;
            return Ok(RowStream::Exhausted);
        }
        ResolvedGraphPred::Unsupported => return fallback_to_filter(env),
    };
    let Some(tags) = env.graph.inspect_pred_object_tags(g_id, p_ord) else {
        env.check_graph_error()?;
        return fallback_to_filter(env);
    };
    if tags.is_empty() {
        env.check_graph_error()?;
        return Ok(RowStream::Exhausted);
    }
    let segments = compile_constraints(constraints, tags);
    if segments.outer.is_empty() {
        env.check_graph_error()?;
        return Ok(RowStream::Exhausted);
    }
    let s_const = match &pattern.s {
        TermPat::Var(_) => None,
        other => {
            let t = term_pat_const_to_term(other).expect("simple subject");
            match env.graph.resolve_term_id(&t) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    Some(id)
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(RowStream::Exhausted);
                }
                _ => {
                    env.check_graph_error()?;
                    return fallback_to_filter(env);
                }
            }
        }
    };
    let Some(stream) =
        OrderedRangeStream::open(env.graph, g_id, p_ord, &segments.outer, tags, false, false)?
    else {
        env.check_graph_error()?;
        return fallback_to_filter(env);
    };
    let s_slot = match &pattern.s {
        TermPat::Var(sv) => env.state.var_layout.slot_of(sv),
        _ => None,
    };
    let o_slot = env.state.var_layout.slot_of(ov);
    let same_so = matches!(&pattern.s, TermPat::Var(sv) if sv == ov);
    Ok(RowStream::IdRangeScan(Box::new(IdRangeScanStream {
        _marker: std::marker::PhantomData,
        stream,
        segments,
        constraints: constraints.to_vec(),
        residual: residual.cloned(),
        filter_graph: filter_graph.clone(),
        s_slot,
        s_const,
        o_slot,
        same_so,
    })))
}

pub(crate) struct OrderedIndexStream {
    stream: OrderedRangeStream,
    segments: ActiveRangeSegments,
    constraints: Vec<ScalarRangeConstraint>,
    residual: Option<Expr>,
    filter_graph: GraphName,
    s_slot: Option<usize>,
    s_const: Option<u64>,
    o_slot: Option<usize>,
}

impl OrderedIndexStream {
    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        while let Some((s_id, o_id)) = self.stream.next_pair()? {
            env.tick_checkpoint()?;
            if let Some(sc) = self.s_const {
                if s_id != sc {
                    continue;
                }
            }
            out.clear();
            if let Some(ss) = self.s_slot {
                out.set(ss, SlotVal(s_id));
            }
            if let Some(os) = self.o_slot {
                out.set(os, SlotVal(o_id));
            }
            if !self.segments.is_in_inner(o_id) {
                let mut ok = true;
                for c in &self.constraints {
                    if !eval_slot_filter(&c.expr, out, &self.filter_graph, env)? {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
            }
            if let Some(res) = &self.residual {
                if !eval_slot_filter(res, out, &self.filter_graph, env)? {
                    continue;
                }
            }
            env.row_checkpoint()?;
            return Ok(true);
        }
        env.check_graph_error()?;
        Ok(false)
    }
}

fn try_open_orderby_inline_stream<G: Graph>(
    input: &PhysicalOp,
    conditions: &[(Expr, bool)],
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<RowStream<G>>, ExprError> {
    if conditions.len() != 1 {
        return Ok(None);
    }
    let Expr::Variable(v) = &conditions[0].0 else {
        return Ok(None);
    };
    let (pattern, graph, constraints, residual, filter_graph) = match input {
        PhysicalOp::IndexScan { pattern, graph } => (pattern, graph, [].as_slice(), None, graph),
        PhysicalOp::IndexRangeScan {
            pattern,
            graph,
            target_var,
            constraints,
            residual,
            filter_graph,
        } if target_var == &v.0 => (
            pattern,
            graph,
            constraints.as_slice(),
            residual.as_ref(),
            filter_graph,
        ),
        _ => return Ok(None),
    };
    if crate::exec::physical::eligible_single_pred_object_scan(pattern)
        .is_none_or(|(_, o_var)| o_var != v.0)
    {
        return Ok(None);
    }
    if !env.graph.supports_inline_ordered_scalars()
        || !matches!(
            &pattern.s,
            TermPat::Var(_) | TermPat::Iri(_) | TermPat::BlankNode(_)
        )
    {
        return Ok(None);
    }
    let PredicatePat::Iri(pred_iri) = &pattern.p else {
        return Ok(None);
    };
    let g_opt = match env.state.effective_default(graph) {
        ConcreteGraph::Single(g_opt) => g_opt,
        ConcreteGraph::Empty => {
            env.check_graph_error()?;
            return Ok(Some(RowStream::Exhausted));
        }
        ConcreteGraph::Complex => return Ok(None),
    };
    let (g_id, p_ord) = match env
        .graph
        .resolve_graph_pred_ids(g_opt, &NamedNode::new(pred_iri.as_str()))
    {
        ResolvedGraphPred::Found(g_id, p_ord) => {
            env.check_graph_error()?;
            (g_id, p_ord)
        }
        ResolvedGraphPred::NotFound => {
            env.check_graph_error()?;
            return Ok(Some(RowStream::Exhausted));
        }
        ResolvedGraphPred::Unsupported => return Ok(None),
    };
    let Some(tags) = env.graph.inspect_pred_object_tags(g_id, p_ord) else {
        env.check_graph_error()?;
        return Ok(None);
    };
    if tags.is_empty() {
        env.check_graph_error()?;
        return Ok(Some(RowStream::Exhausted));
    }
    let Some(asc) = inline_order_whitelist(tags, conditions, &v.0) else {
        return Ok(None);
    };
    let segments = compile_constraints(constraints, tags);
    if segments.outer.is_empty() {
        env.check_graph_error()?;
        return Ok(Some(RowStream::Exhausted));
    }
    let s_const = match &pattern.s {
        TermPat::Var(_) => None,
        other => {
            let t = term_pat_const_to_term(other).expect("simple subject");
            match env.graph.resolve_term_id(&t) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    Some(id)
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(Some(RowStream::Exhausted));
                }
                _ => {
                    env.check_graph_error()?;
                    return Ok(None);
                }
            }
        }
    };
    let Some(stream) =
        OrderedRangeStream::open(env.graph, g_id, p_ord, &segments.outer, tags, !asc, true)?
    else {
        env.check_graph_error()?;
        return Ok(None);
    };
    let s_slot = match &pattern.s {
        TermPat::Var(sv) => env.state.var_layout.slot_of(sv),
        _ => None,
    };
    let o_slot = env.state.var_layout.slot_of(&v.0);
    Ok(Some(RowStream::OrderedIndexScan(Box::new(
        OrderedIndexStream {
            stream,
            segments,
            constraints: constraints.to_vec(),
            residual: residual.cloned(),
            filter_graph: filter_graph.clone(),
            s_slot,
            s_const,
            o_slot,
        },
    ))))
}

// ===========================================================================
// 4. InlChainStream（动态绑定掩码 INL，8 种原生指针探测 Zero Materialize）
// ===========================================================================

enum InlRightCursor {
    SinglePoint {
        pending: bool,
        g_val: SlotVal,
        s_val: SlotVal,
        p_val: SlotVal,
        o_val: SlotVal,
    },
    SubjectPredToObj {
        g_val: SlotVal,
        s_val: SlotVal,
        p_val: SlotVal,
        cur: RawIdCursor,
    },
    ObjectPredToSubj {
        g_val: SlotVal,
        p_val: SlotVal,
        o_val: SlotVal,
        cur: RawIdCursor,
    },
    SubjectToPredObj {
        g_val: SlotVal,
        s_val: SlotVal,
        cur: RawPredObjCursor,
    },
    TripleScan {
        g_val: SlotVal,
        p_const_val: Option<SlotVal>,
        cur: RawTripleCursor,
    },
}

pub(super) enum InlGraphTarget {
    Empty,
    Single(Option<NamedNode>, Option<(u64, SlotVal)>),
    MultiNamed(Option<usize>), // optional g_var_slot
}

type CachedPredConst = (NamedNode, Option<(u64, u32, SlotVal)>);

pub(super) struct InlStage {
    pub(super) graph_target: InlGraphTarget,
    pub(super) s_slot: Option<usize>,
    s_const_id: Option<u64>,
    pub(super) p_slot: Option<usize>,
    p_const_nn: Option<CachedPredConst>,
    pub(super) o_slot: Option<usize>,
    o_const: ConstOrVarSlot,
    pending_graphs: Vec<(u64, SlotVal)>,
    graph_pos: usize,
    active_cursor: Option<InlRightCursor>,
    last_p_ord_cache: Option<(u32, SlotVal)>,
    undo: [(usize, SlotVal); 4],
    undo_len: u8,
    analyze_target: Option<(Arc<crate::exec::analyze::AnalyzeCollector>, usize)>,
}

impl InlStage {
    pub(super) fn set_analyze(
        &mut self,
        analyze: Option<Arc<crate::exec::analyze::AnalyzeCollector>>,
        node_id: usize,
    ) {
        self.analyze_target = analyze.map(|col| (col, node_id));
    }
}

pub(crate) struct InlChainStream<G: Graph> {
    base: RowStream<G>,
    stages: Vec<InlStage>,
    cur_row: SlotRow,
    level: usize,
    need_undo_leaf: bool,
}

fn empty_inl_stage() -> InlStage {
    InlStage {
        graph_target: InlGraphTarget::Empty,
        s_slot: None,
        s_const_id: None,
        p_slot: None,
        p_const_nn: None,
        o_slot: None,
        o_const: ConstOrVarSlot::Const(SLOT_UNBOUND),
        pending_graphs: Vec::new(),
        graph_pos: 0,
        active_cursor: None,
        last_p_ord_cache: None,
        undo: [(0, SLOT_UNBOUND); 4],
        undo_len: 0,
        analyze_target: None,
    }
}

pub(super) fn try_build_inl_stage<G: Graph>(
    pattern: &TriplePattern,
    graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<InlStage>, ExprError> {
    if !env.graph.supports_native_term_ids()
        || !pattern_is_simple_id_scan(pattern)
        || matches!(&pattern.s, TermPat::Literal(..))
    {
        return Ok(None);
    }

    let concrete = env.state.effective_default(graph);
    let graph_target = match concrete {
        ConcreteGraph::Empty => InlGraphTarget::Empty,
        ConcreteGraph::Single(g_opt) => {
            let owned_g = g_opt.cloned();
            let resolved = match &pattern.p {
                PredicatePat::Iri(_) => None,
                PredicatePat::Path(_) => match env.graph.resolve_graph_id(owned_g.as_ref()) {
                    ResolvedGraphId::Found(gid) => {
                        env.check_graph_error()?;
                        Some((gid, SLOT_UNBOUND))
                    }
                    ResolvedGraphId::NotFound => {
                        env.check_graph_error()?;
                        return Ok(None); // 交由 HashJoin 走 Empty/OCC 回退
                    }
                    ResolvedGraphId::Unsupported => return Ok(None),
                },
            };
            InlGraphTarget::Single(owned_g, resolved)
        }
        ConcreteGraph::Complex => match graph {
            GraphName::Variable(gv) => {
                InlGraphTarget::MultiNamed(env.state.var_layout.slot_of(&gv.0))
            }
            GraphName::Enumerate { backfill } => InlGraphTarget::MultiNamed(
                backfill
                    .as_ref()
                    .and_then(|v| env.state.var_layout.slot_of(&v.0)),
            ),
            _ => return Ok(None),
        },
    };

    let s_slot = match &pattern.s {
        TermPat::Var(v) => env.state.var_layout.slot_of(v),
        _ => None,
    };
    let s_const_id = match &pattern.s {
        TermPat::Var(_) => None,
        other => {
            let t = term_pat_const_to_term(other).expect("simple subject");
            match env.graph.resolve_term_id(&t) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    Some(id)
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(Some(empty_inl_stage()));
                }
                _ => return Ok(None),
            }
        }
    };

    let (p_slot, p_const_nn) = match &pattern.p {
        PredicatePat::Iri(iri) => {
            let nn = NamedNode::new(iri.as_str());
            let single_info;
            if let InlGraphTarget::Single(ref g_opt, _) = graph_target {
                match env.graph.resolve_graph_pred_ids(g_opt.as_ref(), &nn) {
                    ResolvedGraphPred::Found(g_id, p_ord) => {
                        env.check_graph_error()?;
                        let p_val = SlotVal(
                            env.graph
                                .pred_ord_to_term_id(p_ord)
                                .map_err(ExprError::from_storage)?
                                .unwrap_or(0),
                        );
                        single_info = Some((g_id, p_ord, p_val));
                    }
                    ResolvedGraphPred::NotFound => {
                        env.check_graph_error()?;
                        return Ok(Some(empty_inl_stage()));
                    }
                    ResolvedGraphPred::Unsupported => return Ok(None),
                }
            } else {
                // MultiNamed 仅检查是否存在于全库谓语中
                if let ResolvedTermId::Found(pid) =
                    env.graph.resolve_term_id(&Term::NamedNode(nn.clone()))
                {
                    if let Some(p_ord) = env
                        .graph
                        .term_id_to_pred_ord(pid)
                        .map_err(ExprError::from_storage)?
                    {
                        single_info = Some((0, p_ord, SlotVal(pid)));
                    } else {
                        return Ok(Some(empty_inl_stage()));
                    }
                } else {
                    env.check_graph_error()?;
                    return Ok(Some(empty_inl_stage()));
                }
            }
            (None, Some((nn, single_info)))
        }
        PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => {
            (env.state.var_layout.slot_of(&v[1..]), None)
        }
        PredicatePat::Path(_) => return Ok(None),
    };

    let o_slot = match &pattern.o {
        TermPat::Var(v) => env.state.var_layout.slot_of(v),
        _ => None,
    };
    let o_const = match &pattern.o {
        TermPat::Var(v) => ConstOrVarSlot::Var(env.state.var_layout.slot_of(v)),
        TermPat::Literal(lex, dt, Some(lang), dir) => {
            let term = Term::Literal(Literal {
                lexical: lex.clone(),
                datatype: dt.clone(),
                lang: Some(lang.to_ascii_lowercase()),
                dir: *dir,
            });
            let interned = env.state.ephemeral.intern(&term)?;
            ConstOrVarSlot::LangConst(env.canon_key(interned)?)
        }
        other => {
            let term = term_pat_const_to_term(other).expect("simple object");
            match env.graph.resolve_term_id(&term) {
                ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                    env.check_graph_error()?;
                    ConstOrVarSlot::Const(SlotVal(id))
                }
                ResolvedTermId::NotFound => {
                    env.check_graph_error()?;
                    return Ok(Some(empty_inl_stage()));
                }
                _ => return Ok(None),
            }
        }
    };

    Ok(Some(InlStage {
        graph_target,
        s_slot,
        s_const_id,
        p_slot,
        p_const_nn,
        o_slot,
        o_const,
        pending_graphs: Vec::new(),
        graph_pos: 0,
        active_cursor: None,
        last_p_ord_cache: None,
        undo: [(0, SLOT_UNBOUND); 4],
        undo_len: 0,
        analyze_target: None,
    }))
}

impl InlStage {
    #[inline]
    fn restore_row(&mut self, row: &mut SlotRow) {
        for i in (0..self.undo_len as usize).rev() {
            let (slot, prev) = self.undo[i];
            row.set(slot, prev);
        }
        self.undo_len = 0;
    }

    #[inline]
    fn reset_probes(&mut self, row: &mut SlotRow) {
        self.restore_row(row);
        self.active_cursor = None;
        self.pending_graphs.clear();
        self.graph_pos = 0;
    }

    #[inline]
    pub(super) fn clear_probes(&mut self) {
        self.active_cursor = None;
        self.pending_graphs.clear();
        self.graph_pos = 0;
        self.undo_len = 0;
    }

    pub(super) fn prepare_left_probes<G: Graph>(
        &mut self,
        left_row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(), ExprError> {
        if let Some((col, id)) = &self.analyze_target {
            col.record_open(*id);
        }
        let _inl_timer = InlTimer::new(self.analyze_target.clone());
        self.pending_graphs.clear();
        self.graph_pos = 0;
        self.active_cursor = None;
        self.undo_len = 0;

        if matches!(self.graph_target, InlGraphTarget::Empty) {
            return Ok(());
        }

        // 检查左行中已知的谓语变量是否合法 IRI 且存在
        if let Some(ps) = self.p_slot {
            let p_val = left_row.get(ps);
            if !p_val.is_unbound() {
                if crate::exec::slot::slot_is_iri_fast(p_val) == Some(false) || p_val.is_ephemeral()
                {
                    return Ok(());
                }
                if env
                    .graph
                    .term_id_to_pred_ord(p_val.0)
                    .map_err(ExprError::from_storage)?
                    .is_none()
                {
                    return Ok(());
                }
            }
        }

        // 检查左行中已知的主语/宾语变量若非空/非 @lang 临时项，提前零匹配剪枝
        if let Some(ss) = self.s_slot {
            let sv = left_row.get(ss);
            if !sv.is_unbound()
                && sv.is_ephemeral()
                && !matches!(
                    sv.ephemeral_subtag(),
                    EPHEM_LANG_LITERAL | EPHEM_TRIPLE_TERM
                )
            {
                return Ok(());
            }
        }
        if let Some(os) = self.o_slot {
            let ov = left_row.get(os);
            if !ov.is_unbound()
                && ov.is_ephemeral()
                && !matches!(
                    ov.ephemeral_subtag(),
                    EPHEM_LANG_LITERAL | EPHEM_TRIPLE_TERM
                )
            {
                return Ok(());
            }
        }

        match &self.graph_target {
            InlGraphTarget::Empty => {}
            InlGraphTarget::Single(_, Some((g_id, g_val))) => {
                self.pending_graphs.push((*g_id, *g_val));
            }
            InlGraphTarget::Single(g_opt, None) => {
                if let Some((_, Some((g_id, _, _)))) = self.p_const_nn {
                    let g_val = match g_opt {
                        Some(nn) => env.resolve_or_intern(&Term::NamedNode(nn.clone()))?,
                        None => SLOT_UNBOUND,
                    };
                    self.pending_graphs.push((g_id, g_val));
                }
            }
            InlGraphTarget::MultiNamed(maybe_g_slot) => {
                let bound_g = maybe_g_slot
                    .map(|gs| left_row.get(gs))
                    .filter(|v| !v.is_unbound());
                let Some(pairs) = env.dataset_named_graph_ids()? else {
                    return Ok(());
                };
                if let Some(bg) = bound_g {
                    if crate::exec::slot::slot_is_iri_fast(bg) == Some(false) {
                        return Ok(());
                    }
                    let bg_term = env.decode_slot(bg)?;
                    let Term::NamedNode(bg_nn) = bg_term else {
                        return Ok(());
                    };
                    for (gn, gid) in pairs {
                        if gn == bg_nn {
                            self.pending_graphs.push((gid, bg));
                            break;
                        }
                    }
                } else {
                    for (gn, gid) in pairs {
                        let gv = env.resolve_or_intern(&Term::NamedNode(gn))?;
                        self.pending_graphs.push((gid, gv));
                    }
                }
            }
        }
        Ok(())
    }

    fn open_next_graph_cursor<G: Graph>(
        &mut self,
        left_row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<bool, ExprError> {
        while self.graph_pos < self.pending_graphs.len() {
            let (g_id, g_val) = self.pending_graphs[self.graph_pos];
            self.graph_pos += 1;

            // 当前探测掩码计算
            let s_val = if let Some(sid) = self.s_const_id {
                Some(SlotVal(sid))
            } else if let Some(ss) = self.s_slot {
                let v = left_row.get(ss);
                if v.is_unbound() {
                    None
                } else {
                    Some(v)
                }
            } else {
                None
            };
            let s_push_id = match s_val {
                Some(v) if !v.is_ephemeral() => {
                    if env.canon_key(v)? == CanonLangKey::Direct(v.0) {
                        Some(v.0)
                    } else {
                        None // `@lang` 变量在扫描后按 CanonLangKey 过滤
                    }
                }
                _ => None,
            };

            let (p_ord_opt, p_val_opt) = if let Some((_, Some((_, p_ord, p_val)))) = self.p_const_nn
            {
                (Some(p_ord), Some(p_val))
            } else if let Some(ps) = self.p_slot {
                let v = left_row.get(ps);
                if v.is_unbound() {
                    (None, None)
                } else {
                    let Some(ord) = env
                        .graph
                        .term_id_to_pred_ord(v.0)
                        .map_err(ExprError::from_storage)?
                    else {
                        continue;
                    };
                    (Some(ord), Some(v))
                }
            } else {
                (None, None)
            };

            let o_val = match &self.o_const {
                ConstOrVarSlot::Const(v) => Some(*v),
                ConstOrVarSlot::LangConst(_) => None,
                ConstOrVarSlot::Var(Some(os)) => {
                    let v = left_row.get(*os);
                    if v.is_unbound() {
                        None
                    } else {
                        Some(v)
                    }
                }
                ConstOrVarSlot::Var(None) => None,
            };
            let o_push_id = match o_val {
                Some(v) if !v.is_ephemeral() => {
                    if env.canon_key(v)? == CanonLangKey::Direct(v.0) {
                        Some(v.0)
                    } else {
                        None
                    }
                }
                _ => None,
            };

            // 按可用掩码派发到最高效的 4 类原生游标/点查
            match (s_push_id, p_ord_opt, o_push_id) {
                (Some(sid), Some(p_ord), Some(oid)) => {
                    if let Some(hit) = env.graph.contains_raw_ids(g_id, sid, p_ord, oid) {
                        env.check_graph_error()?;
                        if hit {
                            self.active_cursor = Some(InlRightCursor::SinglePoint {
                                pending: true,
                                g_val,
                                s_val: SlotVal(sid),
                                p_val: p_val_opt.unwrap_or(SLOT_UNBOUND),
                                o_val: SlotVal(oid),
                            });
                            return Ok(true);
                        } else {
                            continue;
                        }
                    }
                    env.check_graph_error()?;
                }
                (Some(sid), Some(p_ord), None) if s_val.is_some() => {
                    if let Some(cur) = env
                        .graph
                        .open_subject_pred_object_id_cursor(g_id, p_ord, sid)
                    {
                        self.active_cursor = Some(InlRightCursor::SubjectPredToObj {
                            g_val,
                            s_val: SlotVal(sid),
                            p_val: p_val_opt.unwrap_or(SLOT_UNBOUND),
                            cur,
                        });
                        return Ok(true);
                    }
                }
                (None, Some(p_ord), Some(oid)) => {
                    if let Some(cur) = env
                        .graph
                        .open_object_pred_subject_id_cursor(g_id, p_ord, oid)
                    {
                        self.active_cursor = Some(InlRightCursor::ObjectPredToSubj {
                            g_val,
                            p_val: p_val_opt.unwrap_or(SLOT_UNBOUND),
                            o_val: SlotVal(oid),
                            cur,
                        });
                        return Ok(true);
                    }
                }
                (Some(sid), None, None)
                    if !matches!(self.o_const, ConstOrVarSlot::LangConst(_)) =>
                {
                    if let Some(cur) = env.graph.open_subject_pred_object_pair_id_cursor(g_id, sid)
                    {
                        self.active_cursor = Some(InlRightCursor::SubjectToPredObj {
                            g_val,
                            s_val: SlotVal(sid),
                            cur,
                        });
                        return Ok(true);
                    }
                }
                _ => {}
            }

            let cur = env
                .graph
                .open_id_scan_cursor(g_id, s_push_id, p_ord_opt, o_push_id)
                .ok_or_else(|| ExprError::Storage("missing native open_id_scan_cursor".into()))?;
            self.active_cursor = Some(InlRightCursor::TripleScan {
                g_val,
                p_const_val: p_val_opt,
                cur,
            });
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn pull_matching_triple<G: Graph>(
        &mut self,
        cur_row: &mut SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<bool, ExprError> {
        let _inl_timer = InlTimer::new(self.analyze_target.clone());
        loop {
            if self.active_cursor.is_none() && !self.open_next_graph_cursor(cur_row, env)? {
                return Ok(false);
            }

            let next_triple: Option<(SlotVal, SlotVal, SlotVal, SlotVal)> =
                match self.active_cursor.as_mut().expect("active") {
                    InlRightCursor::SinglePoint {
                        pending,
                        g_val,
                        s_val,
                        p_val,
                        o_val,
                    } => {
                        if *pending {
                            *pending = false;
                            Some((*g_val, *s_val, *p_val, *o_val))
                        } else {
                            None
                        }
                    }
                    InlRightCursor::SubjectPredToObj {
                        g_val,
                        s_val,
                        p_val,
                        cur,
                    } => match cur.next() {
                        Some(Ok(oid)) => Some((*g_val, *s_val, *p_val, SlotVal(oid))),
                        Some(Err(e)) => return Err(ExprError::from_storage(e)),
                        None => None,
                    },
                    InlRightCursor::ObjectPredToSubj {
                        g_val,
                        p_val,
                        o_val,
                        cur,
                    } => match cur.next() {
                        Some(Ok(sid)) => Some((*g_val, SlotVal(sid), *p_val, *o_val)),
                        Some(Err(e)) => return Err(ExprError::from_storage(e)),
                        None => None,
                    },
                    InlRightCursor::SubjectToPredObj { g_val, s_val, cur } => match cur.next() {
                        Some(Ok((p_ord, oid))) => {
                            let p_val = if self.p_slot.is_some() {
                                resolve_cached_p_ord(env.graph, &mut self.last_p_ord_cache, p_ord)?
                            } else {
                                SLOT_UNBOUND
                            };
                            Some((*g_val, *s_val, p_val, SlotVal(oid)))
                        }
                        Some(Err(e)) => return Err(ExprError::from_storage(e)),
                        None => None,
                    },
                    InlRightCursor::TripleScan {
                        g_val,
                        p_const_val,
                        cur,
                    } => match cur.next() {
                        Some(Ok((sid, p_ord, oid))) => {
                            let p_val = if let Some(pv) = *p_const_val {
                                pv
                            } else if self.p_slot.is_some() {
                                resolve_cached_p_ord(env.graph, &mut self.last_p_ord_cache, p_ord)?
                            } else {
                                SLOT_UNBOUND
                            };
                            Some((*g_val, SlotVal(sid), p_val, SlotVal(oid)))
                        }
                        Some(Err(e)) => return Err(ExprError::from_storage(e)),
                        None => None,
                    },
                };

            let Some((g_val, s_val, p_val, o_val)) = next_triple else {
                self.active_cursor = None;
                env.check_graph_error()?;
                continue;
            };

            env.tick_checkpoint()?;
            if let ConstOrVarSlot::LangConst(expected_key) = &self.o_const {
                if env.canon_key(o_val)? != *expected_key {
                    continue;
                }
            }

            let gs = match self.graph_target {
                InlGraphTarget::MultiNamed(gs) => gs,
                _ => None,
            };
            let binds = [
                (gs, g_val),
                (self.s_slot, s_val),
                (self.p_slot, p_val),
                (self.o_slot, o_val),
            ];
            let mut ok = true;
            for (idx, &(slot_opt, val)) in binds.iter().enumerate() {
                let Some(slot) = slot_opt else {
                    continue;
                };
                let ex = cur_row.get(slot);
                if !ex.is_unbound() {
                    if !slot_same_id_or_canon(ex, val, env)? {
                        ok = false;
                        break;
                    }
                } else {
                    for &(prev_slot, prev_val) in &binds[..idx] {
                        if prev_slot == Some(slot) && !slot_same_id_or_canon(prev_val, val, env)? {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            self.undo_len = 0;
            for &(slot_opt, val) in &binds {
                if let Some(slot) = slot_opt {
                    if cur_row.get(slot).is_unbound() {
                        self.undo[self.undo_len as usize] = (slot, SLOT_UNBOUND);
                        self.undo_len += 1;
                        cur_row.set(slot, val);
                    }
                }
            }
            if let Some((col, id)) = &self.analyze_target {
                col.record_row(*id);
            }
            return Ok(true);
        }
    }
}

impl<G: Graph> InlChainStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.need_undo_leaf {
            self.need_undo_leaf = false;
            if let Some(last) = self.stages.last_mut() {
                last.restore_row(&mut self.cur_row);
            }
        }
        loop {
            if self.level == 0 {
                if !self.base.next_row(env, &mut self.cur_row)? {
                    return Ok(false);
                }
                if self.stages.is_empty() {
                    out.copy_from_row(&self.cur_row);
                    env.row_checkpoint()?;
                    return Ok(true);
                }
                self.stages[0].prepare_left_probes(&self.cur_row, env)?;
                self.level = 1;
                continue;
            }

            let idx = self.level - 1;
            if self.stages[idx].pull_matching_triple(&mut self.cur_row, env)? {
                if self.level == self.stages.len() {
                    out.copy_from_row(&self.cur_row);
                    self.need_undo_leaf = true;
                    env.row_checkpoint()?;
                    return Ok(true);
                }
                self.stages[self.level].prepare_left_probes(&self.cur_row, env)?;
                self.level += 1;
            } else {
                self.stages[idx].reset_probes(&mut self.cur_row);
                self.level -= 1;
                if self.level > 0 {
                    self.stages[self.level - 1].restore_row(&mut self.cur_row);
                }
            }
        }
    }
}

// ===========================================================================
// 5. WcojLeapfrogStream（整数 TermId + CanonLangKey 懒散 DFS triejoin）
// ===========================================================================

struct WcojAtomProj {
    cols: Vec<usize>,
    /// 按 `canon_keys` 字典序排列、去重后的 `(orig_vals, canon_keys)`
    rows: Vec<(Vec<SlotVal>, Vec<CanonLangKey>)>,
}

struct WcojLevel {
    vals: std::vec::IntoIter<(SlotVal, CanonLangKey)>,
}

pub(crate) struct WcojLeapfrogStream {
    var_slots: Vec<Option<usize>>,
    atoms: Vec<WcojAtomProj>,
    assn: Vec<SlotVal>,
    canon_assn: Vec<Option<CanonLangKey>>,
    stack: Vec<WcojLevel>,
    seen: HashSet<Vec<CanonLangKey>>,
    mem: MemoryScopeGuard,
    initialized: bool,
}

fn open_wcoj_leapfrog_stream<G: Graph>(
    atoms: &[TriplePattern],
    var_order: &[Variable],
    graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
) -> Result<RowStream<G>, ExprError> {
    let fallback = || -> RowStream<G> {
        RowStream::LegacyBridge(Box::new(LegacyBridgeStream::new(
            PhysicalOp::Leapfrog {
                atoms: atoms.to_vec(),
                var_order: var_order.to_vec(),
                graph: graph.clone(),
            },
            depth,
        )))
    };

    if var_order.is_empty()
        || !env.graph.supports_native_term_ids()
        || !matches!(env.state.effective_default(graph), ConcreteGraph::Single(_))
        || atoms.iter().any(|a| !pattern_is_simple_id_scan(a))
    {
        return Ok(fallback());
    }

    if env.graph.supports_native_seek_wcoj() {
        if let Some(seek_stream) =
            crate::exec::wcoj::try_open_seek_wcoj_stream(atoms, var_order, graph, env)?
        {
            return Ok(RowStream::SeekWcoj(Box::new(seek_stream)));
        }
    }

    let mut mem = MemoryScopeGuard::new();
    let track = mem.has_lease();
    let var_slots: Vec<Option<usize>> = var_order
        .iter()
        .map(|v| env.state.var_layout.slot_of(&v.0))
        .collect();
    let mut atom_projs: Vec<WcojAtomProj> = Vec::with_capacity(atoms.len());
    let mut scan_buf = SlotRow::new(env.state.var_layout.total_len());

    for atom in atoms {
        let mut s = open_id_scan_stream(atom, graph, env, depth)?;
        let cols: Vec<usize> = var_order
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                matches!(&atom.s, TermPat::Var(x) if *x == v.0)
                    || matches!(&atom.o, TermPat::Var(x) if *x == v.0)
            })
            .map(|(i, _)| i)
            .collect();
        let mut projected: Vec<(Vec<SlotVal>, Vec<CanonLangKey>)> = Vec::new();
        while s.next_row(env, &mut scan_buf)? {
            env.tick_checkpoint()?;
            let mut orig = Vec::with_capacity(cols.len());
            let mut canon = Vec::with_capacity(cols.len());
            for &c in &cols {
                let v = var_slots[c].map_or(SLOT_UNBOUND, |slot| scan_buf.get(slot));
                canon.push(env.canon_key(v)?);
                orig.push(v);
            }
            if track {
                mem.charge((cols.len() as u64) * 24 + 32)?;
            }
            projected.push((orig, canon));
        }
        projected.sort_by(|a, b| a.1.cmp(&b.1));
        projected.dedup_by(|a, b| a.1 == b.1);
        atom_projs.push(WcojAtomProj {
            cols,
            rows: projected,
        });
    }

    Ok(RowStream::WcojLeapfrog(Box::new(WcojLeapfrogStream {
        var_slots,
        atoms: atom_projs,
        assn: vec![SLOT_UNBOUND; var_order.len()],
        canon_assn: vec![None; var_order.len()],
        stack: Vec::with_capacity(var_order.len()),
        seen: HashSet::new(),
        mem,
        initialized: false,
    })))
}

impl WcojLeapfrogStream {
    fn intersect_at<G: Graph>(
        depth: usize,
        atoms: &[WcojAtomProj],
        canon_assn: &[Option<CanonLangKey>],
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<Vec<(SlotVal, CanonLangKey)>, ExprError> {
        let mut acc: Option<Vec<(SlotVal, CanonLangKey)>> = None;
        for atom in atoms {
            env.tick_checkpoint()?;
            let Some(pos) = atom.cols.iter().position(|&c| c == depth) else {
                continue;
            };
            let rows = &atom.rows;
            let cols = &atom.cols;
            let cmp_prefix = |row_keys: &[CanonLangKey]| -> std::cmp::Ordering {
                for ri in 0..pos {
                    let target = canon_assn[cols[ri]].expect("bound prefix var");
                    let ord = row_keys[ri].cmp(&target);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            };
            let lo = rows.partition_point(|r| cmp_prefix(&r.1) == std::cmp::Ordering::Less);
            let hi =
                lo + rows[lo..].partition_point(|r| cmp_prefix(&r.1) == std::cmp::Ordering::Equal);
            if lo == hi {
                return Ok(Vec::new());
            }
            let mut vals: Vec<(SlotVal, CanonLangKey)> = Vec::new();
            for (idx, (orig_row, key_row)) in rows[lo..hi].iter().enumerate() {
                if idx & 1023 == 0 {
                    env.tick_checkpoint()?;
                }
                let k = key_row[pos];
                if vals.last().is_none_or(|(_, lk)| *lk != k) {
                    vals.push((orig_row[pos], k));
                }
            }
            acc = Some(match acc {
                None => vals,
                Some(prev) => {
                    // 双指针/二分 leapfrog seek
                    let mut next = Vec::with_capacity(prev.len().min(vals.len()));
                    let (mut i, mut j) = (0usize, 0usize);
                    while i < prev.len() && j < vals.len() {
                        match prev[i].1.cmp(&vals[j].1) {
                            std::cmp::Ordering::Equal => {
                                next.push(prev[i]);
                                i += 1;
                                j += 1;
                            }
                            std::cmp::Ordering::Less => {
                                let tgt = vals[j].1;
                                i += prev[i..].partition_point(|x| x.1 < tgt);
                            }
                            std::cmp::Ordering::Greater => {
                                let tgt = prev[i].1;
                                j += vals[j..].partition_point(|x| x.1 < tgt);
                            }
                        }
                    }
                    next
                }
            });
            if acc.as_ref().is_some_and(Vec::is_empty) {
                return Ok(Vec::new());
            }
        }
        Ok(acc.unwrap_or_default())
    }

    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if !self.initialized {
            self.initialized = true;
            let root_vals = Self::intersect_at(0, &self.atoms, &self.canon_assn, env)?;
            self.stack.push(WcojLevel {
                vals: root_vals.into_iter(),
            });
        }

        let num_vars = self.var_slots.len();
        while let Some(top) = self.stack.last_mut() {
            env.tick_checkpoint()?;
            let Some((orig, key)) = top.vals.next() else {
                self.stack.pop();
                let d = self.stack.len();
                if d < num_vars {
                    self.assn[d] = SLOT_UNBOUND;
                    self.canon_assn[d] = None;
                }
                continue;
            };
            let d = self.stack.len() - 1;
            self.assn[d] = orig;
            self.canon_assn[d] = Some(key);
            if d + 1 == num_vars {
                let canon_tuple: Vec<CanonLangKey> = self
                    .canon_assn
                    .iter()
                    .map(|c| c.expect("assigned"))
                    .collect();
                if self.seen.insert(canon_tuple) {
                    if self.mem.has_lease() {
                        self.mem.charge((num_vars as u64) * 16 + 32)?;
                    }
                    out.clear();
                    for (idx, maybe_slot) in self.var_slots.iter().enumerate() {
                        if let Some(slot) = *maybe_slot {
                            out.set(slot, self.assn[idx]);
                        }
                    }
                    env.row_checkpoint()?;
                    return Ok(true);
                }
            } else {
                let next_vals = Self::intersect_at(d + 1, &self.atoms, &self.canon_assn, env)?;
                if !next_vals.is_empty() {
                    self.stack.push(WcojLevel {
                        vals: next_vals.into_iter(),
                    });
                }
            }
        }
        self.seen.clear();
        self.mem.adjust_to(0)?;
        Ok(false)
    }
}

// ===========================================================================
// 6. HashJoin / LeftJoin / Minus / Union / Filter / Extend / Project / Distinct
// ===========================================================================

struct BucketTable {
    rows: Vec<SlotRow>,
    full_buckets: HashMap<Vec<CanonLangKey>, Vec<usize>>,
    partial_indices: Vec<usize>,
    mem: MemoryScopeGuard,
}

impl BucketTable {
    fn empty() -> Self {
        Self {
            rows: Vec::new(),
            full_buckets: HashMap::new(),
            partial_indices: Vec::new(),
            mem: MemoryScopeGuard::new(),
        }
    }

    fn insert_row<G: Graph>(
        &mut self,
        row: &SlotRow,
        row_len: usize,
        common_slots: &[usize],
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(), ExprError> {
        let idx = self.rows.len();
        if self.mem.has_lease() {
            self.mem
                .charge(crate::exec::slot::slot_row_heap_bytes(row_len).saturating_add(64))?;
        }
        if common_slots.is_empty() {
            self.rows.push(row.clone());
            return Ok(());
        }
        let mut key = Vec::with_capacity(common_slots.len());
        let mut all_bound = true;
        for &slot in common_slots {
            let v = row.get(slot);
            if v.is_unbound() {
                all_bound = false;
                break;
            }
            key.push(env.canon_key(v)?);
        }
        self.rows.push(row.clone());
        if all_bound {
            self.full_buckets.entry(key).or_default().push(idx);
        } else {
            self.partial_indices.push(idx);
        }
        Ok(())
    }

    fn clear_and_release(&mut self) -> Result<(), ExprError> {
        self.rows.clear();
        self.full_buckets.clear();
        self.partial_indices.clear();
        self.mem.adjust_to(0)?;
        Ok(())
    }

    fn build<G: Graph>(
        stream: &mut RowStream<G>,
        common_slots: &[usize],
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<Self, ExprError> {
        let mut table = Self::empty();
        let row_len = env.state.var_layout.total_len();
        let mut buf = SlotRow::new(row_len);

        while stream.next_row(env, &mut buf)? {
            env.tick_checkpoint()?;
            table.insert_row(&buf, row_len, common_slots, env)?;
        }
        table.mem.flush_pending()?;
        Ok(table)
    }

    fn collect_candidates<G: Graph>(
        &self,
        probe: &SlotRow,
        common_slots: &[usize],
        env: &mut SlotEvalEnv<'_, G>,
        out_indices: &mut Vec<usize>,
    ) -> Result<(), ExprError> {
        out_indices.clear();
        if self.rows.is_empty() {
            return Ok(());
        }
        if common_slots.is_empty() {
            out_indices.extend(0..self.rows.len());
            return Ok(());
        }
        let mut key = Vec::with_capacity(common_slots.len());
        let mut all_bound = true;
        for &slot in common_slots {
            let v = probe.get(slot);
            if v.is_unbound() {
                all_bound = false;
                break;
            }
            key.push(env.canon_key(v)?);
        }
        if all_bound {
            if let Some(bucket) = self.full_buckets.get(&key) {
                out_indices.extend_from_slice(bucket);
            }
            out_indices.extend_from_slice(&self.partial_indices);
        } else {
            out_indices.extend(0..self.rows.len());
        }
        Ok(())
    }
}

#[inline]
fn slots_compatible<G: Graph>(
    a: &SlotRow,
    b: &SlotRow,
    common_slots: &[usize],
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    for &s in common_slots {
        let va = a.get(s);
        let vb = b.get(s);
        if !va.is_unbound() && !vb.is_unbound() && !slot_same_id_or_canon(va, vb, env)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[inline]
fn merge_slot_rows(dst: &mut SlotRow, left: &SlotRow, right: &SlotRow) {
    dst.copy_from_row(left);
    let len = dst.len().min(right.len());
    let d = dst.as_mut_slice();
    let r = right.as_slice();
    for i in 0..len {
        if d[i].is_unbound() && !r[i].is_unbound() {
            d[i] = r[i];
        }
    }
}

struct HashJoinStage {
    right_op: PhysicalOp,
    depth: usize,
    base_node_id: usize,
    common_slots: Vec<usize>,
}

struct HashJoinProbing<G: Graph> {
    left_table: Box<crate::exec::vec_join::FlatJoinTable>,
    right_stream: RowStream<G>,
    cur_right: SlotRow,
    candidates: Vec<usize>,
    cand_pos: usize,
    common_slots: Vec<usize>,
    pending_wave: VecDeque<SlotRow>,
    wave_mem: MemoryScopeGuard,
    wave_eof: bool,
}

enum HashJoinState<G: Graph> {
    BuildLeft,
    Probing(Box<HashJoinProbing<G>>),
    Done,
}

pub(crate) struct HashJoinStream<G: Graph> {
    base: Option<RowStream<G>>,
    stages: Vec<HashJoinStage>,
    state: HashJoinState<G>,
    limit_hint: Option<usize>,
}

impl<G: Graph> HashJoinStream<G> {
    pub(crate) fn apply_limit_hint(&mut self, hint: usize) {
        self.limit_hint = Some(match self.limit_hint {
            Some(old) => old.min(hint),
            None => hint,
        });
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        let limit_hint = self.limit_hint;
        loop {
            match &mut self.state {
                HashJoinState::BuildLeft => {
                    let Some(first_stage) = self.stages.first() else {
                        self.state = HashJoinState::Done;
                        return Ok(false);
                    };
                    let row_len = env.state.var_layout.total_len();
                    let mut ls = self.base.take().unwrap_or(RowStream::Exhausted);
                    let mut cur_table = crate::exec::vec_join::FlatJoinTable::empty(
                        first_stage.common_slots.clone(),
                    );
                    let mut lbuf = SlotRow::new(row_len);
                    while ls.next_row(env, &mut lbuf)? {
                        env.tick_checkpoint()?;
                        cur_table.insert_row(&lbuf, row_len, env)?;
                    }
                    cur_table.mem.flush_pending()?;
                    drop(ls);

                    let last_idx = self.stages.len() - 1;
                    for idx in 0..last_idx {
                        let stage = &self.stages[idx];
                        let next_common = &self.stages[idx + 1].common_slots;
                        if cur_table.is_empty() {
                            if op_may_raise_query_error(&stage.right_op) {
                                let mut rs = build_stream_inner_at(
                                    &stage.right_op,
                                    env,
                                    stage.depth,
                                    stage.base_node_id,
                                )?;
                                let mut dummy = SlotRow::new(row_len);
                                while rs.next_row(env, &mut dummy)? {}
                            }
                            cur_table.clear_and_release()?;
                            continue;
                        }
                        let mut rs = build_stream_inner_at(
                            &stage.right_op,
                            env,
                            stage.depth,
                            stage.base_node_id,
                        )?;
                        let mut next_table =
                            crate::exec::vec_join::FlatJoinTable::empty(next_common.clone());
                        let mut cur_right = SlotRow::new(row_len);
                        let mut merged = SlotRow::new(row_len);
                        let mut candidates = Vec::new();
                        if cur_table.can_parallel_probe()
                            && cur_table.core.rows.len() >= 128
                            && crate::exec::morsel::vectorized_enabled()
                            && env.state.analyze.is_none()
                        {
                            let max_b =
                                crate::exec::morsel::configured_parallel_workers().clamp(1, 8);
                            loop {
                                let mut r_rows = Vec::new();
                                let mut eof = false;
                                for _ in 0..(max_b * crate::exec::vec_batch::BATCH_CAP) {
                                    if !rs.next_row(env, &mut cur_right)? {
                                        eof = true;
                                        break;
                                    }
                                    env.tick_checkpoint()?;
                                    r_rows.push(cur_right.clone());
                                }
                                if r_rows.is_empty() {
                                    break;
                                }
                                let mut r_batches = Vec::new();
                                for ch in r_rows.chunks(crate::exec::vec_batch::BATCH_CAP) {
                                    let mut cb =
                                        crate::exec::vec_batch::ColumnBatch::with_row_len(row_len);
                                    cb.load_from_rows(ch);
                                    r_batches.push(cb);
                                }
                                let probed = crate::exec::vec_join::parallel_probe_batches(
                                    &cur_table.core,
                                    r_batches,
                                )?;
                                for wb in probed {
                                    for &(l_idx, phys) in &wb.matched_pairs {
                                        wb.right_batch.copy_row_into(phys, &mut cur_right);
                                        merge_slot_rows(
                                            &mut merged,
                                            &cur_table.core.rows[l_idx],
                                            &cur_right,
                                        );
                                        env.row_checkpoint()?;
                                        next_table.insert_row(&merged, row_len, env)?;
                                    }
                                    for phys in wb.fallback_phys {
                                        wb.right_batch.copy_row_into(phys, &mut cur_right);
                                        cur_table.collect_candidates(
                                            &cur_right,
                                            env,
                                            &mut candidates,
                                        )?;
                                        for &l_idx in &candidates {
                                            let lrow = &cur_table.core.rows[l_idx];
                                            if slots_compatible(
                                                lrow,
                                                &cur_right,
                                                &stage.common_slots,
                                                env,
                                            )? {
                                                merge_slot_rows(&mut merged, lrow, &cur_right);
                                                env.row_checkpoint()?;
                                                next_table.insert_row(&merged, row_len, env)?;
                                            }
                                        }
                                    }
                                }
                                if eof {
                                    break;
                                }
                            }
                        } else {
                            while rs.next_row(env, &mut cur_right)? {
                                cur_table.collect_candidates(&cur_right, env, &mut candidates)?;
                                for &l_idx in &candidates {
                                    let lrow = &cur_table.core.rows[l_idx];
                                    if slots_compatible(lrow, &cur_right, &stage.common_slots, env)?
                                    {
                                        merge_slot_rows(&mut merged, lrow, &cur_right);
                                        env.row_checkpoint()?;
                                        next_table.insert_row(&merged, row_len, env)?;
                                    }
                                }
                            }
                        }
                        drop(rs);
                        cur_table.clear_and_release()?;
                        next_table.mem.flush_pending()?;
                        cur_table = next_table;
                    }

                    let last_stage = &self.stages[last_idx];
                    if cur_table.is_empty() {
                        if op_may_raise_query_error(&last_stage.right_op) {
                            let mut rs = build_stream_inner_at(
                                &last_stage.right_op,
                                env,
                                last_stage.depth,
                                last_stage.base_node_id,
                            )?;
                            let mut dummy = SlotRow::new(row_len);
                            while rs.next_row(env, &mut dummy)? {}
                        }
                        cur_table.clear_and_release()?;
                        self.state = HashJoinState::Done;
                        return Ok(false);
                    }
                    let rs = build_stream_inner_at(
                        &last_stage.right_op,
                        env,
                        last_stage.depth,
                        last_stage.base_node_id,
                    )?;
                    self.state = HashJoinState::Probing(Box::new(HashJoinProbing {
                        left_table: Box::new(cur_table),
                        right_stream: rs,
                        cur_right: SlotRow::new(row_len),
                        candidates: Vec::new(),
                        cand_pos: 0,
                        common_slots: last_stage.common_slots.clone(),
                        pending_wave: VecDeque::new(),
                        wave_mem: MemoryScopeGuard::new(),
                        wave_eof: false,
                    }));
                }
                HashJoinState::Probing(p) => {
                    let HashJoinProbing {
                        left_table,
                        right_stream,
                        cur_right,
                        candidates,
                        cand_pos,
                        common_slots,
                        pending_wave,
                        wave_mem,
                        wave_eof,
                    } = &mut **p;
                    if let Some(ready) = pending_wave.pop_front() {
                        if pending_wave.is_empty() {
                            wave_mem.adjust_to(0)?;
                        } else if pending_wave.len() & 127 == 0 && wave_mem.has_lease() {
                            wave_mem.adjust_to(
                                (pending_wave.len() as u64).saturating_mul(
                                    crate::exec::slot::slot_row_heap_bytes(cur_right.len())
                                        .saturating_add(16),
                                ),
                            )?;
                        }
                        out.copy_from_row(&ready);
                        env.row_checkpoint()?;
                        return Ok(true);
                    }
                    while *cand_pos < candidates.len() {
                        let idx = candidates[*cand_pos];
                        *cand_pos += 1;
                        let lrow = &left_table.core.rows[idx];
                        if slots_compatible(lrow, cur_right, common_slots, env)? {
                            merge_slot_rows(out, lrow, cur_right);
                            env.row_checkpoint()?;
                            return Ok(true);
                        }
                    }
                    candidates.clear();
                    *cand_pos = 0;

                    if left_table.can_parallel_probe()
                        && left_table.core.rows.len() >= 128
                        && crate::exec::morsel::vectorized_enabled()
                        && env.state.analyze.is_none()
                        && limit_hint.is_none_or(|l| l >= crate::exec::vec_batch::BATCH_CAP)
                    {
                        if *wave_eof {
                            wave_mem.adjust_to(0)?;
                            left_table.clear_and_release()?;
                            self.state = HashJoinState::Done;
                            return Ok(false);
                        }
                        let row_len = cur_right.len();
                        let max_b = if crate::exec::guard::current_memory_headroom()
                            .is_some_and(|h| h < 16 * 1024 * 1024)
                        {
                            1
                        } else {
                            crate::exec::morsel::configured_parallel_workers().clamp(1, 8)
                        };
                        let mut batches = Vec::new();
                        for _ in 0..max_b {
                            let mut r_rows = Vec::new();
                            for _ in 0..crate::exec::vec_batch::BATCH_CAP {
                                if !right_stream.next_row(env, cur_right)? {
                                    *wave_eof = true;
                                    break;
                                }
                                env.tick_checkpoint()?;
                                r_rows.push(cur_right.clone());
                            }
                            if !r_rows.is_empty() {
                                let mut cb =
                                    crate::exec::vec_batch::ColumnBatch::with_row_len(row_len);
                                cb.load_from_rows(&r_rows);
                                batches.push(cb);
                            }
                            if *wave_eof {
                                break;
                            }
                        }
                        if batches.is_empty() {
                            wave_mem.adjust_to(0)?;
                            left_table.clear_and_release()?;
                            self.state = HashJoinState::Done;
                            return Ok(false);
                        }
                        let probed = crate::exec::vec_join::parallel_probe_batches(
                            &left_table.core,
                            batches,
                        )?;
                        let mut merged = SlotRow::new(row_len);
                        let track_w = wave_mem.has_lease();
                        let per_row_b = crate::exec::slot::slot_row_heap_bytes(cur_right.len())
                            .saturating_add(16);
                        for wb in probed {
                            for &(l_idx, phys) in &wb.matched_pairs {
                                if (pending_wave.len() & 255) == 0 {
                                    env.tick_checkpoint()?;
                                }
                                wb.right_batch.copy_row_into(phys, cur_right);
                                merge_slot_rows(
                                    &mut merged,
                                    &left_table.core.rows[l_idx],
                                    cur_right,
                                );
                                if track_w {
                                    wave_mem.charge(per_row_b)?;
                                }
                                pending_wave.push_back(merged.clone());
                            }
                            for phys in wb.fallback_phys {
                                wb.right_batch.copy_row_into(phys, cur_right);
                                left_table.collect_candidates(cur_right, env, candidates)?;
                                for &l_idx in candidates.iter() {
                                    if (pending_wave.len() & 255) == 0 {
                                        env.tick_checkpoint()?;
                                    }
                                    let lrow = &left_table.core.rows[l_idx];
                                    if slots_compatible(lrow, cur_right, common_slots, env)? {
                                        merge_slot_rows(&mut merged, lrow, cur_right);
                                        if track_w {
                                            wave_mem.charge(per_row_b)?;
                                        }
                                        pending_wave.push_back(merged.clone());
                                    }
                                }
                                candidates.clear();
                            }
                        }
                        wave_mem.flush_pending()?;
                        if let Some(ready) = pending_wave.pop_front() {
                            if pending_wave.is_empty() {
                                wave_mem.adjust_to(0)?;
                            }
                            out.copy_from_row(&ready);
                            env.row_checkpoint()?;
                            return Ok(true);
                        }
                        continue;
                    }

                    if !right_stream.next_row(env, cur_right)? {
                        wave_mem.adjust_to(0)?;
                        left_table.clear_and_release()?;
                        self.state = HashJoinState::Done;
                        return Ok(false);
                    }
                    left_table.collect_candidates(cur_right, env, candidates)?;
                }
                HashJoinState::Done => return Ok(false),
            }
        }
    }
}

struct LeftJoinStage {
    right_op: PhysicalOp,
    depth: usize,
    base_node_id: usize,
    expr: Option<Expr>,
    graph: GraphName,
    common_slots: Vec<usize>,
    inl_probe: Option<Box<InlStage>>,
    right_table: Option<BucketTable>,
    cur_left: Option<SlotRow>,
    candidates: Vec<usize>,
    cand_pos: usize,
    matched_any: bool,
}

impl LeftJoinStage {
    fn enter_left_row<G: Graph>(
        &mut self,
        row: SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(), ExprError> {
        if let Some(inl) = self.inl_probe.as_mut() {
            inl.prepare_left_probes(&row, env)?;
            self.cur_left = Some(row);
            self.candidates.clear();
            self.cand_pos = 0;
            self.matched_any = false;
            return Ok(());
        }
        if self.right_table.is_none() {
            let mut rs = with_active_limit_hint(env, None, |env| {
                build_stream_inner_at(&self.right_op, env, self.depth, self.base_node_id)
            })?;
            self.right_table = Some(BucketTable::build(&mut rs, &self.common_slots, env)?);
        }
        let rt = self.right_table.as_ref().expect("rt initialized");
        rt.collect_candidates(&row, &self.common_slots, env, &mut self.candidates)?;
        self.cur_left = Some(row);
        self.cand_pos = 0;
        self.matched_any = false;
        Ok(())
    }
}

fn drain_for_static_errors<G: Graph>(
    op: &PhysicalOp,
    depth: usize,
    env: &mut SlotEvalEnv<'_, G>,
    base_node_id: usize,
) -> Result<(), ExprError> {
    if !op_may_raise_query_error(op) {
        return Ok(());
    }
    let mut rs = build_stream_inner_at(op, env, depth, base_node_id)?;
    let mut tmp = SlotRow::new(env.state.var_layout.total_len());
    while rs.next_row(env, &mut tmp)? {
        env.tick_checkpoint()?;
    }
    Ok(())
}

pub(crate) struct LeftJoinStream<G: Graph> {
    base: RowStream<G>,
    stages: Vec<LeftJoinStage>,
    level: usize,
    any_left_seen: bool,
    done: bool,
}

impl<G: Graph> LeftJoinStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.done || self.stages.is_empty() {
            self.done = true;
            return Ok(false);
        }
        let row_len = env.state.var_layout.total_len();
        let mut merged = SlotRow::new(row_len);
        loop {
            if self.level == 0 {
                let mut next_l = SlotRow::new(row_len);
                if !self.base.next_row(env, &mut next_l)? {
                    self.done = true;
                    for st in &mut self.stages {
                        if let Some(inl) = &mut st.inl_probe {
                            inl.active_cursor = None;
                            inl.pending_graphs.clear();
                            inl.graph_pos = 0;
                        }
                        if let Some(rt) = &mut st.right_table {
                            rt.clear_and_release()?;
                        }
                    }
                    if !self.any_left_seen {
                        for st in &self.stages {
                            drain_for_static_errors(&st.right_op, st.depth, env, st.base_node_id)?;
                        }
                    }
                    return Ok(false);
                }
                self.any_left_seen = true;
                self.stages[0].enter_left_row(next_l, env)?;
                self.level = 1;
                continue;
            }

            let idx = self.level - 1;
            let row: SlotRow = {
                let stage = &mut self.stages[idx];
                let Some(lrow) = stage.cur_left.as_ref() else {
                    self.level -= 1;
                    continue;
                };
                let mut matched = false;
                if let Some(inl) = stage.inl_probe.as_mut() {
                    loop {
                        merged.copy_from_row(lrow);
                        if !inl.pull_matching_triple(&mut merged, env)? {
                            break;
                        }
                        if let Some(f) = &stage.expr {
                            if !eval_slot_filter(f, &merged, &stage.graph, env)? {
                                continue;
                            }
                        }
                        stage.matched_any = true;
                        matched = true;
                        break;
                    }
                    if !matched {
                        inl.active_cursor = None;
                        inl.pending_graphs.clear();
                        inl.graph_pos = 0;
                    }
                } else {
                    let rt = stage.right_table.as_ref().expect("rt initialized");
                    while stage.cand_pos < stage.candidates.len() {
                        let r_idx = stage.candidates[stage.cand_pos];
                        stage.cand_pos += 1;
                        let rrow = &rt.rows[r_idx];
                        if !slots_compatible(lrow, rrow, &stage.common_slots, env)? {
                            continue;
                        }
                        merge_slot_rows(&mut merged, lrow, rrow);
                        if let Some(f) = &stage.expr {
                            if !eval_slot_filter(f, &merged, &stage.graph, env)? {
                                continue;
                            }
                        }
                        stage.matched_any = true;
                        matched = true;
                        break;
                    }
                }
                if matched {
                    merged.clone()
                } else {
                    let taken = stage.cur_left.take().expect("cur_left");
                    stage.candidates.clear();
                    stage.cand_pos = 0;
                    if !stage.matched_any {
                        taken
                    } else {
                        self.level -= 1;
                        continue;
                    }
                }
            };

            if self.level == self.stages.len() {
                out.copy_from_row(&row);
                env.row_checkpoint()?;
                return Ok(true);
            }
            self.stages[self.level].enter_left_row(row, env)?;
            self.level += 1;
        }
    }
}

enum MinusState {
    Init,
    Passthrough,
    Filtering {
        right_entries: Vec<Vec<(usize, CanonLangKey)>>,
        pivot_slot: Option<usize>,
        pivot_buckets: HashMap<CanonLangKey, Vec<usize>>,
        mem: MemoryScopeGuard,
    },
}

struct MinusStage {
    right_op: PhysicalOp,
    depth: usize,
    base_node_id: usize,
    excluded_gv_slot: Option<usize>,
    left_vars: Vec<usize>,
    state: MinusState,
}

impl MinusStage {
    fn ensure_init<G: Graph>(&mut self, env: &mut SlotEvalEnv<'_, G>) -> Result<(), ExprError> {
        if !matches!(self.state, MinusState::Init) {
            return Ok(());
        }
        let mut rs = with_active_limit_hint(env, None, |env| {
            build_stream_inner_at(&self.right_op, env, self.depth, self.base_node_id)
        })?;
        let mut r_buf = SlotRow::new(env.state.var_layout.total_len());
        let mut entries: Vec<Vec<(usize, CanonLangKey)>> = Vec::new();
        let mut mem = MemoryScopeGuard::new();
        let track = mem.has_lease();
        while rs.next_row(env, &mut r_buf)? {
            env.tick_checkpoint()?;
            let mut pairs = Vec::new();
            for (slot, val) in r_buf.as_slice().iter().copied().enumerate() {
                if Some(slot) == self.excluded_gv_slot || val.is_unbound() {
                    continue;
                }
                pairs.push((slot, env.canon_key(val)?));
            }
            if track {
                mem.charge((pairs.len() as u64) * 24 + 32)?;
            }
            entries.push(pairs);
        }
        if entries.is_empty() {
            self.state = MinusState::Passthrough;
        } else {
            let mut pivot_slot = None;
            for &ls in &self.left_vars {
                if Some(ls) == self.excluded_gv_slot {
                    continue;
                }
                if entries.iter().all(|e| e.iter().any(|(s, _)| *s == ls)) {
                    pivot_slot = Some(ls);
                    break;
                }
            }
            let mut pivot_buckets: HashMap<CanonLangKey, Vec<usize>> = HashMap::new();
            if let Some(ps) = pivot_slot {
                for (idx, pairs) in entries.iter().enumerate() {
                    if let Some((_, k)) = pairs.iter().find(|(s, _)| *s == ps) {
                        pivot_buckets.entry(*k).or_default().push(idx);
                    }
                }
            }
            self.state = MinusState::Filtering {
                right_entries: entries,
                pivot_slot,
                pivot_buckets,
                mem,
            };
        }
        Ok(())
    }

    fn matches_row<G: Graph>(
        &self,
        row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<bool, ExprError> {
        let MinusState::Filtering {
            right_entries,
            pivot_slot,
            pivot_buckets,
            mem: _,
        } = &self.state
        else {
            return Ok(false);
        };
        let check_entry = |pairs: &[(usize, CanonLangKey)],
                           env: &mut SlotEvalEnv<'_, G>|
         -> Result<bool, ExprError> {
            let mut shared = false;
            for (slot, rkey) in pairs {
                let lval = row.get(*slot);
                if !lval.is_unbound() {
                    shared = true;
                    if env.canon_key(lval)? != *rkey {
                        return Ok(false);
                    }
                }
            }
            Ok(shared)
        };
        if let Some(ps) = pivot_slot {
            let lval = row.get(*ps);
            if !lval.is_unbound() {
                let lkey = env.canon_key(lval)?;
                if let Some(cands) = pivot_buckets.get(&lkey) {
                    for &idx in cands {
                        if check_entry(&right_entries[idx], env)? {
                            return Ok(true);
                        }
                    }
                }
                return Ok(false);
            }
        }
        for pairs in right_entries {
            if check_entry(pairs, env)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) struct MinusStream<G: Graph> {
    left: RowStream<G>,
    stages: Vec<MinusStage>,
}

impl<G: Graph> MinusStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        'outer: while self.left.next_row(env, out)? {
            for stage in &mut self.stages {
                stage.ensure_init(env)?;
                if stage.matches_row(out, env)? {
                    continue 'outer;
                }
            }
            return Ok(true);
        }
        for stage in &mut self.stages {
            if matches!(stage.state, MinusState::Init) {
                drain_for_static_errors(&stage.right_op, stage.depth, env, stage.base_node_id)?;
                stage.state = MinusState::Passthrough;
            } else if let MinusState::Filtering { mut mem, .. } =
                std::mem::replace(&mut stage.state, MinusState::Passthrough)
            {
                mem.adjust_to(0)?;
            }
        }
        Ok(false)
    }
}

pub(crate) struct UnionStream<G: Graph> {
    active: Option<RowStream<G>>,
    pending_branches: VecDeque<(PhysicalOp, usize, usize)>,
    limit_hint: Option<usize>,
}

impl<G: Graph> UnionStream<G> {
    pub(crate) fn apply_limit_hint(&mut self, hint: usize) {
        self.limit_hint = Some(match self.limit_hint {
            Some(old) => old.min(hint),
            None => hint,
        });
        if let Some(active) = self.active.as_mut() {
            active.apply_limit_hint(hint);
        }
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        loop {
            if let Some(s) = self.active.as_mut() {
                if s.next_row(env, out)? {
                    return Ok(true);
                }
                self.active = None;
            }
            let Some((op, depth, base_node_id)) = self.pending_branches.pop_front() else {
                return Ok(false);
            };
            let mut s = with_active_limit_hint(env, self.limit_hint, |env| {
                build_stream_inner_at(&op, env, depth, base_node_id)
            })?;
            if let Some(lim) = self.limit_hint {
                s.apply_limit_hint(lim);
            }
            self.active = Some(s);
        }
    }
}

enum TransformStep {
    Filter {
        expr: Expr,
        graph: GraphName,
        fast: Option<Arc<crate::exec::vec_filter::VecPredicate>>,
    },
    Extend {
        var_slot: Option<usize>,
        expr: Expr,
        graph: GraphName,
    },
}

fn push_transform_step<G: Graph>(mut stream: RowStream<G>, step: TransformStep) -> RowStream<G> {
    match &mut stream {
        RowStream::TransformChain(chain) => {
            chain.steps.push(step);
            stream
        }
        _ => RowStream::TransformChain(Box::new(TransformChainStream {
            input: stream,
            steps: vec![step],
        })),
    }
}

pub(crate) struct TransformChainStream<G: Graph> {
    input: RowStream<G>,
    steps: Vec<TransformStep>,
}

impl<G: Graph> TransformChainStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        'outer: while self.input.next_row(env, out)? {
            for step in &self.steps {
                match step {
                    TransformStep::Filter { expr, graph, fast } => {
                        if let Some(pred) = fast {
                            env.tick_checkpoint()?;
                            if let Some(keep) = pred.eval_single_row(out) {
                                if !keep {
                                    continue 'outer;
                                }
                                continue;
                            }
                        }
                        if !eval_slot_filter(expr, out, graph, env)? {
                            continue 'outer;
                        }
                    }
                    TransformStep::Extend {
                        var_slot,
                        expr,
                        graph,
                    } => {
                        env.tick_checkpoint()?;
                        match eval_slot_expr(expr, out, graph, env) {
                            Ok(val) => {
                                if let Some(vs) = *var_slot {
                                    out.set(vs, val);
                                }
                            }
                            Err(e) if e.is_static() => return Err(e),
                            Err(_) => {}
                        }
                    }
                }
            }
            return Ok(true);
        }
        Ok(false)
    }
}

pub(crate) struct ProjectStream<G: Graph> {
    input: RowStream<G>,
    drop_slots: Vec<usize>,
}

impl<G: Graph> ProjectStream<G> {
    fn configure_predecode(&mut self, proj_slots: &[Option<usize>]) {
        if proj_slots
            .iter()
            .flatten()
            .any(|p| self.drop_slots.contains(p))
        {
            let masked: Vec<Option<usize>> = proj_slots
                .iter()
                .map(|opt| opt.filter(|p| !self.drop_slots.contains(p)))
                .collect();
            self.input.configure_predecode(&masked);
        } else {
            self.input.configure_predecode(proj_slots);
        }
    }

    fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        buf: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        if proj_slots
            .iter()
            .flatten()
            .any(|p| self.drop_slots.contains(p))
        {
            let masked: Vec<Option<usize>> = proj_slots
                .iter()
                .map(|opt| opt.filter(|p| !self.drop_slots.contains(p)))
                .collect();
            return self.input.next_predecoded_row(env, &masked, buf);
        }
        self.input.next_predecoded_row(env, proj_slots, buf)
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if !self.input.next_row(env, out)? {
            return Ok(false);
        }
        for &slot in &self.drop_slots {
            out.set(slot, SLOT_UNBOUND);
        }
        Ok(true)
    }
}

pub(crate) struct DistinctStream<G: Graph> {
    input: RowStream<G>,
    active_slots: Vec<usize>,
    seen: HashSet<Vec<CanonLangKey>>,
    mem: MemoryScopeGuard,
}

impl<G: Graph> DistinctStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        let track = self.mem.has_lease();
        while self.input.next_row(env, out)? {
            env.tick_checkpoint()?;
            let mut key = Vec::with_capacity(self.active_slots.len());
            for &slot in &self.active_slots {
                key.push(env.canon_key(out.get(slot))?);
            }
            if self.seen.insert(key) {
                if track {
                    self.mem
                        .charge((self.active_slots.len() as u64) * 16 + 48)?;
                }
                return Ok(true);
            }
        }
        self.seen.clear();
        self.mem.adjust_to(0)?;
        Ok(false)
    }
}

// ===========================================================================
// 7. OrderByStream & SliceStream / TopKStream（严格限 Slice -> [Reduced] -> [Project] -> OrderBy）
// ===========================================================================

pub(crate) struct OrderByStream<G: Graph> {
    input: RowStream<G>,
    conditions: Vec<(Expr, bool)>,
    sorted: Vec<SlotRow>,
    pos: usize,
    computed: bool,
    mem: MemoryScopeGuard,
    batch_cap: usize,
    decoded_buf: Vec<Vec<Option<Term>>>,
    decoded_pos: usize,
}

fn open_order_by_stream<G: Graph>(
    input: &PhysicalOp,
    conditions: &[(Expr, bool)],
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    let child = with_active_limit_hint(env, None, |env| {
        if env.state.analyze.is_none() {
            if let Some(stream) = try_open_orderby_inline_stream(input, conditions, env)? {
                return Ok(Some(stream));
            }
        }
        Ok(None)
    })?;
    if let Some(stream) = child {
        return Ok(stream);
    }
    let child = with_active_limit_hint(env, None, |env| {
        build_stream_inner_at(input, env, depth, node_id + 1)
    })?;
    Ok(RowStream::OrderBy(Box::new(OrderByStream {
        input: child,
        conditions: conditions.to_vec(),
        sorted: Vec::new(),
        pos: 0,
        computed: false,
        mem: MemoryScopeGuard::new(),
        batch_cap: 512,
        decoded_buf: Vec::new(),
        decoded_pos: 0,
    })))
}

impl<G: Graph> OrderByStream<G> {
    fn ensure_sorted(&mut self, env: &mut SlotEvalEnv<'_, G>) -> Result<(), ExprError> {
        if self.computed {
            return Ok(());
        }
        self.computed = true;
        let row_len = env.state.var_layout.total_len();
        let mut buf = SlotRow::new(row_len);
        let track = self.mem.has_lease();
        let mut raw_rows = Vec::new();
        while self.input.next_row(env, &mut buf)? {
            env.tick_checkpoint()?;
            if track {
                self.mem.charge((row_len as u64) * 8 + 16)?;
            }
            raw_rows.push(buf.clone());
        }
        self.input = RowStream::Exhausted;
        self.mem.flush_pending()?;
        self.sorted =
            crate::exec::vec_sort::sort_rows_vec(raw_rows, &self.conditions, env, &mut self.mem)?;
        Ok(())
    }

    fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        out: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        self.ensure_sorted(env)?;
        if self.decoded_pos < self.decoded_buf.len() {
            out.clear();
            out.extend(self.decoded_buf[self.decoded_pos].iter().cloned());
            self.decoded_pos += 1;
            return Ok(Some(true));
        }
        self.decoded_buf.clear();
        self.decoded_pos = 0;
        if self.sorted.is_empty() {
            self.mem.adjust_to(0)?;
            return Ok(Some(false));
        }
        let cap = self.batch_cap.clamp(1, 512).min(self.sorted.len());
        let mut popped = Vec::with_capacity(cap);
        for _ in 0..cap {
            if let Some(row) = self.sorted.pop() {
                popped.push(row);
            }
        }
        let row_len = env.state.var_layout.total_len() as u64;
        self.mem
            .adjust_to((self.sorted.len() as u64) * (row_len * 8 + 16))?;
        crate::exec::batch_decode::decode_slot_rows_batch(
            &popped,
            proj_slots,
            env,
            &mut self.decoded_buf,
        )?;
        if self.decoded_buf.is_empty() {
            return Ok(Some(false));
        }
        out.clear();
        out.extend(self.decoded_buf[0].iter().cloned());
        self.decoded_pos = 1;
        Ok(Some(true))
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        self.ensure_sorted(env)?;
        let _ = self.pos;
        let Some(row) = self.sorted.pop() else {
            self.mem.adjust_to(0)?;
            return Ok(false);
        };
        out.copy_from_row(&row);
        if self.sorted.len() & 127 == 0 {
            let row_len = out.len() as u64;
            self.mem
                .adjust_to((self.sorted.len() as u64) * (row_len * 8 + 16))?;
        }
        Ok(true)
    }
}

#[inline]
pub(crate) fn estimate_order_key_bytes_pub(k: &SlotOrderKey) -> u64 {
    estimate_order_key_bytes(k)
}

#[inline]
fn estimate_order_key_bytes(k: &SlotOrderKey) -> u64 {
    match k {
        SlotOrderKey::Unbound | SlotOrderKey::Inline(_) => 8,
        SlotOrderKey::Decoded(t) => estimate_term_bytes(t) + 16,
    }
}

pub(crate) struct SliceStream<G: Graph> {
    input: RowStream<G>,
    start: usize,
    length: Option<usize>,
    seen: usize,
    emitted: usize,
    batch: Option<crate::exec::batch_decode::AdaptiveSelectBatch>,
}

impl<G: Graph> SliceStream<G> {
    fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        buf: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        if self.length.is_some_and(|l| self.emitted >= l) {
            return Ok(Some(false));
        }
        if self.seen < self.start {
            let mut skip_buf = SlotRow::new(env.state.var_layout.total_len());
            while self.seen < self.start {
                if !self.input.next_row(env, &mut skip_buf)? {
                    return Ok(Some(false));
                }
                self.seen += 1;
            }
        }
        let rem = self.length.map(|l| l.saturating_sub(self.emitted));
        if self.input.supports_predecode() {
            self.input
                .set_predecode_batch_cap(rem.unwrap_or(512).clamp(1, 512));
            if let Some(has_row) = self.input.next_predecoded_row(env, proj_slots, buf)? {
                if has_row {
                    self.seen += 1;
                    self.emitted += 1;
                }
                return Ok(Some(has_row));
            }
            let mut row_buf = SlotRow::new(env.state.var_layout.total_len());
            if !self.input.next_row(env, &mut row_buf)? {
                return Ok(Some(false));
            }
            self.seen += 1;
            self.emitted += 1;
            let mut one_out = Vec::with_capacity(1);
            crate::exec::batch_decode::decode_slot_rows_batch(
                std::slice::from_ref(&row_buf),
                proj_slots,
                env,
                &mut one_out,
            )?;
            buf.clear();
            if let Some(row) = one_out.into_iter().next() {
                *buf = row;
            }
            return Ok(Some(true));
        }
        let batch = self.batch.get_or_insert_with(|| {
            crate::exec::batch_decode::AdaptiveSelectBatch::new(env.state.var_layout.total_len())
        });
        let has_row = batch.next_decoded_row_from(
            |e, row| self.input.next_row(e, row),
            proj_slots,
            rem,
            env,
            buf,
        )?;
        if has_row {
            self.seen += 1;
            self.emitted += 1;
        }
        Ok(Some(has_row))
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.length.is_some_and(|l| self.emitted >= l) {
            return Ok(false);
        }
        while self.seen < self.start {
            if !self.input.next_row(env, out)? {
                return Ok(false);
            }
            self.seen += 1;
        }
        if !self.input.next_row(env, out)? {
            return Ok(false);
        }
        self.seen += 1;
        self.emitted += 1;
        Ok(true)
    }
}

#[derive(Clone)]
struct HeapItem {
    keys: Vec<SlotOrderKey>,
    seq: u64,
    row: SlotRow,
    dirs: Arc<[bool]>,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap 弹出“最大值”；把排序较靠后（含 seq 较大者）视作 Greater 以便淘汰
        cmp_slot_order_rows(&self.keys, &other.keys, &self.dirs)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

pub(crate) struct TopKStream<G: Graph> {
    input: RowStream<G>,
    conditions: Vec<(Expr, bool)>,
    drop_slots: Option<Vec<usize>>,
    start: usize,
    limit: usize,
    results: Vec<SlotRow>,
    pos: usize,
    computed: bool,
    mem: MemoryScopeGuard,
    batch_cap: usize,
    decoded_buf: Vec<Vec<Option<Term>>>,
    decoded_pos: usize,
}

impl<G: Graph> TopKStream<G> {
    fn ensure_computed(&mut self, env: &mut SlotEvalEnv<'_, G>) -> Result<(), ExprError> {
        if !self.computed {
            self.computed = true;
            let k = self.start.saturating_add(self.limit);
            if self.limit == 0 || k == 0 {
                return Ok(());
            }
            let dirs: Arc<[bool]> = self
                .conditions
                .iter()
                .map(|(_, a)| *a)
                .collect::<Vec<_>>()
                .into();
            let row_len = env.state.var_layout.total_len();
            let mut buf = SlotRow::new(row_len);
            let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(k.min(1024));
            let track = self.mem.has_lease();
            let mut heap_bytes: u64 = 0;
            let mut freed_since_adjust: u64 = 0;
            let mut seq = 0u64;
            while self.input.next_row(env, &mut buf)? {
                env.tick_checkpoint()?;
                let mut keys = Vec::with_capacity(self.conditions.len());
                for (expr, _) in &self.conditions {
                    keys.push(eval_slot_order_key(expr, &buf, &GraphName::Default, env)?);
                }
                let item = HeapItem {
                    keys,
                    seq,
                    row: buf.clone(),
                    dirs: Arc::clone(&dirs),
                };
                seq += 1;
                if heap.len() < k {
                    if track {
                        let kb: u64 = item.keys.iter().map(estimate_order_key_bytes).sum();
                        let delta = (row_len as u64) * 8 + kb + 64;
                        self.mem.charge(delta)?;
                        heap_bytes = heap_bytes.saturating_add(delta);
                    }
                    heap.push(item);
                } else if let Some(worst) = heap.peek() {
                    if item < *worst {
                        if track {
                            let old_kb: u64 = worst.keys.iter().map(estimate_order_key_bytes).sum();
                            let new_kb: u64 = item.keys.iter().map(estimate_order_key_bytes).sum();
                            if new_kb > old_kb {
                                let delta = new_kb - old_kb;
                                self.mem.charge(delta)?;
                                heap_bytes = heap_bytes.saturating_add(delta);
                            } else if old_kb > new_kb {
                                let freed = old_kb - new_kb;
                                heap_bytes = heap_bytes.saturating_sub(freed);
                                freed_since_adjust = freed_since_adjust.saturating_add(freed);
                                if freed_since_adjust >= 32 * 1024 {
                                    self.mem.adjust_to(heap_bytes)?;
                                    freed_since_adjust = 0;
                                }
                            }
                        }
                        heap.pop();
                        heap.push(item);
                    }
                }
            }
            self.input = RowStream::Exhausted;
            self.mem.flush_pending()?;
            let sorted = heap.into_sorted_vec();
            self.results = sorted
                .into_iter()
                .skip(self.start)
                .take(self.limit)
                .map(|mut item| {
                    if let Some(ds) = &self.drop_slots {
                        for &s in ds {
                            item.row.set(s, SLOT_UNBOUND);
                        }
                    }
                    item.row
                })
                .collect();
            if track {
                self.mem
                    .adjust_to((self.results.len() as u64) * ((row_len as u64) * 8 + 16))?;
            }
        }
        Ok(())
    }

    fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        out: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        self.ensure_computed(env)?;
        if self.decoded_pos < self.decoded_buf.len() {
            out.clear();
            out.extend(self.decoded_buf[self.decoded_pos].iter().cloned());
            self.decoded_pos += 1;
            return Ok(Some(true));
        }
        self.decoded_buf.clear();
        self.decoded_pos = 0;
        if self.pos >= self.results.len() {
            self.results.clear();
            self.mem.adjust_to(0)?;
            return Ok(Some(false));
        }
        let end = (self.pos + self.batch_cap.clamp(1, 512)).min(self.results.len());
        crate::exec::batch_decode::decode_slot_rows_batch(
            &self.results[self.pos..end],
            proj_slots,
            env,
            &mut self.decoded_buf,
        )?;
        self.pos = end;
        if self.decoded_buf.is_empty() {
            return Ok(Some(false));
        }
        out.clear();
        out.extend(self.decoded_buf[0].iter().cloned());
        self.decoded_pos = 1;
        Ok(Some(true))
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        self.ensure_computed(env)?;
        if self.pos >= self.results.len() {
            self.results.clear();
            self.mem.adjust_to(0)?;
            return Ok(false);
        }
        out.copy_from_row(&self.results[self.pos]);
        self.pos += 1;
        Ok(true)
    }
}

fn open_slice_stream<G: Graph>(
    input: &PhysicalOp,
    start: usize,
    length: Option<usize>,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    if let Some(limit) = length {
        if limit == 0 {
            drain_for_static_errors(input, depth, env, node_id + 1)?;
            return Ok(RowStream::Exhausted);
        }
        if env.state.analyze.is_none() {
            // Issue #212: `BSBM_BI1` POS 块级跳跃聚合 + 零 `o_id` 序假设桶化 Top-K
            if let Some(pos_stream) = crate::exec::pos_group_topk::try_open_slice_pos_group_topk(
                input, start, limit, env,
            )? {
                return Ok(pos_stream);
            }
            // Issue #212: `Slice -> Distinct -> Project -> OrderBy` 去重感知有界 Top-K
            if let Some((ob_in, conditions, proj_slots, drop_slots, need)) =
                crate::exec::distinct_topk::try_open_distinct_topk(
                    input,
                    start,
                    limit,
                    TOPK_HEAP_MAX,
                    env,
                )
            {
                let inner_stream = with_active_limit_hint(env, None, |env| {
                    build_stream_inner(ob_in, env, depth + 1)
                })?;
                return Ok(RowStream::DistinctTopK(Box::new(
                    crate::exec::distinct_topk::DistinctTopKStream::new(
                        inner_stream,
                        conditions,
                        proj_slots,
                        drop_slots,
                        start,
                        limit,
                        need,
                    ),
                )));
            }
            // 严格限 `Slice -> [Reduced] -> [Project] -> OrderBy`；绝不穿透 Distinct
            let mut cursor = input;
            while let PhysicalOp::Reduced(inner) = cursor {
                cursor = inner;
            }
            let mut proj_drop: Option<Vec<usize>> = None;
            if let PhysicalOp::Project {
                input: p_in,
                projection,
            } = cursor
            {
                if !projection.iter().any(|v| v.0 == "*") {
                    let keep_set: HashSet<usize> = projection
                        .iter()
                        .filter_map(|v| env.state.var_layout.slot_of(&v.0))
                        .collect();
                    let drops: Vec<usize> = (0..env.state.var_layout.total_len())
                        .filter(|s| !keep_set.contains(s))
                        .collect();
                    proj_drop = Some(drops);
                }
                cursor = p_in;
                while let PhysicalOp::Reduced(inner) = cursor {
                    cursor = inner;
                }
            }
            if let PhysicalOp::OrderBy {
                input: ob_in,
                conditions,
            } = cursor
            {
                if let Some(inline_ordered) =
                    try_open_orderby_inline_stream(ob_in, conditions, env)?
                {
                    let mut stream = inline_ordered;
                    if let Some(drops) = proj_drop {
                        stream = RowStream::Project(Box::new(ProjectStream {
                            input: stream,
                            drop_slots: drops,
                        }));
                    }
                    return Ok(RowStream::Slice(Box::new(SliceStream {
                        input: stream,
                        start,
                        length: Some(limit),
                        seen: 0,
                        emitted: 0,
                        batch: None,
                    })));
                }
                if start.saturating_add(limit) <= TOPK_HEAP_MAX {
                    let inner_stream = with_active_limit_hint(env, None, |env| {
                        build_stream_inner(ob_in, env, depth + 1)
                    })?;
                    return Ok(RowStream::TopK(Box::new(TopKStream {
                        input: inner_stream,
                        conditions: conditions.clone(),
                        drop_slots: proj_drop,
                        start,
                        limit,
                        results: Vec::new(),
                        pos: 0,
                        computed: false,
                        mem: MemoryScopeGuard::new(),
                        batch_cap: 512,
                        decoded_buf: Vec::new(),
                        decoded_pos: 0,
                    })));
                }
            }
        }
    }

    let child = if let Some(lim) = length {
        let eff = start.saturating_add(lim);
        let next_hint = Some(env.state.active_limit_hint.map_or(eff, |old| old.min(eff)));
        let mut c = with_active_limit_hint(env, next_hint, |env| {
            build_stream_inner_at(input, env, depth, node_id + 1)
        })?;
        c.apply_limit_hint(eff);
        c
    } else {
        build_stream_inner_at(input, env, depth, node_id + 1)?
    };
    Ok(RowStream::Slice(Box::new(SliceStream {
        input: child,
        start,
        length,
        seen: 0,
        emitted: 0,
        batch: None,
    })))
}

// ===========================================================================
// 8. GroupStream（COUNT(*) & #151 快路径复用 + 流式增量聚合累加器）
// ===========================================================================

pub(crate) enum AggAcc {
    CountStar(u64),
    CountExpr {
        expr: Expr,
        distinct: bool,
        count: u64,
        seen: Option<HashSet<CanonLangKey>>,
    },
    Sum {
        expr: Expr,
        distinct: bool,
        seen: Option<HashSet<CanonLangKey>>,
        count: u64,
        max_fam: NumFamily,
        exact_acc: Exact,
        f64_acc: f64,
        poisoned: bool,
    },
    Avg {
        expr: Expr,
        distinct: bool,
        seen: Option<HashSet<CanonLangKey>>,
        count: u64,
        has_dbl: bool,
        exact_acc: Exact,
        f64_acc: f64,
        poisoned: bool,
    },
    MinMax {
        expr: Expr,
        is_min: bool,
        best: Option<(SlotVal, Option<Term>)>,
    },
    GroupConcat {
        expr: Expr,
        distinct: bool,
        sep: String,
        seen: Option<HashSet<CanonLangKey>>,
        buf: String,
        any: bool,
    },
    Sample {
        expr: Expr,
        first: Option<SlotVal>,
    },
}

impl AggAcc {
    pub(crate) fn from_agg(agg: &AggExpr) -> Self {
        match agg {
            AggExpr::Count {
                distinct: false,
                expr: None,
            }
            | AggExpr::Count {
                distinct: true,
                expr: None,
            } => Self::CountStar(0),
            AggExpr::Count {
                distinct,
                expr: Some(e),
            } => Self::CountExpr {
                expr: e.as_ref().clone(),
                distinct: *distinct,
                count: 0,
                seen: distinct.then(HashSet::new),
            },
            AggExpr::Sum { distinct, expr } => Self::Sum {
                expr: expr.as_ref().clone(),
                distinct: *distinct,
                seen: distinct.then(HashSet::new),
                count: 0,
                max_fam: NumFamily::Int,
                exact_acc: Exact::I(BigInt::zero()),
                f64_acc: 0.0,
                poisoned: false,
            },
            AggExpr::Avg { distinct, expr } => Self::Avg {
                expr: expr.as_ref().clone(),
                distinct: *distinct,
                seen: distinct.then(HashSet::new),
                count: 0,
                has_dbl: false,
                exact_acc: Exact::I(BigInt::zero()),
                f64_acc: 0.0,
                poisoned: false,
            },
            AggExpr::Min { expr, .. } => Self::MinMax {
                expr: expr.as_ref().clone(),
                is_min: true,
                best: None,
            },
            AggExpr::Max { expr, .. } => Self::MinMax {
                expr: expr.as_ref().clone(),
                is_min: false,
                best: None,
            },
            AggExpr::GroupConcat {
                distinct,
                expr,
                separator,
            } => Self::GroupConcat {
                expr: expr.as_ref().clone(),
                distinct: *distinct,
                sep: separator.clone().unwrap_or_else(|| " ".to_string()),
                seen: distinct.then(HashSet::new),
                buf: String::new(),
                any: false,
            },
            AggExpr::Sample { expr, .. } => Self::Sample {
                expr: expr.as_ref().clone(),
                first: None,
            },
        }
    }

    pub(crate) fn feed<G: Graph>(
        &mut self,
        row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
        mem: &mut MemoryScopeGuard,
    ) -> Result<(), ExprError> {
        let track_mem = mem.has_lease();
        match self {
            Self::CountStar(c) => {
                *c = c.saturating_add(1);
            }
            Self::CountExpr {
                expr,
                distinct,
                count,
                seen,
            } => match eval_slot_expr(expr, row, &GraphName::Default, env) {
                Ok(v) => {
                    if *distinct {
                        let k = env.canon_key(v)?;
                        if seen.as_mut().expect("seen").insert(k) {
                            if track_mem {
                                mem.charge(24)?;
                            }
                            *count = count.saturating_add(1);
                        }
                    } else {
                        *count = count.saturating_add(1);
                    }
                }
                Err(e) if e.is_static() => return Err(e),
                Err(_) => {}
            },
            Self::Sum {
                expr,
                distinct,
                seen,
                count,
                max_fam,
                exact_acc,
                f64_acc,
                poisoned,
            } => match eval_slot_expr(expr, row, &GraphName::Default, env) {
                Ok(v) => {
                    if *distinct {
                        let k = env.canon_key(v)?;
                        if !seen.as_mut().expect("seen").insert(k) {
                            return Ok(());
                        }
                        if track_mem {
                            mem.charge(24)?;
                        }
                    }
                    if *poisoned {
                        return Ok(());
                    }
                    if let Some(num) = try_inline_num(v) {
                        *count += 1;
                        if num.family > *max_fam {
                            *max_fam = num.family;
                        }
                        *f64_acc += num.value.as_f64();
                        if num.family != NumFamily::Dbl && *max_fam != NumFamily::Dbl {
                            *exact_acc = exact_acc.clone().add(exact_of(&num.value));
                        }
                    } else {
                        let t = env.decode_slot(v)?;
                        match probe_num(&t) {
                            NumProbe::Num(num) => {
                                *count += 1;
                                if num.family > *max_fam {
                                    *max_fam = num.family;
                                }
                                *f64_acc += num.value.as_f64();
                                if num.family != NumFamily::Dbl && *max_fam != NumFamily::Dbl {
                                    *exact_acc = exact_acc.clone().add(exact_of(&num.value));
                                }
                            }
                            _ => {
                                *poisoned = true;
                            }
                        }
                    }
                }
                Err(e) if e.is_static() => return Err(e),
                Err(_) => {}
            },
            Self::Avg {
                expr,
                distinct,
                seen,
                count,
                has_dbl,
                exact_acc,
                f64_acc,
                poisoned,
            } => match eval_slot_expr(expr, row, &GraphName::Default, env) {
                Ok(v) => {
                    if *distinct {
                        let k = env.canon_key(v)?;
                        if !seen.as_mut().expect("seen").insert(k) {
                            return Ok(());
                        }
                        if track_mem {
                            mem.charge(24)?;
                        }
                    }
                    if *poisoned {
                        return Ok(());
                    }
                    let num = if let Some(n) = try_inline_num(v) {
                        n
                    } else {
                        let t = env.decode_slot(v)?;
                        match probe_num(&t) {
                            NumProbe::Num(n) => n,
                            _ => {
                                *poisoned = true;
                                return Ok(());
                            }
                        }
                    };
                    *count += 1;
                    if num.family == NumFamily::Dbl {
                        *has_dbl = true;
                    }
                    *f64_acc += num.value.as_f64();
                    if !*has_dbl {
                        *exact_acc = exact_acc.clone().add(exact_of(&num.value));
                    }
                }
                Err(e) if e.is_static() => return Err(e),
                Err(_) => {}
            },
            Self::MinMax { expr, is_min, best } => {
                match eval_slot_expr(expr, row, &GraphName::Default, env) {
                    Ok(v) => match best {
                        None => *best = Some((v, None)),
                        Some((cur_v, cur_term_opt)) => {
                            let ord = if v.is_inline() && cur_v.is_inline() {
                                slot_cmp_terms(v, *cur_v, env).unwrap_or(std::cmp::Ordering::Equal)
                            } else {
                                let cand_t = env.decode_slot(v)?;
                                let best_t = match cur_term_opt {
                                    Some(t) => t,
                                    None => {
                                        let t = env.decode_slot(*cur_v)?;
                                        if track_mem {
                                            mem.charge(estimate_term_bytes(&t).saturating_add(16))?;
                                        }
                                        cur_term_opt.insert(t)
                                    }
                                };
                                cmp_terms(&cand_t, best_t).unwrap_or(std::cmp::Ordering::Equal)
                            };
                            let replace = if *is_min {
                                ord == std::cmp::Ordering::Less
                            } else {
                                ord == std::cmp::Ordering::Greater
                            };
                            if replace {
                                *cur_v = v;
                                *cur_term_opt = None;
                            }
                        }
                    },
                    Err(e) if e.is_static() => return Err(e),
                    Err(_) => {}
                }
            }
            Self::GroupConcat {
                expr,
                distinct,
                sep,
                seen,
                buf,
                any,
            } => match eval_slot_expr(expr, row, &GraphName::Default, env) {
                Ok(v) => {
                    if *distinct {
                        let k = env.canon_key(v)?;
                        if !seen.as_mut().expect("seen").insert(k) {
                            return Ok(());
                        }
                        if track_mem {
                            mem.charge(24)?;
                        }
                    }
                    let t = env.decode_slot(v)?;
                    let before = buf.len();
                    if *any {
                        buf.push_str(sep);
                    }
                    *any = true;
                    match t {
                        Term::Literal(l) => buf.push_str(&l.lexical),
                        Term::NamedNode(n) => buf.push_str(&n.0),
                        Term::BlankNode(b) => buf.push_str(&b),
                        Term::Triple(_) => {} // v1: triple term -> ""
                    }
                    if track_mem {
                        mem.charge((buf.len().saturating_sub(before)) as u64)?;
                    }
                }
                Err(e) if e.is_static() => return Err(e),
                Err(_) => {}
            },
            Self::Sample { expr, first } => {
                if first.is_none() {
                    if let Some(t) =
                        eval_slot_expr_to_term_opt(expr, row, &GraphName::Default, env)?
                    {
                        *first = Some(env.resolve_or_intern(&t)?);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finalize<G: Graph>(
        self,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<SlotVal, ExprError> {
        match self {
            Self::CountStar(c) | Self::CountExpr { count: c, .. } => {
                let term = int_literal(c as i64);
                env.resolve_or_intern(&term)
            }
            Self::Sum {
                count,
                max_fam,
                exact_acc,
                f64_acc,
                poisoned,
                ..
            } => {
                if poisoned {
                    return Ok(SLOT_UNBOUND);
                }
                if count == 0 {
                    return env.resolve_or_intern(&int_literal(0));
                }
                let term = if max_fam == NumFamily::Dbl {
                    num_term(f64_acc, NumFamily::Dbl)
                } else {
                    exact_term(exact_acc, max_fam)
                };
                env.resolve_or_intern(&term)
            }
            Self::Avg {
                count,
                has_dbl,
                exact_acc,
                f64_acc,
                poisoned,
                ..
            } => {
                if poisoned || count == 0 {
                    return Ok(SLOT_UNBOUND);
                }
                let term = if has_dbl {
                    num_term(f64_acc / (count as f64), NumFamily::Dbl)
                } else {
                    match exact_acc.div(Exact::I(BigInt::from(count))) {
                        Some(r) => exact_term(r, NumFamily::Dec),
                        None => return Ok(SLOT_UNBOUND),
                    }
                };
                env.resolve_or_intern(&term)
            }
            Self::MinMax { best, .. } => Ok(best.map_or(SLOT_UNBOUND, |(v, _)| v)),
            Self::GroupConcat { buf, .. } => {
                let term = Term::Literal(Literal {
                    lexical: buf,
                    datatype: None,
                    lang: None,
                    dir: None,
                });
                env.resolve_or_intern(&term)
            }
            Self::Sample { first, .. } => Ok(first.unwrap_or(SLOT_UNBOUND)),
        }
    }
}

#[inline]
pub(crate) fn try_inline_num(val: SlotVal) -> Option<Num> {
    use rena_rdf::dict::{INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE, INLINE_TAG_INTEGER};
    if !val.is_inline() {
        return None;
    }
    match val.top_nibble() {
        INLINE_TAG_INTEGER => decode_inline_i64(val.0).map(|v| Num {
            value: crate::exec::physical::NumValue::Int(v as i128),
            family: NumFamily::Int,
        }),
        INLINE_TAG_DECIMAL => decode_inline_decimal_scaled(val.0).and_then(|scaled| {
            let neg = scaled < 0;
            let mag = scaled.unsigned_abs();
            let whole = mag / 1_000_000;
            let frac = mag % 1_000_000;
            let lex = if frac == 0 {
                format!("{}{whole}.0", if neg { "-" } else { "" })
            } else {
                let mut fb = format!("{frac:06}");
                while fb.ends_with('0') {
                    fb.pop();
                }
                format!("{}{whole}.{fb}", if neg { "-" } else { "" })
            };
            crate::exec::numtower::Decimal::parse(&lex).map(|d| Num {
                value: crate::exec::physical::NumValue::Dec(d),
                family: NumFamily::Dec,
            })
        }),
        INLINE_TAG_DOUBLE => decode_inline_f64(val.0).ok().map(|f| Num {
            value: crate::exec::physical::NumValue::Float(f),
            family: NumFamily::Dbl,
        }),
        _ => None,
    }
}

pub(crate) struct GroupStream<G: Graph> {
    input: RowStream<G>,
    group_slots: Vec<Option<usize>>,
    aggs: Vec<(Option<usize>, AggExpr)>,
    out_rows: Vec<SlotRow>,
    pos: usize,
    computed: bool,
    mem: MemoryScopeGuard,
}

fn open_group_stream<G: Graph>(
    input: &PhysicalOp,
    group_vars: &[Variable],
    aggregations: &[(Variable, AggExpr)],
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    if env.state.analyze.is_none() {
        // 快路径 1：O(1)/O(log n) COUNT(*)
        if group_vars.is_empty() && aggregations.len() == 1 {
            if let PhysicalOp::IndexScan { pattern, graph } = input {
                if count_star_pattern_eligible(pattern) {
                    if let (
                        out_var,
                        AggExpr::Count {
                            distinct: false,
                            expr: None,
                        },
                    ) = &aggregations[0]
                    {
                        let n = env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
                            count_scan(pattern, graph, ctx, depth)
                        })?;
                        let mut row = SlotRow::new(env.state.var_layout.total_len());
                        if let Some(slot) = env.state.var_layout.slot_of(&out_var.0) {
                            let term = int_literal(n as i64);
                            let val = env.resolve_or_intern(&term)?;
                            row.set(slot, val);
                        }
                        return Ok(RowStream::Materialized(Box::new(
                            MaterializedStream::from_rows(vec![row], MemoryScopeGuard::new()),
                        )));
                    }
                }
            }
        }

        // 快路径 1.5：#212 无 OrderBy 单变量 POS 块级跳跃分组计数
        if let Some(pos_stream) = crate::exec::pos_group_topk::try_open_group_pos_group_count(
            input,
            group_vars,
            aggregations,
            env,
        )? {
            return Ok(pos_stream);
        }

        // 快路径 2：#151 零解码聚合
        if let Some(fast) = env.with_temp_exec_ctx(&GraphName::Default, |ctx| {
            try_execute_group_inline_fast_tracked(input, group_vars, aggregations, ctx)
        })? {
            let mut slot_rows = Vec::with_capacity(fast.rows.len());
            let row_len = env.state.var_layout.total_len();
            for b in &fast.rows {
                let mut r = SlotRow::new(row_len);
                for (k, v) in b {
                    if let Some(slot) = env.state.var_layout.slot_of(k) {
                        r.set(slot, env.resolve_or_intern(v)?);
                    }
                }
                slot_rows.push(r);
            }
            return Ok(RowStream::Materialized(Box::new(
                MaterializedStream::from_rows(slot_rows, fast.mem),
            )));
        }
    }

    let child = with_active_limit_hint(env, None, |env| {
        build_stream_inner_at(input, env, depth, node_id + 1)
    })?;
    let group_slots = group_vars
        .iter()
        .map(|v| env.state.var_layout.slot_of(&v.0))
        .collect();
    let aggs = aggregations
        .iter()
        .map(|(v, agg)| (env.state.var_layout.slot_of(&v.0), agg.clone()))
        .collect();
    Ok(RowStream::Group(Box::new(GroupStream {
        input: child,
        group_slots,
        aggs,
        out_rows: Vec::new(),
        pos: 0,
        computed: false,
        mem: MemoryScopeGuard::new(),
    })))
}

pub(crate) struct GroupEntry {
    pub(crate) raw_vals: Vec<SlotVal>,
    pub(crate) accs: Vec<AggAcc>,
}

impl<G: Graph> GroupStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if !self.computed {
            self.computed = true;
            let row_len = env.state.var_layout.total_len();
            let track = self.mem.has_lease();
            if crate::exec::morsel::vectorized_enabled()
                && env.state.analyze.is_none()
                && crate::exec::vec_agg::is_vec_agg_eligible(&self.aggs)
            {
                self.out_rows = crate::exec::vec_agg::execute_vec_agg(
                    &mut self.input,
                    &self.group_slots,
                    &self.aggs,
                    env,
                    &mut self.mem,
                )?;
                self.input = RowStream::Exhausted;
                if track {
                    self.mem
                        .adjust_to((self.out_rows.len() as u64) * ((row_len as u64) * 8 + 16))?;
                }
            } else {
                let mut buf = SlotRow::new(row_len);
                let mut groups: HashMap<Vec<CanonLangKey>, GroupEntry> = HashMap::new();

                while self.input.next_row(env, &mut buf)? {
                    env.tick_checkpoint()?;
                    let mut key = Vec::with_capacity(self.group_slots.len());
                    let mut raw_vals = Vec::with_capacity(self.group_slots.len());
                    for &gs in &self.group_slots {
                        let v = gs.map_or(SLOT_UNBOUND, |s| buf.get(s));
                        raw_vals.push(v);
                        key.push(env.canon_key(v)?);
                    }
                    let entry = match groups.entry(key) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(v) => {
                            if track {
                                self.mem.charge((self.group_slots.len() as u64) * 16 + 64)?;
                            }
                            let accs = self
                                .aggs
                                .iter()
                                .map(|(_, agg)| AggAcc::from_agg(agg))
                                .collect();
                            v.insert(GroupEntry { raw_vals, accs })
                        }
                    };
                    for acc in &mut entry.accs {
                        acc.feed(&buf, env, &mut self.mem)?;
                    }
                }
                self.input = RowStream::Exhausted;
                self.mem.flush_pending()?;

                if self.group_slots.is_empty() && groups.is_empty() {
                    let accs = self
                        .aggs
                        .iter()
                        .map(|(_, agg)| AggAcc::from_agg(agg))
                        .collect();
                    groups.insert(
                        Vec::new(),
                        GroupEntry {
                            raw_vals: Vec::new(),
                            accs,
                        },
                    );
                }

                self.out_rows = Vec::with_capacity(groups.len());
                for (_, entry) in groups {
                    let mut r = SlotRow::new(row_len);
                    for (maybe_slot, val) in self.group_slots.iter().zip(entry.raw_vals.iter()) {
                        if let Some(slot) = *maybe_slot {
                            r.set(slot, *val);
                        }
                    }
                    for ((maybe_slot, _), acc) in self.aggs.iter().zip(entry.accs) {
                        let res = acc.finalize(env)?;
                        if let Some(slot) = *maybe_slot {
                            r.set(slot, res);
                        }
                    }
                    self.out_rows.push(r);
                }
                if track {
                    self.mem
                        .adjust_to((self.out_rows.len() as u64) * ((row_len as u64) * 8 + 16))?;
                }
            }
        }
        if self.pos >= self.out_rows.len() {
            self.out_rows.clear();
            self.mem.adjust_to(0)?;
            return Ok(false);
        }
        out.copy_from_row(&self.out_rows[self.pos]);
        self.pos += 1;
        env.row_checkpoint()?;
        Ok(true)
    }
}

// ===========================================================================
// 9. GraphNamesStream / ForEachGraphStream / BackfillGraphVarStream
// ===========================================================================

pub(crate) struct GraphNamesStream {
    graph: GraphName,
    var_slot: Option<usize>,
    idx: usize,
    candidates: Option<Vec<SlotVal>>,
}

impl GraphNamesStream {
    fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.candidates.is_none() {
            env.enumeration_checkpoint()?;
            let mut cands = Vec::new();
            if matches!(
                self.graph,
                GraphName::Named(_) | GraphName::Variable(_) | GraphName::Enumerate { .. }
            ) {
                let names: Vec<NamedNode> = if let Some(pairs) = env.dataset_named_graph_ids()? {
                    pairs.into_iter().map(|(nn, _)| nn).collect()
                } else {
                    let has_ds = env.state.has_dataset();
                    env.state
                        .named_graphs
                        .iter()
                        .filter(|nn| !has_ds || env.state.from_named.contains(nn))
                        .cloned()
                        .collect()
                };
                for nn in names {
                    env.enumeration_checkpoint()?;
                    if matches!(&self.graph, GraphName::Named(w) if w != &nn) {
                        continue;
                    }
                    let val = if self.var_slot.is_some() {
                        env.resolve_or_intern(&Term::NamedNode(nn))?
                    } else {
                        SLOT_UNBOUND
                    };
                    cands.push(val);
                    if matches!(self.graph, GraphName::Named(_)) {
                        break;
                    }
                }
            }
            self.candidates = Some(cands);
        }
        let cands = self.candidates.as_ref().expect("populated");
        if self.idx >= cands.len() {
            return Ok(false);
        }
        out.clear();
        if let Some(vs) = self.var_slot {
            out.set(vs, cands[self.idx]);
        }
        self.idx += 1;
        env.row_checkpoint()?;
        Ok(true)
    }
}

pub(crate) struct ForEachGraphStream<G: Graph> {
    graph: GraphName,
    inner_op: PhysicalOp,
    depth: usize,
    inner_node_id: usize,
    graphs: Option<Vec<(NamedNode, SlotVal)>>,
    graph_pos: usize,
    cur_inner: Option<(NamedNode, SlotVal, RowStream<G>)>,
    var_slot: Option<usize>,
}

impl<G: Graph> ForEachGraphStream<G> {
    fn new(
        graph: GraphName,
        inner_op: PhysicalOp,
        env: &SlotEvalEnv<'_, G>,
        depth: usize,
        inner_node_id: usize,
    ) -> Self {
        let var_slot = match &graph {
            GraphName::Variable(v) => env.state.var_layout.slot_of(&v.0),
            _ => None,
        };
        Self {
            graph,
            inner_op,
            depth,
            inner_node_id,
            graphs: None,
            graph_pos: 0,
            cur_inner: None,
            var_slot,
        }
    }

    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.graphs.is_none() {
            env.enumeration_checkpoint()?;
            let mut list = Vec::new();
            let all: Vec<NamedNode> = if let Some(pairs) = env.dataset_named_graph_ids()? {
                pairs.into_iter().map(|(nn, _)| nn).collect()
            } else {
                let has_ds = env.state.has_dataset();
                env.state
                    .named_graphs
                    .iter()
                    .filter(|nn| !has_ds || env.state.from_named.contains(nn))
                    .cloned()
                    .collect()
            };
            match &self.graph {
                GraphName::Named(target) => {
                    if all.contains(target) {
                        list.push((target.clone(), SLOT_UNBOUND));
                    }
                }
                GraphName::Variable(_) => {
                    for nn in all {
                        env.enumeration_checkpoint()?;
                        let gv = env.resolve_or_intern(&Term::NamedNode(nn.clone()))?;
                        list.push((nn, gv));
                    }
                }
                _ => {}
            }
            self.graphs = Some(list);
        }

        loop {
            if let Some((gn, g_val, inner)) = self.cur_inner.as_mut() {
                let prev = env.state.active_default_graph.replace(gn.clone());
                let res = inner.next_row(env, out);
                env.state.active_default_graph = prev;
                if res? {
                    if let Some(vs) = self.var_slot {
                        let existing = out.get(vs);
                        if !existing.is_unbound() && !slot_same_id_or_canon(existing, *g_val, env)?
                        {
                            continue;
                        }
                        out.set(vs, *g_val);
                    }
                    return Ok(true);
                }
                self.cur_inner = None;
            }
            let graphs = self.graphs.as_ref().expect("graphs");
            if self.graph_pos >= graphs.len() {
                return Ok(false);
            }
            let (gn, g_val) = graphs[self.graph_pos].clone();
            self.graph_pos += 1;
            let prev = env.state.active_default_graph.replace(gn.clone());
            let built = build_stream_inner_at(&self.inner_op, env, self.depth, self.inner_node_id);
            env.state.active_default_graph = prev;
            self.cur_inner = Some((gn, g_val, built?));
        }
    }
}

pub(crate) struct BackfillGraphVarStream<G: Graph> {
    input: RowStream<G>,
    var_slot: Option<usize>,
    hidden_slot: Option<usize>,
}

impl<G: Graph> BackfillGraphVarStream<G> {
    fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if !self.input.next_row(env, out)? {
            return Ok(false);
        }
        if let Some(hs) = self.hidden_slot {
            let v = out.get(hs);
            out.set(hs, SLOT_UNBOUND);
            if !v.is_unbound() {
                if let Some(vs) = self.var_slot {
                    out.set(vs, v);
                }
            }
        }
        Ok(true)
    }
}

// ===========================================================================
// 10. 辅助：迭代算子变量收集（零递归爆栈）与 `Send` 静态断言支撑
// ===========================================================================

fn collect_op_slots(op: &PhysicalOp, layout: &VarLayout) -> Vec<usize> {
    let mut set = HashSet::new();
    layout.collect_op_slots_into(op, &mut set);
    let mut slots: Vec<usize> = set.into_iter().collect();
    slots.sort_unstable();
    slots
}
