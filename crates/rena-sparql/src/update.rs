//! SPARQL 1.1 Update 执行（批 E；功能详细设计 §3.2.7 Update 执行流程）
//!
//! 三步语义（ADR-E3）：①DELETE/INSERT 的 WHERE 先全量物化绑定
//! （避免边删边查迭代器失效 + SPARQL 1.1 §3.1.3 delete/insert 基于同一快照；
//!  Debt #5 Vec 物化与此无冲突——WHERE 物化是 spec 语义要求）；
//! ②同事务内先删后插（write_quads 统一入口）；③LOAD/CLEAR/COPY/MOVE/ADD/DROP
//! 逐操作原子（ADR-E2：每操作独立 begin_write→commit，失败操作之前保持已提交；
//! WriteTx 无显式 rollback——错误路径 = drop 不 commit，批 A MVCC 已保证）。
//! reasoning_mode 物化（§3.2.7③）批 E 只留 PostWriteHook 接口，批 G 接线。
//!
//! 红线 4：Dataset/Graph/WriteTx trait 签名不变——一切图操作在 quad 级
//! insert/remove 上组合（ADR-E4）。Debt #2：本模块入口独立返回 Result，
//! 不复用 execute 吞错缺陷路径。
//!
//! 批 AT：`materialize_modify_edits` 公开面——Modify 三段式前两段（WHERE 物化
//! 加按行实例化）以「编辑集先收集」形态对行为层（rena-action）开放（批 AN
//! 过渡裁决一的归口清偿），与 Modify 臂经 modify_edits_inner 单源同构。

use crate::ast::{
    GraphRef, GraphRefLit, GraphTarget, GroupGraphPattern, PathExpr, PredicatePat, QuadPat,
    TermPat, TriplePat, Update, UpdateOperation,
};
use crate::error::QueryError;
use crate::exec::Bindings;
use rena_rdf::parser::{
    gexf::GexfParser, graphml::GraphMlParser, hdt::HdtParser, jsonld::JsonLdParser,
    nquads_star::NQuadsStarParser, ntriples_star::NTriplesStarParser, obo::OboParser,
    rdfa::RdfaParser, rdfxml::RdfXmlParser, trig::TriGStarParser, turtle_star::TurtleStarParser,
    RdfFormat, RdfParser,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{
    Dataset, Graph, NodeId, PredObjectRangeCursor, PredObjectTagMask, RawIdCursor,
    RawPredObjCursor, RawTripleCursor, ReadPatternId, ReadPatternSet, ResolvedGraphId,
    ResolvedGraphPred, ResolvedTermId, StorageError, TermCursor, WriteTx, DEFAULT_GRAPH,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// bnode fresh 全局序号（I4：跨请求唯一；op_seq/row_seq 仅作可读性后缀）
static BNODE_FRESH_SEQ: AtomicU64 = AtomicU64::new(0);

/// 推理物化钩子（批 G 接线位，ADR-E2）：
/// 每个写操作「先删后插完成后、commit 前」回调——
/// 参数 = (写事务, 本操作删除的 quads, 本操作插入的 quads)。
/// 批 E 恒为 no-op；批 G 的 MaterializedEager 增量物化 / Lazy 标脏经此在同一事务注入。
pub type PostWriteHook<'a> =
    &'a mut dyn FnMut(&mut dyn WriteTx, &[Quad], &[Quad]) -> Result<(), QueryError>;

pub(crate) fn noop_hook(
    _tx: &mut dyn WriteTx,
    _del: &[Quad],
    _ins: &[Quad],
) -> Result<(), QueryError> {
    Ok(())
}

/// 执行 Update 请求（批 E 默认入口：无推理钩子）
pub fn execute_update<D: Dataset>(ds: &D, upd: &Update) -> Result<(), QueryError> {
    let mut hook: PostWriteHook = &mut noop_hook;
    execute_update_with_hook(ds, upd, &mut hook)
}

/// SPARQL 1.2 Protocol §2.2.3 协议级选图合成：
/// 将 HTTP `using-graph-uri` / `using-named-graph-uri` 应用于 Update 请求内全部 Modify 操作；
/// 若任一 Modify 操作体内已携带 `USING`、`USING NAMED` 或 `WITH`，按规范拒收（400 语义）。
pub fn apply_protocol_using(
    upd: &Update,
    using_graph_uri: &[String],
    using_named_graph_uri: &[String],
) -> Result<Update, QueryError> {
    if using_graph_uri.is_empty() && using_named_graph_uri.is_empty() {
        return Ok(upd.clone());
    }
    let mut out = upd.clone();
    for op in &mut out.operations {
        if let UpdateOperation::Modify {
            with,
            using,
            using_named,
            ..
        } = op
        {
            if with.is_some() || !using.is_empty() || !using_named.is_empty() {
                return Err(QueryError::Parse(
                    "protocol using-graph-uri / using-named-graph-uri conflicts with USING, USING NAMED, or WITH clause in SPARQL Update"
                        .into(),
                ));
            }
            *using = using_graph_uri.to_vec();
            *using_named = using_named_graph_uri.to_vec();
        }
    }
    Ok(out)
}

/// 协议级选图执行入口：先经 `apply_protocol_using` 校验并绑定数据集，再执行 Update
pub fn execute_update_with_protocol<D: Dataset>(
    ds: &D,
    upd: &Update,
    using_graph_uri: &[String],
    using_named_graph_uri: &[String],
) -> Result<(), QueryError> {
    let effective = apply_protocol_using(upd, using_graph_uri, using_named_graph_uri)?;
    execute_update(ds, &effective)
}

/// 带推理钩子的协议级选图执行入口
pub fn execute_update_with_protocol_and_hook<D: Dataset>(
    ds: &D,
    upd: &Update,
    using_graph_uri: &[String],
    using_named_graph_uri: &[String],
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    let effective = apply_protocol_using(upd, using_graph_uri, using_named_graph_uri)?;
    execute_update_with_hook(ds, &effective, hook)
}

/// 带推理钩子的执行入口（批 G 消费位）。逐操作原子 + op_seq（bnode 操作级 fresh），ADR-E2。
pub fn execute_update_with_hook<D: Dataset>(
    ds: &D,
    upd: &Update,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    execute_update_with_hook_and_progress(ds, upd, hook, &mut || {})
}

/// 带逐操作成功回调的执行入口。`on_operation_committed` 只在该 operation 的
/// `execute_operation` 完整成功后调用；若其内部开启事务，则此时 commit 已成功。
/// 调用方可据此保存“最后一个已提交 operation”对应的外部侧表快照，避免后项失败
/// 时发布尚未提交的 hook 内状态。既有入口委托本函数且使用 no-op 回调，行为不变。
pub fn execute_update_with_hook_and_progress<D: Dataset>(
    ds: &D,
    upd: &Update,
    hook: PostWriteHook<'_>,
    on_operation_committed: &mut dyn FnMut(),
) -> Result<(), QueryError> {
    for (op_seq, op) in upd.operations.iter().enumerate() {
        execute_operation(ds, op, op_seq as u64, &mut *hook)?;
        on_operation_committed();
    }
    Ok(())
}

/// 单操作分派（T2 落地数据操作；图管理 T3、LOAD T4 替换对应分派臂——
/// 落地前先 Unsupported 拒绝，不静默错义，不变量 8）
pub(crate) fn execute_operation<D: Dataset>(
    ds: &D,
    op: &UpdateOperation,
    op_seq: u64,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    match op {
        UpdateOperation::InsertData { quads } => {
            // 批 BZ：物化单源 = materialize_ground_data（迁移执行器同消费）——
            // INSERT DATA bnode fresh 化（C2/ADR-E3）语义由公开面承载
            let ground = materialize_ground_data(quads, true)?;
            write_quads(ds, &[], &ground, hook)
        }
        UpdateOperation::DeleteData { quads } => {
            let ground = materialize_ground_data(quads, false)?;
            write_quads(ds, &ground, &[], hook)
        }
        UpdateOperation::DeleteWhere { quads } => {
            // DELETE WHERE 模板即 WHERE 模式（SPARQL 1.1 §3.1.3）；
            // 模板 bnode 解析期已 Parse 拒绝（C2，bad-10）——varify_bnodes 机制废除。
            // 批 BO + #150：WHERE 读模式跟踪 + 暂存快照冲突校验（零漏报）
            let pattern = quads_to_pattern(quads);
            let compiled = CompiledModifyWhere::compile(
                None,
                quads,
                &[],
                &pattern,
                &[],
                &[],
                &Bindings::new(),
                0,
            )?;
            write_quads_validated_compiled(ds, &compiled, hook)
        }
        UpdateOperation::Modify {
            with,
            delete,
            insert,
            using,
            using_named,
            where_pattern,
        } => {
            // ①WHERE 全量物化 + ②按行实例化模板——批 AT 单源同构 + #150 读模式冲突校验
            let compiled = CompiledModifyWhere::compile(
                with.as_deref(),
                delete,
                insert,
                where_pattern,
                using,
                using_named,
                &Bindings::new(),
                op_seq,
            )?;
            write_quads_validated_compiled(ds, &compiled, hook)
        }
        UpdateOperation::Clear { silent, target } => clear_graph(ds, target, *silent, false, hook),
        UpdateOperation::Drop { silent, target } => clear_graph(ds, target, *silent, true, hook),
        UpdateOperation::Create { silent, graph } => {
            reject_reserved_lo_graph_iri(graph)?;
            let mut tx = begin_write_backoff(ds)?;
            let created = tx
                .create_graph(&NamedNode::new(graph.clone()))
                .map_err(storage_query_error)?;
            if !created && !silent {
                return Err(QueryError::Eval(format!("graph already exists: {graph}")));
            }
            tx.commit().map_err(storage_query_error)
        }
        UpdateOperation::Copy {
            silent,
            source,
            dest,
        } => copy_impl(ds, source, dest, true, *silent, hook),
        UpdateOperation::Add {
            silent,
            source,
            dest,
        } => copy_impl(ds, source, dest, false, *silent, hook),
        UpdateOperation::Move {
            silent,
            source,
            dest,
        } => move_impl(ds, source, dest, *silent, hook),
        UpdateOperation::Load {
            silent,
            source,
            dest,
        } => {
            if let Some(iri) = dest.as_deref() {
                reject_reserved_lo_graph_iri(iri)?;
            }
            load_impl(ds, source, dest.as_deref(), *silent, hook)
        }
    }
}

/// 同事务先删后插 + commit 前推理钩子（ADR-E2/E3；统一写入口，T3/T4 图操作与 LOAD 同用）
/// 批 BJ（ADR-BJ2，R2）：单写者门冲突退避重试——并发写请求第二个起
/// begin_write 即 WriteConflict（旧形态直接 500，并发基准 10% 写负载下
/// 稳定复现）。写事务本身毫秒级，10ms 间隔重试至 ~2s 预算后仍冲突才上抛
/// （真长事务/死锁形态，运维面可辨）。
fn write_quads<D: Dataset>(
    ds: &D,
    del: &[Quad],
    ins: &[Quad],
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    // 空 delta 不开空事务（DELETE WHERE 无匹配行常见；hook 空 delta 无意义）
    if del.is_empty() && ins.is_empty() {
        return Ok(());
    }
    let prepared = ds
        .prepare_write_batch(rena_storage::GraphTarget::PreserveQuadGraph, del, ins)
        .map_err(storage_query_error)?;
    let tx = begin_write_typed_backoff(ds)?;
    apply_edits_typed_prepared(tx, Some(&prepared), del, ins, hook)
}

/// `#150` 零漏报 `Graph` 读模式追踪包装器：拦截 `WHERE` 求值期间全部 `Graph` 读方法，
/// 记录扫描模式（未入典词项退化通配符 `None`，宽扫描或超限退化 `Unbounded`）。
struct TrackingGraph<'a, G: Graph> {
    inner: &'a G,
    patterns: RefCell<ReadPatternSet>,
}

impl<'a, G: Graph> TrackingGraph<'a, G> {
    fn new(inner: &'a G) -> Self {
        Self {
            inner,
            patterns: RefCell::new(ReadPatternSet::empty()),
        }
    }

    fn into_read_set(self) -> ReadPatternSet {
        self.patterns.into_inner()
    }

    fn resolve_graph_slot(&self, g: Option<&NamedNode>) -> Option<u64> {
        match self.inner.resolve_graph_id(g) {
            ResolvedGraphId::Found(id) => Some(id),
            ResolvedGraphId::NotFound => None,
            ResolvedGraphId::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
                None
            }
        }
    }

    fn resolve_term_slot(&self, t: Option<&Term>) -> Option<u64> {
        let t = t?;
        match self.inner.resolve_term_id(t) {
            ResolvedTermId::Found(id) => Some(id),
            // 关键防漏检：读快照时尚未入典的词项退化为通配符，捕获并发 Phantom 插入
            ResolvedTermId::NotFound => None,
            ResolvedTermId::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
                None
            }
        }
    }

    fn resolve_pred_slot(&self, g: Option<&NamedNode>, p: Option<&NamedNode>) -> Option<u32> {
        let p = p?;
        match self.inner.resolve_graph_pred_ids(g, p) {
            ResolvedGraphPred::Found(_, p_ord) => Some(p_ord),
            ResolvedGraphPred::NotFound => None,
            ResolvedGraphPred::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
                None
            }
        }
    }

    #[inline]
    fn sanitize_raw_node_id(id: u64) -> Option<u64> {
        if id == 0 || (id >> 60) == 0xF {
            None
        } else {
            Some(id)
        }
    }

    #[inline]
    fn sanitize_raw_graph_id(id: u64) -> Option<u64> {
        if id == DEFAULT_GRAPH {
            Some(DEFAULT_GRAPH)
        } else {
            Self::sanitize_raw_node_id(id)
        }
    }

    fn record_pattern(&self, g: Option<u64>, s: Option<u64>, p_ord: Option<u32>, o: Option<u64>) {
        self.patterns.borrow_mut().push_pattern(ReadPatternId {
            g: g.and_then(Self::sanitize_raw_graph_id),
            s: s.and_then(Self::sanitize_raw_node_id),
            p_ord,
            o: o.and_then(Self::sanitize_raw_node_id),
        });
    }
}

impl<G: Graph> Graph for TrackingGraph<'_, G> {
    fn has_named_graph_registry(&self) -> bool {
        self.inner.has_named_graph_registry()
    }

    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        self.patterns.borrow_mut().mark_graph_directory();
        self.inner.named_graph_exists(graph)
    }

    fn inventory_complete(&self) -> bool {
        self.inner.inventory_complete()
    }

    fn storage_format(&self) -> Option<u32> {
        self.inner.storage_format()
    }

    fn physical_quads(&self, limit: usize) -> Result<Vec<Quad>, rena_storage::StorageError> {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.physical_quads(limit)
    }

    fn physical_quads_guarded(
        &self,
        limit: usize,
        check: &mut dyn FnMut() -> Result<(), rena_storage::StorageError>,
    ) -> Result<Vec<Quad>, rena_storage::StorageError> {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.physical_quads_guarded(limit, check)
    }

    fn complete_named_graphs(
        &self,
        limit: usize,
    ) -> Result<Vec<NamedNode>, rena_storage::StorageError> {
        self.patterns.borrow_mut().mark_graph_directory();
        self.inner.complete_named_graphs(limit)
    }

    fn visit_physical_quads(
        &self,
        limit: usize,
        visitor: &mut dyn FnMut(Quad) -> Result<(), rena_storage::StorageError>,
        check: &mut dyn FnMut() -> Result<(), rena_storage::StorageError>,
    ) -> Result<usize, rena_storage::StorageError> {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.visit_physical_quads(limit, visitor, check)
    }

    fn visit_named_graphs(
        &self,
        limit: usize,
        visitor: &mut dyn FnMut(NamedNode) -> Result<(), rena_storage::StorageError>,
    ) -> Result<usize, rena_storage::StorageError> {
        self.patterns.borrow_mut().mark_graph_directory();
        self.inner.visit_named_graphs(limit, visitor)
    }

    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let g_id = self.resolve_graph_slot(None);
        let s_id = self.resolve_term_slot(s);
        let p_ord = self.resolve_pred_slot(None, p);
        let o_id = self.resolve_term_slot(o);
        self.record_pattern(g_id, s_id, p_ord, o_id);
        self.inner.quads(s, p, o)
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.patterns.borrow_mut().mark_graph_directory();
        self.inner.named_graphs()
    }

    fn len(&self) -> usize {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.len()
    }

    fn is_empty(&self) -> bool {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.is_empty()
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let g_id = self.resolve_graph_slot(Some(g));
        let s_id = self.resolve_term_slot(s);
        let p_ord = self.resolve_pred_slot(Some(g), p);
        let o_id = self.resolve_term_slot(o);
        self.record_pattern(g_id, s_id, p_ord, o_id);
        self.inner.quads_in_graph(g, s, p, o)
    }

    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        let g_id = self.resolve_graph_slot(Some(g));
        self.record_pattern(g_id, None, None, None);
        self.inner.graph_nonempty(g)
    }

    fn count_quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> usize {
        let g_id = self.resolve_graph_slot(Some(g));
        let s_id = self.resolve_term_slot(s);
        let p_ord = self.resolve_pred_slot(Some(g), p);
        let o_id = self.resolve_term_slot(o);
        self.record_pattern(g_id, s_id, p_ord, o_id);
        self.inner.count_quads_in_graph(g, s, p, o)
    }

    fn count_quads(&self, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> usize {
        let g_id = self.resolve_graph_slot(None);
        let s_id = self.resolve_term_slot(s);
        let p_ord = self.resolve_pred_slot(None, p);
        let o_id = self.resolve_term_slot(o);
        self.record_pattern(g_id, s_id, p_ord, o_id);
        self.inner.count_quads(s, p, o)
    }

    fn count_graph_triples(&self, graph: Option<&NamedNode>) -> Option<usize> {
        let g_id = self.resolve_graph_slot(graph);
        self.record_pattern(g_id, None, None, None);
        self.inner.count_graph_triples(graph)
    }

    fn snapshot_txid(&self) -> Option<u64> {
        self.inner.snapshot_txid()
    }

    fn resolve_graph_pred_ids(&self, g: Option<&NamedNode>, p: &NamedNode) -> ResolvedGraphPred {
        match self.inner.resolve_graph_pred_ids(g, p) {
            res @ ResolvedGraphPred::Found(g_id, p_ord) => {
                self.record_pattern(Some(g_id), None, Some(p_ord), None);
                res
            }
            ResolvedGraphPred::NotFound => {
                let g_id = self.resolve_graph_slot(g);
                self.record_pattern(g_id, None, None, None);
                ResolvedGraphPred::NotFound
            }
            ResolvedGraphPred::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
                ResolvedGraphPred::Unsupported
            }
        }
    }

    fn resolve_graph_id(&self, g: Option<&NamedNode>) -> ResolvedGraphId {
        let res = self.inner.resolve_graph_id(g);
        if g.is_some() {
            // V2-R3：CREATE/DROP GRAPH 空图提交仅标记 touched_graph_directory=true（quads=[]），
            // 无论 Found / NotFound / Unsupported，只要探测具体具名图就必须标记已读图目录
            self.patterns.borrow_mut().mark_graph_directory();
        }
        match res {
            ResolvedGraphId::Found(_) => {}
            ResolvedGraphId::NotFound => {
                self.record_pattern(None, None, None, None);
            }
            ResolvedGraphId::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
            }
        }
        res
    }

    fn resolve_term_id(&self, t: &Term) -> ResolvedTermId {
        let res = self.inner.resolve_term_id(t);
        match res {
            ResolvedTermId::Found(_) => {}
            ResolvedTermId::NotFound => {
                // 未入典常量可能于并发提交后新增入库，短路线跳过游标前先记全通配防 Phantom 漏检
                self.record_pattern(None, None, None, None);
            }
            ResolvedTermId::Unsupported => {
                self.patterns.borrow_mut().mark_unbounded();
            }
        }
        res
    }

    fn take_scan_error(&self) -> Option<StorageError> {
        self.inner.take_scan_error()
    }

    fn supports_inline_ordered_scalars(&self) -> bool {
        self.inner.supports_inline_ordered_scalars()
    }

    fn inspect_pred_object_tags(&self, g_id: u64, p_ord: u32) -> Option<PredObjectTagMask> {
        self.record_pattern(Some(g_id), None, Some(p_ord), None);
        self.inner.inspect_pred_object_tags(g_id, p_ord)
    }

    fn open_pred_object_range_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> Option<PredObjectRangeCursor> {
        self.record_pattern(Some(g_id), None, Some(p_ord), None);
        self.inner
            .open_pred_object_range_cursor(g_id, p_ord, ranges, descending)
    }

    fn open_subject_pred_object_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        s: &Term,
    ) -> Option<TermCursor> {
        let s_id = self.resolve_term_slot(Some(s));
        self.record_pattern(Some(g_id), s_id, Some(p_ord), None);
        self.inner.open_subject_pred_object_cursor(g_id, p_ord, s)
    }

    fn open_object_pred_subject_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        o: &Term,
    ) -> Option<TermCursor> {
        let o_id = self.resolve_term_slot(Some(o));
        self.record_pattern(Some(g_id), None, Some(p_ord), o_id);
        self.inner.open_object_pred_subject_cursor(g_id, p_ord, o)
    }

    fn decode_term_id(&self, id: NodeId) -> Result<Option<Term>, StorageError> {
        self.inner.decode_term_id(id)
    }
    fn decode_term_ids_batch(
        &self,
        ids: &[NodeId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        self.inner.decode_term_ids_batch(ids, out)
    }

    fn try_reifiers_of(&self, tt: &Term) -> Result<Option<Vec<Term>>, StorageError> {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.try_reifiers_of(tt)
    }

    fn for_each_pred_object_by_id(
        &self,
        g_id: u64,
        s: &Term,
        f: &mut dyn FnMut(NamedNode, Term),
    ) -> bool {
        let s_id = self.resolve_term_slot(Some(s));
        self.record_pattern(Some(g_id), s_id, None, None);
        self.inner.for_each_pred_object_by_id(g_id, s, f)
    }

    fn for_each_subject_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        o: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let o_id = self.resolve_term_slot(Some(o));
        self.record_pattern(Some(g_id), None, Some(p_ord), o_id);
        self.inner.for_each_subject_by_ids(g_id, p_ord, o, f)
    }

    fn for_each_object_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        s: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let s_id = self.resolve_term_slot(Some(s));
        self.record_pattern(Some(g_id), s_id, Some(p_ord), None);
        self.inner.for_each_object_by_ids(g_id, p_ord, s, f)
    }

    fn contains_by_ids(&self, g_id: u64, p_ord: u32, s: &Term, o: &Term) -> Option<bool> {
        let s_id = self.resolve_term_slot(Some(s));
        let o_id = self.resolve_term_slot(Some(o));
        self.record_pattern(Some(g_id), s_id, Some(p_ord), o_id);
        self.inner.contains_by_ids(g_id, p_ord, s, o)
    }

    fn count_pred_up_to(&self, g_id: u64, p_ord: u32, limit: usize) -> Option<usize> {
        self.record_pattern(Some(g_id), None, Some(p_ord), None);
        self.inner.count_pred_up_to(g_id, p_ord, limit)
    }

    fn raw_stats(&self) -> Option<rena_storage::RawPredicateStats> {
        self.patterns.borrow_mut().mark_unbounded();
        self.inner.raw_stats()
    }

    fn supports_native_term_ids(&self) -> bool {
        self.inner.supports_native_term_ids()
    }

    fn named_graph_ids(&self) -> Option<Vec<u64>> {
        self.patterns.borrow_mut().mark_graph_directory();
        self.inner.named_graph_ids()
    }

    fn open_id_scan_cursor(
        &self,
        g_id: u64,
        s: Option<NodeId>,
        p_ord: Option<u32>,
        o: Option<NodeId>,
    ) -> Option<RawTripleCursor> {
        self.record_pattern(Some(g_id), s, p_ord, o);
        self.inner.open_id_scan_cursor(g_id, s, p_ord, o)
    }

    fn open_subject_pred_object_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        s_id: NodeId,
    ) -> Option<RawIdCursor> {
        self.record_pattern(Some(g_id), Some(s_id), Some(p_ord), None);
        self.inner
            .open_subject_pred_object_id_cursor(g_id, p_ord, s_id)
    }

    fn open_object_pred_subject_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        o_id: NodeId,
    ) -> Option<RawIdCursor> {
        self.record_pattern(Some(g_id), None, Some(p_ord), Some(o_id));
        self.inner
            .open_object_pred_subject_id_cursor(g_id, p_ord, o_id)
    }

    fn open_subject_pred_object_pair_id_cursor(
        &self,
        g_id: u64,
        s_id: NodeId,
    ) -> Option<RawPredObjCursor> {
        self.record_pattern(Some(g_id), Some(s_id), None, None);
        self.inner
            .open_subject_pred_object_pair_id_cursor(g_id, s_id)
    }

    fn contains_raw_ids(&self, g_id: u64, s_id: NodeId, p_ord: u32, o_id: NodeId) -> Option<bool> {
        self.record_pattern(Some(g_id), Some(s_id), Some(p_ord), Some(o_id));
        self.inner.contains_raw_ids(g_id, s_id, p_ord, o_id)
    }

    fn pred_ord_to_term_id(&self, p_ord: u32) -> Result<Option<NodeId>, StorageError> {
        self.inner.pred_ord_to_term_id(p_ord)
    }

    fn term_id_to_pred_ord(&self, p_id: NodeId) -> Result<Option<u32>, StorageError> {
        self.inner.term_id_to_pred_ord(p_id)
    }

    fn group_count_by_pred_object(
        &self,
        g_id: u64,
        p_ord: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        self.record_pattern(Some(g_id), None, Some(p_ord), None);
        self.inner
            .group_count_by_pred_object(g_id, p_ord, max_groups)
    }
}

/// 预编译的 Modify / DeleteWhere 求值上下文（避免冲突重评时重复翻译代数树与模板）
struct CompiledModifyWhere {
    alg: crate::algebra::Algebra,
    cfg: crate::exec::ExecConfig,
    eff_delete: Vec<QuadPat>,
    eff_insert: Vec<QuadPat>,
    op_seq: u64,
}

impl CompiledModifyWhere {
    #[allow(clippy::too_many_arguments)]
    fn compile(
        with: Option<&str>,
        delete: &[QuadPat],
        insert: &[QuadPat],
        where_pattern: &GroupGraphPattern,
        using: &[String],
        using_named: &[String],
        prebound: &Bindings,
        op_seq: u64,
    ) -> Result<Self, QueryError> {
        let use_dataset = !using.is_empty() || !using_named.is_empty();
        let dataset = if use_dataset {
            crate::ast::DatasetClause {
                default: using.to_vec(),
                named: using_named.to_vec(),
            }
        } else {
            crate::ast::DatasetClause::default()
        };
        let with_graph = if use_dataset { None } else { with };
        let alg = crate::algebra::translate_update_where(where_pattern, &dataset, with_graph)?;
        let mut cfg = crate::exec::ExecConfig::default();
        if !prebound.is_empty() {
            let keys: std::collections::HashSet<String> = prebound.keys().cloned().collect();
            crate::exec::prebound::lint_prebound_query(&alg.pattern, &keys)
                .map_err(QueryError::Unsupported)?;
            cfg.prebound = Some(prebound.clone());
        }
        Ok(Self {
            alg,
            cfg,
            eff_delete: apply_active_graph(delete, with),
            eff_insert: apply_active_graph(insert, with),
            op_seq,
        })
    }

    fn instantiate(&self, rows: &[Bindings], read_txid: Option<u64>) -> MaterializedEdits {
        let mut del = Vec::new();
        let mut ins = Vec::new();
        for (row_seq, row) in rows.iter().enumerate() {
            instantiate_row(
                &self.eff_delete,
                row,
                false,
                self.op_seq,
                row_seq as u64,
                &mut del,
            );
            instantiate_row(
                &self.eff_insert,
                row,
                true,
                self.op_seq,
                row_seq as u64,
                &mut ins,
            );
        }
        MaterializedEdits {
            deletes: del,
            inserts: ins,
            read_txid,
        }
    }

    fn eval_on_graph<G: Graph>(&self, graph: &G) -> Result<MaterializedEdits, QueryError> {
        let read_txid = graph.snapshot_txid();
        let rows = crate::exec::execute_algebra_on_graph(graph, &self.alg, &self.cfg)?;
        Ok(self.instantiate(&rows, read_txid))
    }

    fn eval_on_graph_tracked<G: Graph>(
        &self,
        graph: &G,
    ) -> Result<(MaterializedEdits, ReadPatternSet), QueryError> {
        let read_txid = graph.snapshot_txid();
        let tracked = TrackingGraph::new(graph);
        let rows = crate::exec::execute_algebra_on_graph(&tracked, &self.alg, &self.cfg)?;
        let read_set = tracked.into_read_set();
        Ok((self.instantiate(&rows, read_txid), read_set))
    }
}

/// `#150` 结合 `TrackingGraph` 零漏报冲突校验与 `tx_base_graph` 暂存视图重评的写原子性入口：
/// - 支持 `supports_staged_read_validation()`（`DiskDataset`）时：门外求值并记录读模式集，持门后
///   先经 `WriteDeltaRing` 复核（不相交主体 ~0.5µs 直接免重评放行，热点同键/Phantom 必检冲突
///   并在 `tx_base_graph(&tx)` 即最新 `staged_snap` 上重评后提交入组提交队列）；
/// - 非暂存引擎（`MemoryDataset` / `RaftDataset` / 测试桩）沿用既有 `write_quads_validated` 语义。
fn write_quads_validated_compiled<D: Dataset>(
    ds: &D,
    compiled: &CompiledModifyWhere,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    if !ds.supports_staged_read_validation() {
        let mut remat = || {
            let graph = ds
                .default_graph()
                .map_err(|e| QueryError::Eval(e.to_string()))?;
            compiled.eval_on_graph(&graph)
        };
        return write_quads_validated(ds, &mut remat, hook);
    }

    let before_read = ds.committed_version();
    let graph = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    let (edits, read_set) = compiled.eval_on_graph_tracked(&graph)?;
    drop(graph);
    if edits.deletes.is_empty() && edits.inserts.is_empty() {
        return Ok(());
    }
    let expected_version = before_read.map(|before| {
        edits
            .read_txid
            .map_or(before, |read_txid| before.min(read_txid))
    });
    // `#150` 写门外并行预编码与只读词典查表，进一步缩短 WritePermit 临界区
    let prepared = ds
        .prepare_write_batch(
            rena_storage::GraphTarget::PreserveQuadGraph,
            &edits.deletes,
            &edits.inserts,
        )
        .map_err(storage_query_error)?;

    let tx = begin_write_typed_backoff(ds)?;
    if expected_version.is_none_or(|v| !ds.has_write_conflict_since(v, &read_set)) {
        return apply_edits_typed_prepared(
            tx,
            Some(&prepared),
            &edits.deletes,
            &edits.inserts,
            hook,
        );
    }
    // 发生真实/潜在冲突（同主体热点、Phantom、未入典词项、环溢出或大批量写）：
    // 在持写门状态下直接基于 tx 绑定的最新 staged_snap 重评，确保严格可串行化且不阻塞组提交。
    if let Some(tx_graph) = ds.tx_base_graph(&tx) {
        let fresh = compiled.eval_on_graph(&tx_graph)?;
        drop(tx_graph);
        if fresh.deletes.is_empty() && fresh.inserts.is_empty() {
            drop(tx);
            return Ok(());
        }
        return apply_edits_typed_prepared(tx, None, &fresh.deletes, &fresh.inserts, hook);
    }
    drop(tx);
    let mut remat = || {
        let g = ds
            .default_graph()
            .map_err(|e| QueryError::Eval(e.to_string()))?;
        compiled.eval_on_graph(&g)
    };
    write_quads_validated(ds, &mut remat, hook)
}

/// 批 BO（Debt #74 清偿，写原子性——对标 Jena 事务串行化）：**WHERE 驱动
/// 编辑**的读-写原子化。病根：Modify/DeleteWhere 的 WHERE 物化在事务外
/// （「WHERE 读视图 → begin_write 应用编辑」两步分离）——并发下 T2 的
/// 编辑基于过期状态，DELETE 落空 → 属性双值（复评发现 1 实证：
/// 同 chapter wordCount 两并发写者各 INSERT 一值）。
///
/// 在 WHERE 前采提交版本，持写门后复核。磁盘的提交号可能先于可读根公布，
/// 因此快照号也参与复核。检测到变化时释放门并重新物化。无版本观测的后端
/// 沿用原调用方负责串行化的兼容行为。
fn write_quads_validated<D: Dataset>(
    ds: &D,
    rematerialize: &mut dyn FnMut() -> Result<MaterializedEdits, QueryError>,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    // WHERE 及重试均在门外求值，门内只有版本复核与实际写入。
    let mut remaining_retries = 64u32;
    loop {
        let before_read = ds.committed_version();
        let edits = rematerialize()?;
        if edits.deletes.is_empty() && edits.inserts.is_empty() {
            return Ok(()); // 空 delta 不开事务（与 write_quads 同口径）
        }
        let expected_version = before_read.map(|before| {
            edits
                .read_txid
                .map_or(before, |read_txid| before.min(read_txid))
        });
        let tx = begin_write_backoff(ds)?;
        if expected_version.is_none_or(|v| ds.committed_version() == Some(v)) {
            return apply_edits(tx, &edits.deletes, &edits.inserts, hook);
        }
        // 已持有单写者门时重物化一次，避免多个并发写者释放门后互相插队产生 O(W^2) 活锁
        let recheck_before = ds.committed_version();
        let fresh = rematerialize()?;
        let fresh_expected = recheck_before.map(|before| {
            fresh
                .read_txid
                .map_or(before, |read_txid| before.min(read_txid))
        });
        if fresh_expected.is_none_or(|v| ds.committed_version() == Some(v)) {
            if fresh.deletes.is_empty() && fresh.inserts.is_empty() {
                drop(tx);
                return Ok(());
            }
            return apply_edits(tx, &fresh.deletes, &fresh.inserts, hook);
        }
        drop(tx); // 极少数外部版本推进/旧快照视图情况：释放门，丢弃过期编辑，门外重物化
        remaining_retries -= 1;
        if remaining_retries == 0 {
            return Err(QueryError::Eval(
                "写乐观重试预算耗尽（64 轮版本验证未收敛——并发写竞争异常形态）".into(),
            ));
        }
    }
}

/// 单写者门冲突退避（批 BJ R2 语义提取公共件）。Tx 关联类型无 'static
/// 保证——借用 ds 生命周期
pub(crate) fn begin_write_backoff<'a, D: Dataset>(
    ds: &'a D,
) -> Result<Box<dyn WriteTx + 'a>, QueryError> {
    let tx = begin_write_typed_backoff(ds)?;
    Ok(tx)
}

fn begin_write_typed_backoff<D: Dataset>(ds: &D) -> Result<Box<D::Tx>, QueryError> {
    const BUDGET_US: u64 = 5_000_000; // ~5s 退避总预算
    const MAX_STEP_US: u64 = 500; // 0.5ms 上限，缩短写门接力空转
    match ds.begin_write_wait(std::time::Duration::from_micros(BUDGET_US)) {
        Ok(tx) => return Ok(tx),
        Err(rena_storage::StorageError::WriteConflict) => {}
        Err(e) => return Err(storage_query_error(e)),
    }
    let mut waited_us = 0u64;
    let mut step_us = 50u64;
    loop {
        match ds.begin_write() {
            Ok(tx) => return Ok(tx),
            Err(rena_storage::StorageError::WriteConflict) if waited_us < BUDGET_US => {
                std::thread::sleep(std::time::Duration::from_micros(step_us));
                waited_us += step_us;
                step_us = (step_us * 2).min(MAX_STEP_US);
            }
            Err(e) => return Err(storage_query_error(e)),
        }
    }
}

/// GSP 直写入口（并发竞争或小批走写门外预编码，无竞争大批直走 `insert_batch` 零中间分配）
pub fn execute_direct_insert_quads<D: Dataset>(
    ds: &D,
    create_graph: Option<&NamedNode>,
    quads: &[Quad],
) -> Result<(), QueryError> {
    if let Some(nn) = create_graph {
        reject_reserved_lo_graph_iri(&nn.0)?;
    }
    reject_reserved_lo_quads(quads)?;
    if create_graph.is_none() && quads.is_empty() {
        return Ok(());
    }
    let use_prepared = !quads.is_empty() && (quads.len() <= 256 || ds.is_write_gate_busy());
    let prepared = if use_prepared {
        Some(
            ds.prepare_write_batch(rena_storage::GraphTarget::PreserveQuadGraph, &[], quads)
                .map_err(storage_query_error)?,
        )
    } else {
        None
    };
    let mut tx = begin_write_backoff(ds)?;
    if let Some(nn) = create_graph {
        tx.create_graph(nn).map_err(storage_query_error)?;
    }
    if !quads.is_empty() {
        let handled = match &prepared {
            Some(prep) => tx.apply_prepared_batch(prep).map_err(storage_query_error)?,
            None => false,
        };
        if !handled {
            tx.insert_batch(quads).map_err(storage_query_error)?;
        }
    }
    tx.commit().map_err(storage_query_error)
}

/// 固定目标图 GSP 直写入口（并发竞争或小批走写门外预编码，无竞争大批直走 `insert_batch_in_graph` 零中间分配）
pub fn execute_direct_insert_quads_in_graph<D: Dataset>(
    ds: &D,
    target_graph: Option<&NamedNode>,
    create_graph: Option<&NamedNode>,
    quads: &[Quad],
) -> Result<(), QueryError> {
    if let Some(nn) = target_graph {
        reject_reserved_lo_graph_iri(&nn.0)?;
    }
    if let Some(nn) = create_graph {
        reject_reserved_lo_graph_iri(&nn.0)?;
    }
    reject_reserved_lo_quads(quads)?;
    if create_graph.is_none() && quads.is_empty() {
        return Ok(());
    }
    let use_prepared = !quads.is_empty() && (quads.len() <= 256 || ds.is_write_gate_busy());
    let prepared = if use_prepared {
        Some(
            ds.prepare_write_batch(
                rena_storage::GraphTarget::Fixed(target_graph.cloned()),
                &[],
                quads,
            )
            .map_err(storage_query_error)?,
        )
    } else {
        None
    };
    let mut tx = begin_write_backoff(ds)?;
    if let Some(nn) = create_graph {
        tx.create_graph(nn).map_err(storage_query_error)?;
    }
    if !quads.is_empty() {
        let handled = match &prepared {
            Some(prep) => tx.apply_prepared_batch(prep).map_err(storage_query_error)?,
            None => false,
        };
        if !handled {
            tx.insert_batch_in_graph(target_graph, quads)
                .map_err(storage_query_error)?;
        }
    }
    tx.commit().map_err(storage_query_error)
}

const LO_RESERVED_GRAPH_PREFIX: &str = "urn:rena:lo:";

fn is_reserved_lo_graph_iri(iri: &str) -> bool {
    iri.starts_with(LO_RESERVED_GRAPH_PREFIX)
}

fn reject_reserved_lo_graph_iri(iri: &str) -> Result<(), QueryError> {
    if is_reserved_lo_graph_iri(iri) {
        return Err(QueryError::Eval(format!(
            "forbidden mutation of reserved Living Ontology system graph: {iri}"
        )));
    }
    Ok(())
}

fn reject_reserved_lo_quads(quads: &[Quad]) -> Result<(), QueryError> {
    for q in quads {
        if let Some(g) = &q.g {
            reject_reserved_lo_graph_iri(&g.0)?;
        }
    }
    Ok(())
}

/// 编辑应用 + hook + commit（write_quads/write_quads_validated 公共尾段）
fn apply_edits(
    mut tx: Box<dyn WriteTx + '_>,
    del: &[Quad],
    ins: &[Quad],
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    reject_reserved_lo_quads(del)?;
    reject_reserved_lo_quads(ins)?;
    for q in del {
        // insert/remove 返回值 bool（false=未变化）有意丢弃：INSERT 已存在/DELETE 不存在 =
        // 幂等 no-op（SPARQL 1.1 §3.1.1/3.1.2），delete_data_removes_only_target 锁定
        tx.remove(q).map_err(|e| QueryError::Eval(e.to_string()))?;
    }
    if !ins.is_empty() {
        tx.insert_batch(ins)
            .map_err(|e| QueryError::Eval(e.to_string()))?;
    }
    hook(&mut *tx, del, ins)?;
    tx.commit().map_err(|e| QueryError::Eval(e.to_string()))
}

fn apply_edits_typed_prepared<T: WriteTx>(
    mut tx: Box<T>,
    prepared: Option<&rena_storage::PreparedWriteBatch>,
    del: &[Quad],
    ins: &[Quad],
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    reject_reserved_lo_quads(del)?;
    reject_reserved_lo_quads(ins)?;
    let handled = match prepared {
        Some(prep) => tx
            .apply_prepared_batch(prep)
            .map_err(|e| QueryError::Eval(e.to_string()))?,
        None => false,
    };
    if !handled {
        for q in del {
            tx.remove(q).map_err(|e| QueryError::Eval(e.to_string()))?;
        }
        if !ins.is_empty() {
            tx.insert_batch(ins)
                .map_err(|e| QueryError::Eval(e.to_string()))?;
        }
    }
    hook(&mut *tx, del, ins)?;
    tx.commit().map_err(|e| QueryError::Eval(e.to_string()))
}

/// Modify 编辑集物化（批 AT 公开面——批 AN 过渡裁决一的归口清偿）：
/// ①WHERE 全量物化（含 prebound 参数预绑定代入）→ ②按行实例化 delete/insert
/// 模板 → 返回 `(del, ins)` quad 集，**不落图**——调用方以「编辑集先收集」
/// 形态自行校验/审计/上限控制后应用（rena-action 行为层管线消费位）。
///
/// - 与 `execute_operation` 的 Modify 臂**逐字同构**（公共内函数
///   `modify_edits_inner` 单源——含 USING/WITH 数据集语义与 INSERT bnode
///   行级 fresh（`__upd_` 前缀，update.rs 既有命名域））；
/// - `prebound` = 初始绑定（行为层参数 `?param` → Term）：经代数级变量替换
///   `substitute_prebound` 代入（批 N ADR-N2' 同机制——种子变量全模式替换为
///   常量 + Extend 常量回填使结果行携带参数值，模板按行实例化时可见）；
///   非空时先过 `lint_prebound_query` 形态 lint（MINUS/VALUES/SERVICE 等
///   代入机制不支持面 fail-closed 拒绝，已知边界见 substitute_prebound 注释）；
///   空 = 与既有 Modify 臂完全一致（零 prebound 面）；
/// - 运行期未绑定变量语义 = Jena/SPARQL §3.1.3：该 quad **静默跳过**
///   （instantiate_row 既有行为——OPTIONAL 缺席变量等；调用方审计面须知）。
#[allow(clippy::too_many_arguments)]
pub fn materialize_modify_edits<D: Dataset>(
    ds: &D,
    with: Option<&str>,
    delete: &[QuadPat],
    insert: &[QuadPat],
    where_pattern: &GroupGraphPattern,
    using: &[String],
    using_named: &[String],
    prebound: &Bindings,
) -> Result<(Vec<Quad>, Vec<Quad>), QueryError> {
    modify_edits_inner(
        ds,
        with,
        delete,
        insert,
        where_pattern,
        using,
        using_named,
        prebound,
        0,
    )
    .map(MaterializedEdits::into_quads)
}

/// 批 BZ（ADR-BZ4 修订）：DELETE WHERE 编辑集物化公开面——模板即 WHERE 模式
/// （quads_to_pattern 单源），经 modify_edits_inner 与 Modify 臂逐字同构
/// （delete-only 形态：with/using 空、prebound 空、op_seq 0——delete 侧
/// instantiate_row fresh=false 不消费序号，与 execute_operation DeleteWhere
/// 臂输出逐字一致）。调用方以「编辑集先收集」形态自行事务编排（rena-fuseki
/// 迁移执行器消费位）。Update 的 DeleteWhere 分支还复核实际读版本。
pub fn materialize_delete_where_edits<D: Dataset>(
    ds: &D,
    quads: &[QuadPat],
) -> Result<(Vec<Quad>, Vec<Quad>), QueryError> {
    delete_where_edits(ds, quads).map(MaterializedEdits::into_quads)
}

fn delete_where_edits<D: Dataset>(
    ds: &D,
    quads: &[QuadPat],
) -> Result<MaterializedEdits, QueryError> {
    let pattern = quads_to_pattern(quads);
    modify_edits_inner(
        ds,
        None,
        quads,
        &[],
        &pattern,
        &[],
        &[],
        &Bindings::new(),
        0,
    )
}

struct MaterializedEdits {
    deletes: Vec<Quad>,
    inserts: Vec<Quad>,
    read_txid: Option<u64>,
}

impl MaterializedEdits {
    fn into_quads(self) -> (Vec<Quad>, Vec<Quad>) {
        (self.deletes, self.inserts)
    }
}

/// Modify 三段式前两段公共内函数（op_seq 仅作 bnode fresh 标签可读性后缀——
/// 公开面恒 0，行为层 fresh 唯一性由 BNODE_FRESH_SEQ 全局计数器保证）
#[allow(clippy::too_many_arguments)]
fn modify_edits_inner<D: Dataset>(
    ds: &D,
    with: Option<&str>,
    delete: &[QuadPat],
    insert: &[QuadPat],
    where_pattern: &GroupGraphPattern,
    using: &[String],
    using_named: &[String],
    prebound: &Bindings,
    op_seq: u64,
) -> Result<MaterializedEdits, QueryError> {
    // ①WHERE 全量物化并保留本次读取的坐标。
    let (rows, read_txid) = eval_where(ds, where_pattern, using, using_named, with, prebound)?;
    // WITH 活动图套用模板（USING 不影响模板目标，ADR-E6）
    let eff_delete = apply_active_graph(delete, with);
    let eff_insert = apply_active_graph(insert, with);
    // ②按行实例化模板
    let mut del = Vec::new();
    let mut ins = Vec::new();
    for (row_seq, row) in rows.iter().enumerate() {
        instantiate_row(&eff_delete, row, false, op_seq, row_seq as u64, &mut del);
        instantiate_row(&eff_insert, row, true, op_seq, row_seq as u64, &mut ins);
    }
    Ok(MaterializedEdits {
        deletes: del,
        inserts: ins,
        read_txid,
    })
}

/// WHERE 全量物化（ADR-E3 第一步）。
///
/// WITH/USING 数据集子句（批 J T3 重写，ADR-J5 同族）：WITH <g> 保持 GRAPH <g>
/// 外裹重写（ADR-E6：仅默认图重定向，内层显式 GRAPH 仍命中存储命名图——
/// delete-with-06 "GRAPH overrides WITH" 锚）；USING/USING NAMED 改为合成查询
/// dataset 子句（FROM/FROM NAMED 同构）走引擎数据集 override——单 USING = 默认图
/// 替换、多 USING = 默认图并集、USING NAMED = 命名图集替换（SPARQL 1.1 §19.4：
/// 数据集完全由 USING 子句定义，内层显式 GRAPH 不命中被排除图——
/// delete-using-02a/06a "GRAPH does not override USING" 锚）；WITH 与 USING 共存
/// 时 USING 胜出（SPARQL 1.1 Update §3.1.3：USING/USING NAMED 存在时 WITH 在
/// WHERE 求值中被忽略，T3 双审 B I-1 修正——原「WITH 优先」背书与规范相悖）——
/// WITH 仅经 apply_active_graph 定 INSERT/DELETE 模板目标（无 GRAPH 时默认图，
/// 不受 USING 影响；spq_j_with_using_coexist 锚）。
///
/// 批 AT：新增 `prebound` 初始绑定参数（materialize_modify_edits 消费——行为层
/// 参数预绑定注入 WHERE 求值）。空 = 既有行为逐字不变（execute_algebra 默认
/// 配置）；非空 = 代数级代入执行（substitute_prebound，含 prebound 形态 lint
/// fail-closed——代入机制不支持面（MINUS/VALUES/SERVICE 等）显式拒绝，
/// 不静默降级，批 N ADR-N2' 同纪律）。
fn eval_where<D: Dataset>(
    ds: &D,
    pattern: &GroupGraphPattern,
    using: &[String],
    using_named: &[String],
    with: Option<&str>,
    prebound: &Bindings,
) -> Result<(Vec<Bindings>, Option<u64>), QueryError> {
    // 分支顺序 = 规范优先级（T3 双审 B I-1）：USING/USING NAMED 存在时 WITH 对
    // WHERE 求值无效（§3.1.3）——USING 先判合成数据集 override；WITH 仅在无
    // USING 时作默认图读面重定向（algebra 层 GRAPH <g> 外裹）；模板目标始终 WITH
    // （apply_active_graph，不受 USING 影响）
    let use_dataset = !using.is_empty() || !using_named.is_empty();
    let dataset = if use_dataset {
        // 批 J T3：USING → FROM / USING NAMED → FROM NAMED 合成（查询侧数据集
        // override 同一通路，execute_algebra_full 读 alg.dataset 生效，ADR-J5）
        crate::ast::DatasetClause {
            default: using.to_vec(),
            named: using_named.to_vec(),
        }
    } else {
        crate::ast::DatasetClause::default()
    };
    let with_graph = if use_dataset { None } else { with };
    // 批 K T4 深审 C-1：借用翻译零克隆（原三分支 pattern.clone() = AST derive
    // Clone 递归——深链经 /update 端点远程栈溢出，深审探针实测 debug 2MB
    // 2000 链崩 / release 7000 链崩，查询侧从不克隆 AST 故单此一面）；
    // 无修饰器 `SELECT *` 语义由 translate_update_where 内联等价构造
    let alg = crate::algebra::translate_update_where(pattern, &dataset, with_graph)?;
    let mut cfg = crate::exec::ExecConfig::default();
    if !prebound.is_empty() {
        // prebound 形态 lint（代入机制合法形态集——rena-sparql 落点，无 SHACL
        // 类型依赖）：MINUS 双臂共享变量代入丢失/VALUES 绑定位不代入/SERVICE
        // mock 面/子查询投影缺 prebound 变量/BIND·AS 重绑定 → 拒绝
        let keys: std::collections::HashSet<String> = prebound.keys().cloned().collect();
        crate::exec::prebound::lint_prebound_query(&alg.pattern, &keys)
            .map_err(QueryError::Unsupported)?;
        cfg.prebound = Some(prebound.clone());
    }
    let graph = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    let read_txid = rena_storage::Graph::snapshot_txid(&graph);
    let rows = crate::exec::execute_algebra_on_graph(&graph, &alg, &cfg)?;
    Ok((rows, read_txid))
}

/// WITH <g> 活动图套用：模板中无 GRAPH 限定的三元组落入 g（SPARQL 1.1 §3.1.3 WITH 语义）
fn apply_active_graph(quads: &[QuadPat], with: Option<&str>) -> Vec<QuadPat> {
    match with {
        None => quads.to_vec(),
        Some(g) => quads
            .iter()
            .map(|qp| QuadPat {
                g: qp.g.clone().or_else(|| Some(TermPat::Iri(g.to_string()))),
                triple: qp.triple.clone(),
            })
            .collect(),
    }
}

/// 清洗并标准化 fresh bnode 后缀片段：去除 `_:`，保留 `PN_CHARS`，非法字符规范为 `_`。
fn sanitize_bnode_fragment(label: &str) -> String {
    let stripped = label.strip_prefix("_:").unwrap_or(label);
    if stripped.is_empty() {
        return "b".to_string();
    }
    stripped
        .chars()
        .map(|c| {
            if crate::parser::is_pn_chars(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// fresh bnode 标签（I4 + Issue #107）：`bupd_{全局序号}_{op_seq}_{row_seq}_{原标签}`——
/// 避开 SPARQL 输入 `__` 保留命名空间并保证无 `_:` 前缀且全字符合法 `BLANK_NODE_LABEL`，
/// 导出 N-Quads/Turtle 可直接回喂 `INSERT DATA` 往返；全局原子计数器保证跨请求唯一。
fn fresh_bnode_label(op_seq: u64, row_seq: u64, label: &str) -> String {
    let seq = BNODE_FRESH_SEQ.fetch_add(1, Ordering::Relaxed);
    let clean = sanitize_bnode_fragment(label);
    format!("bupd_{seq}_{op_seq}_{row_seq}_{clean}")
}

/// INSERT DATA bnode fresh 化（C2）：同操作内同标签共享同一 fresh bnode
/// （insert-data-same-bnode 语义保留）；DELETE DATA bnode 解析期已拒绝，此处不会遇到
/// 批 BZ（ADR-BZ4 修订）：INSERT/DELETE DATA 数据块编辑物化公开面——
/// instantiate_ground + 可选 bnode fresh 化单源。freshen=true（INSERT DATA）
/// 时单调用内同标签共享同一 fresh bnode（insert-data-same-bnode 语义保留，
/// C2/ADR-E3）；全局计数器保证跨调用唯一（I4）。execute_operation 双臂与
/// rena-fuseki 迁移执行器（影子物化）同消费——fresh 化只发生一次（影子
/// 阶段），净编辑集落真实库时不再二次 fresh。
pub fn materialize_ground_data(quads: &[QuadPat], freshen: bool) -> Result<Vec<Quad>, QueryError> {
    let ground = instantiate_ground_ex(quads, freshen)?;
    if !freshen {
        return Ok(ground);
    }
    let mut label_map: HashMap<String, String> = HashMap::new();
    Ok(ground
        .into_iter()
        .map(|q| Quad {
            s: freshen_data_bnode(q.s, &mut label_map),
            o: freshen_data_bnode(q.o, &mut label_map),
            ..q
        })
        .collect())
}

fn term_has_bnode(t: &Term) -> bool {
    match t {
        Term::BlankNode(_) => true,
        Term::Triple(tt) => term_has_bnode(tt.s()) || term_has_bnode(tt.o()),
        _ => false,
    }
}

/// 就地 fresh 化 `Quad` 切片中的 BlankNode（对齐 INSERT DATA 同操作内同标签共享 fresh 语义；
/// 若切片内无任何 BlankNode 则 O(n) 扫描后零分配返回）。
pub fn freshen_quads_bnodes_in_place(quads: &mut [Quad], op_seq: u64) {
    if !quads
        .iter()
        .any(|q| term_has_bnode(&q.s) || term_has_bnode(&q.o))
    {
        return;
    }
    let mut label_map: HashMap<String, String> = HashMap::new();
    for q in quads {
        if term_has_bnode(&q.s) {
            let s = std::mem::replace(&mut q.s, Term::BlankNode(String::new()));
            q.s = freshen_data_bnode_with_op(s, op_seq, &mut label_map);
        }
        if term_has_bnode(&q.o) {
            let o = std::mem::replace(&mut q.o, Term::BlankNode(String::new()));
            q.o = freshen_data_bnode_with_op(o, op_seq, &mut label_map);
        }
    }
}

fn freshen_data_bnode(t: Term, label_map: &mut HashMap<String, String>) -> Term {
    freshen_data_bnode_with_op(t, 0, label_map)
}

fn freshen_data_bnode_with_op(
    t: Term,
    op_seq: u64,
    label_map: &mut HashMap<String, String>,
) -> Term {
    match t {
        Term::BlankNode(b) => {
            let fresh = label_map
                .entry(b.clone())
                .or_insert_with(|| fresh_bnode_label(op_seq, 0, &b));
            Term::BlankNode(fresh.clone())
        }
        Term::Triple(tt) => {
            Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                freshen_data_bnode_with_op(tt.s().clone(), op_seq, label_map),
                tt.p.clone(),
                freshen_data_bnode_with_op(tt.o().clone(), op_seq, label_map),
            )))
        }
        other => other,
    }
}

/// DELETE WHERE 模板 → 组模式（默认图三元组 → Bgp；GRAPH 段按同图分组合并 → Graph 算子）
fn quads_to_pattern(quads: &[QuadPat]) -> GroupGraphPattern {
    let mut default_pats: Vec<TriplePat> = Vec::new();
    let mut graph_segs: Vec<(TermPat, Vec<TriplePat>)> = Vec::new();
    for qp in quads {
        match &qp.g {
            None => default_pats.push(qp.triple.clone()),
            Some(g) => {
                if let Some((_, pats)) = graph_segs.iter_mut().find(|(eg, _)| eg == g) {
                    pats.push(qp.triple.clone());
                } else {
                    graph_segs.push((g.clone(), vec![qp.triple.clone()]));
                }
            }
        }
    }
    let mut parts: Vec<GroupGraphPattern> = Vec::new();
    if !default_pats.is_empty() {
        parts.push(GroupGraphPattern::Bgp(default_pats));
    }
    for (g, pats) in graph_segs {
        let graph = match &g {
            TermPat::Iri(s) => GraphRef::Named(s.clone()),
            TermPat::Var(v) => GraphRef::Variable(v.clone()),
            _ => continue, // bnode/字面量图名非法：跳过本段（实例化侧同样跳过，ADR-E3）
        };
        parts.push(GroupGraphPattern::Graph {
            graph,
            inner: Box::new(GroupGraphPattern::Bgp(pats)),
        });
    }
    match parts.len() {
        0 => GroupGraphPattern::Bgp(vec![]),
        1 => parts.pop().expect("len == 1"),
        _ => GroupGraphPattern::Sequence(parts),
    }
}

/// 数据块（INSERT DATA/DELETE DATA）实例化：解析期已校验全 ground；
/// INSERT DATA 支持 ground 级 `TermPat::Reified`（展开为 `rdf:reifies` + ground triple term），
/// 且 bnode 由调用方再经 freshen_data_bnode 操作级 fresh 化（insert-data-same-bnode，C2/I4）
fn instantiate_ground_ex(quads: &[QuadPat], allow_reified: bool) -> Result<Vec<Quad>, QueryError> {
    let mut out = Vec::with_capacity(quads.len());
    let mut reif_seq = 0usize;
    for qp in quads {
        let g = match &qp.g {
            None => None,
            Some(TermPat::Iri(g)) => Some(NamedNode::new(g.clone())),
            Some(other) => {
                return Err(QueryError::Eval(format!(
                    "non-IRI graph in DATA: {other:?}"
                )))
            }
        };
        let mut extra = Vec::new();
        let s = ground_term_ex(
            &qp.triple.s,
            g.as_ref(),
            &mut extra,
            &mut reif_seq,
            allow_reified,
        )?;
        let p = ground_predicate(&qp.triple.p)?;
        let o = ground_term_ex(
            &qp.triple.o,
            g.as_ref(),
            &mut extra,
            &mut reif_seq,
            allow_reified,
        )?;
        out.push(Quad { g, s, p, o });
        out.extend(extra);
    }
    Ok(out)
}

fn term_pat_has_var(t: &TermPat) -> bool {
    match t {
        TermPat::Var(_) => true,
        TermPat::TripleTerm(tt) => {
            term_pat_has_var(&tt.s) || term_pat_has_var(&tt.p) || term_pat_has_var(&tt.o)
        }
        TermPat::Reified(m) => {
            term_pat_has_var(&m.s)
                || term_pat_has_var(&m.p)
                || term_pat_has_var(&m.o)
                || m.trail.iter().any(|tr| match tr {
                    crate::ast::ReifiedTrail::Reifier(r) => term_pat_has_var(r),
                    crate::ast::ReifiedTrail::Block(pats) => pats.iter().any(|bp| {
                        let s_var = match &bp.s {
                            TermPat::Var(v) => !v.starts_with("__rena_blk_"),
                            other => term_pat_has_var(other),
                        };
                        let p_var = !matches!(bp.p, PredicatePat::Iri(_));
                        s_var || p_var || term_pat_has_var(&bp.o)
                    }),
                })
        }
        _ => false,
    }
}

fn ground_term_ex(
    t: &TermPat,
    g: Option<&NamedNode>,
    extra: &mut Vec<Quad>,
    reif_seq: &mut usize,
    allow_reified: bool,
) -> Result<Term, QueryError> {
    match t {
        TermPat::Iri(s) => Ok(Term::NamedNode(NamedNode::new(s.clone()))),
        TermPat::Literal(lex, dt, lang, dir) => Ok(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::BlankNode(b) => Ok(Term::BlankNode(b.clone())),
        TermPat::TripleTerm(tt) => Ok(Term::Triple(std::sync::Arc::new(
            rena_rdf::triple_term::TripleTerm::new(
                ground_term_ex(&tt.s, g, extra, reif_seq, allow_reified)?,
                rena_rdf::term::NamedNode::new(match &tt.p {
                    TermPat::Iri(i) => i.clone(),
                    TermPat::Var(v) => {
                        return Err(QueryError::Unsupported(format!(
                            "variable ?{v} in ground triple term"
                        )))
                    }
                    _ => return Err(QueryError::Eval("triple term predicate must be IRI".into())),
                }),
                ground_term_ex(&tt.o, g, extra, reif_seq, allow_reified)?,
            ),
        ))),
        TermPat::Var(v) => Err(QueryError::Eval(format!("variable ?{v} in ground data"))),
        TermPat::Reified(m) => {
            if !allow_reified {
                return Err(QueryError::Unsupported(
                    "reified triple in DELETE DATA is not supported".into(),
                ));
            }
            if term_pat_has_var(t) {
                return Err(QueryError::Unsupported(
                    "non-ground variable in INSERT DATA reified triple".into(),
                ));
            }
            let ms = ground_term_ex(&m.s, g, extra, reif_seq, allow_reified)?;
            let mp = match &m.p {
                TermPat::Iri(i) => NamedNode::new(i.clone()),
                _ => {
                    return Err(QueryError::Unsupported(
                        "non-IRI predicate in INSERT DATA reified triple".into(),
                    ))
                }
            };
            let mo = ground_term_ex(&m.o, g, extra, reif_seq, allow_reified)?;
            let tt = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                ms, mp, mo,
            )));
            let reifies_pred = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
            let mut primary: Option<Term> = None;
            let mut recent: Option<Term> = None;
            for tr in &m.trail {
                match tr {
                    crate::ast::ReifiedTrail::Reifier(r_pat) => {
                        let r = ground_term_ex(r_pat, g, extra, reif_seq, allow_reified)?;
                        extra.push(Quad {
                            g: g.cloned(),
                            s: r.clone(),
                            p: reifies_pred.clone(),
                            o: tt.clone(),
                        });
                        if primary.is_none() {
                            primary = Some(r.clone());
                        }
                        recent = Some(r);
                    }
                    crate::ast::ReifiedTrail::Block(pats) => {
                        let host = match recent.take() {
                            Some(r) => r,
                            None => {
                                let seq = BNODE_FRESH_SEQ.fetch_add(1, Ordering::Relaxed);
                                let label = format!("bupd_data_reif_{seq}_{}", *reif_seq);
                                *reif_seq += 1;
                                let r = Term::BlankNode(label);
                                extra.push(Quad {
                                    g: g.cloned(),
                                    s: r.clone(),
                                    p: reifies_pred.clone(),
                                    o: tt.clone(),
                                });
                                if primary.is_none() {
                                    primary = Some(r.clone());
                                }
                                r
                            }
                        };
                        for bp in pats {
                            let bs = match &bp.s {
                                TermPat::Var(v) if v.starts_with("__rena_blk_") => host.clone(),
                                other => ground_term_ex(other, g, extra, reif_seq, allow_reified)?,
                            };
                            let bp_pred = ground_predicate(&bp.p)?;
                            let bo = ground_term_ex(&bp.o, g, extra, reif_seq, allow_reified)?;
                            extra.push(Quad {
                                g: g.cloned(),
                                s: bs,
                                p: bp_pred,
                                o: bo,
                            });
                        }
                    }
                }
            }
            match primary {
                Some(r) => Ok(r),
                None => {
                    let seq = BNODE_FRESH_SEQ.fetch_add(1, Ordering::Relaxed);
                    let label = format!("bupd_data_reif_{seq}_{}", *reif_seq);
                    *reif_seq += 1;
                    let r = Term::BlankNode(label);
                    extra.push(Quad {
                        g: g.cloned(),
                        s: r.clone(),
                        p: reifies_pred,
                        o: tt,
                    });
                    Ok(r)
                }
            }
        }
    }
}

fn ground_predicate(p: &PredicatePat) -> Result<NamedNode, QueryError> {
    match p {
        PredicatePat::Iri(s) => Ok(NamedNode::new(s.clone())),
        _ => Err(QueryError::Eval("non-IRI predicate in ground data".into())),
    }
}

/// 模板按绑定行实例化（SPARQL 1.1 §3.1.3，ADR-E3）：
/// 含未绑定变量的三元组静默跳过；INSERT bnode 行级+操作级+跨请求 fresh（I4）；
/// GRAPH ?g/谓语须实例化为 IRI 否则跳过。
/// （DELETE 侧 bnode 解析期已 Parse 拒绝（C2），delete 模板此处不产 bnode。）
///
/// 谓语变量占位 `Path(Iri("?v"))`（批 E T5 修复）：行内绑定为 IRI → 实例化
/// （spec §3.1.3 本义，delete#dawg-delete-01..07 模板含 ?s ?p ?o +
/// basic-update#insert-where-same-bnode 系列背书）；
/// 未绑定/绑定非 IRI → 跳过（spec 语义）；真属性路径作模板谓语非法 → 跳过。
fn instantiate_row(
    quads: &[QuadPat],
    row: &Bindings,
    is_insert: bool,
    op_seq: u64,
    row_seq: u64,
    out: &mut Vec<Quad>,
) {
    let mut bnode_map: HashMap<String, String> = HashMap::new();
    for qp in quads {
        let g = match &qp.g {
            None => None,
            Some(TermPat::Iri(g)) => Some(NamedNode::new(g.clone())),
            Some(TermPat::Var(v)) => match row.get(v) {
                Some(Term::NamedNode(n)) => Some(n.clone()),
                _ => continue, // 图变量未绑定/绑定非 IRI → 跳过
            },
            Some(_) => continue, // bnode/字面量图名非法 → 跳过
        };
        let p = match &qp.triple.p {
            PredicatePat::Iri(s) => NamedNode::new(s.clone()),
            // 变量谓语占位：绑定 IRI 实例化；未绑定/非 IRI 跳过
            PredicatePat::Path(PathExpr::Iri(v)) if v.starts_with('?') => match row.get(&v[1..]) {
                Some(Term::NamedNode(n)) => n.clone(),
                _ => continue,
            },
            _ => continue, // 真属性路径模板谓语非法 → 跳过
        };
        // 批 Q1（ADR-Q3）：模板位 Reified → fresh reifier + reifies 展开侧通道
        let mut extra: Vec<Quad> = Vec::new();
        let Some(s) = bind_template_term_ex(
            &qp.triple.s,
            row,
            is_insert,
            op_seq,
            row_seq,
            &mut bnode_map,
            g.clone(),
            &mut extra,
        ) else {
            continue;
        };
        let Some(o) = bind_template_term_ex(
            &qp.triple.o,
            row,
            is_insert,
            op_seq,
            row_seq,
            &mut bnode_map,
            g.clone(),
            &mut extra,
        ) else {
            continue;
        };
        out.push(Quad {
            g: g.clone(),
            s,
            p,
            o,
        });
        out.extend(extra);
    }
}

/// 模板项实例化：Var 查绑定（未绑定 → None 跳过）；INSERT bnode → fresh
/// （`__upd_{全局序号}_{op_seq}_{row_seq}_{标签}`：同操作同行同标签共享，跨行/跨操作/
/// 跨请求不同（I4 全局计数器），W3C insert-where-same-bnode 裁定）；
/// DELETE bnode → None（防御分支：解析期已 Parse 拒绝（C2），正常不可达）
/// 批 Q1：扩展实例化（extra = Reified reifies 展开；g 供展开 quad 归图）
#[allow(clippy::too_many_arguments)]
fn bind_template_term_ex(
    t: &TermPat,
    row: &Bindings,
    is_insert: bool,
    op_seq: u64,
    row_seq: u64,
    bnode_map: &mut HashMap<String, String>,
    g: Option<rena_rdf::term::NamedNode>,
    extra: &mut Vec<Quad>,
) -> Option<Term> {
    match t {
        TermPat::Iri(s) => Some(Term::NamedNode(NamedNode::new(s.clone()))),
        TermPat::Literal(lex, dt, lang, dir) => Some(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::Var(v) => row.get(v).cloned(),
        TermPat::BlankNode(b) => {
            if is_insert {
                let fresh = bnode_map
                    .entry(b.clone())
                    .or_insert_with(|| fresh_bnode_label(op_seq, row_seq, b));
                Some(Term::BlankNode(fresh.clone()))
            } else {
                None
            }
        }
        // 批 Q1：triple term 模板项三员递归实例化
        // 批 Q1b T4：谓语可变量（`<<( ?s ?p ?o )>>` 模板——行绑定解析须 IRI，
        // update-2 模板 annotation 约束 `<<( ?s ?p ?o )>>` 锚；与 Reified 臂
        // 谓语变量口径一致，Q1-T4「两处同步修」纪律延伸）
        TermPat::TripleTerm(tt) => Some(Term::Triple(std::sync::Arc::new(
            rena_rdf::triple_term::TripleTerm::new(
                bind_template_term_ex(
                    &tt.s,
                    row,
                    is_insert,
                    op_seq,
                    row_seq,
                    bnode_map,
                    g.clone(),
                    extra,
                )?,
                match &tt.p {
                    TermPat::Iri(i) => NamedNode::new(i.clone()),
                    TermPat::Var(v) => match row.get(v) {
                        Some(Term::NamedNode(n)) => n.clone(),
                        _ => return None,
                    },
                    _ => return None,
                },
                bind_template_term_ex(
                    &tt.o,
                    row,
                    is_insert,
                    op_seq,
                    row_seq,
                    bnode_map,
                    g.clone(),
                    extra,
                )?,
            ),
        ))),
        // 批 Q1（ADR-Q3）：每解 fresh reifier + reifies 展开入 extra（update-1 锚）
        TermPat::Reified(m) => {
            let ms = bind_template_term_ex(
                &m.s,
                row,
                is_insert,
                op_seq,
                row_seq,
                bnode_map,
                g.clone(),
                extra,
            )?;
            // 谓语可变量（update-1 形态 `<< ?s ?p ?o >>`——行绑定解析；须 IRI）
            let mp = match &m.p {
                TermPat::Iri(i) => NamedNode::new(i.clone()),
                TermPat::Var(v) => match row.get(v) {
                    Some(Term::NamedNode(n)) => n.clone(),
                    _ => return None,
                },
                _ => return None,
            };
            let mo = bind_template_term_ex(
                &m.o,
                row,
                is_insert,
                op_seq,
                row_seq,
                bnode_map,
                g.clone(),
                extra,
            )?;
            let seq = BNODE_FRESH_SEQ.fetch_add(1, Ordering::Relaxed);
            let reifier = Term::BlankNode(format!(
                "bupd_reif_{seq}_{op_seq}_{row_seq}_{}",
                extra.len()
            ));
            extra.push(Quad {
                g: g.clone(),
                s: reifier.clone(),
                p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
                o: Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                    ms, mp, mo,
                ))),
            });
            Some(reifier)
        }
    }
}

// ---------------------------------------------------------------------------
// 图管理操作（批 E T3，ADR-E4：红线 4 下一切图操作在 quad 级 insert/remove 上组合；
// v1 图隐式存在——CLEAR/DROP/CREATE 对不存在图天然幂等成功（`_silent` 保留语义位）；
// C3：COPY/MOVE/ADD 源图读空（不存在或空图，v1 无图注册表不可区分）→ 整体 no-op
// 含非 SILENT（spec 非 SILENT 源图不存在应报错——偏差登记 ADR-E4 + Debt #11））
// ---------------------------------------------------------------------------

/// CLEAR/DROP：目标图全部 quad 逐条 remove（DROP ≈ CLEAR 偏差见 ADR-E4）
pub(crate) fn storage_query_error(e: rena_storage::StorageError) -> QueryError {
    match e {
        rena_storage::StorageError::Unsupported => {
            QueryError::Unsupported("named graph inventory mutation unavailable".into())
        }
        rena_storage::StorageError::WriteOutcomeUncertain(msg) => {
            QueryError::WriteOutcomeUncertain(msg)
        }
        other => QueryError::Eval(other.to_string()),
    }
}

fn ref_exists<G: Graph>(g: &G, r: &GraphRefLit) -> bool {
    match r {
        GraphRefLit::Default => true,
        GraphRefLit::Graph(iri) => g.named_graphs().any(|n| n.0 == *iri),
    }
}

fn clear_graph<D: Dataset>(
    ds: &D,
    target: &GraphTarget,
    silent: bool,
    drop: bool,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    let mut tx = begin_write_backoff(ds)?;
    let g = ds.default_graph().map_err(storage_query_error)?;
    if !matches!(target, GraphTarget::Default) && !g.has_named_graph_registry() {
        return Err(QueryError::Unsupported(
            "named graph inventory unavailable".into(),
        ));
    }
    if let GraphTarget::Graph(iri) = target {
        reject_reserved_lo_graph_iri(iri)?;
        if !g.named_graphs().any(|n| n.0 == *iri) {
            if silent {
                return Ok(());
            }
            return Err(QueryError::Eval(format!("graph does not exist: {iri}")));
        }
    }
    let del: Vec<_> = read_target_quads(&g, target)
        .into_iter()
        .filter(|q| q.g.as_ref().is_none_or(|g| !is_reserved_lo_graph_iri(&g.0)))
        .collect();
    for q in &del {
        tx.remove(q).map_err(storage_query_error)?;
    }
    if drop {
        let names: Vec<_> = match target {
            GraphTarget::Graph(iri) => vec![NamedNode::new(iri.clone())],
            GraphTarget::Named | GraphTarget::All => g
                .named_graphs()
                .filter(|n| !is_reserved_lo_graph_iri(&n.0))
                .collect(),
            GraphTarget::Default => vec![],
        };
        for name in names {
            tx.drop_graph(&name).map_err(storage_query_error)?;
        }
    }
    hook(&mut *tx, &del, &[])?;
    tx.commit().map_err(storage_query_error)
}

fn copy_impl<D: Dataset>(
    ds: &D,
    source: &GraphRefLit,
    dest: &GraphRefLit,
    replace: bool,
    silent: bool,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    transfer_graph(ds, source, dest, replace, false, silent, hook)
}
fn move_impl<D: Dataset>(
    ds: &D,
    source: &GraphRefLit,
    dest: &GraphRefLit,
    silent: bool,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    transfer_graph(ds, source, dest, true, true, silent, hook)
}
fn transfer_graph<D: Dataset>(
    ds: &D,
    source: &GraphRefLit,
    dest: &GraphRefLit,
    replace: bool,
    moving: bool,
    silent: bool,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    let mut tx = begin_write_backoff(ds)?;
    if let GraphRefLit::Graph(iri) = dest {
        reject_reserved_lo_graph_iri(iri)?;
    }
    if moving {
        if let GraphRefLit::Graph(iri) = source {
            reject_reserved_lo_graph_iri(iri)?;
        }
    }
    let g = ds.default_graph().map_err(storage_query_error)?;
    if (ref_graph_name(source).is_some() || ref_graph_name(dest).is_some())
        && !g.has_named_graph_registry()
    {
        return Err(QueryError::Unsupported(
            "named graph inventory unavailable".into(),
        ));
    }
    if !ref_exists(&g, source) {
        if silent {
            return Ok(());
        }
        return Err(QueryError::Eval("source graph does not exist".into()));
    }
    if ref_graph_name(source) == ref_graph_name(dest) {
        return Ok(());
    }
    let src = read_ref_quads(&g, source);
    let mut del = if replace {
        read_ref_quads(&g, dest)
    } else {
        vec![]
    };
    if moving {
        del.extend(src.iter().cloned());
    }
    for q in &del {
        tx.remove(q).map_err(storage_query_error)?;
    }
    if let Some(name) = ref_graph_name(dest) {
        tx.create_graph(&name).map_err(storage_query_error)?;
    }
    let ins: Vec<_> = src
        .iter()
        .map(|q| Quad {
            g: ref_graph_name(dest),
            s: q.s.clone(),
            p: q.p.clone(),
            o: q.o.clone(),
        })
        .collect();
    for q in &ins {
        tx.insert(q).map_err(storage_query_error)?;
    }
    if moving {
        if let Some(name) = ref_graph_name(source) {
            tx.drop_graph(&name).map_err(storage_query_error)?;
        }
    }
    hook(&mut *tx, &del, &ins)?;
    tx.commit().map_err(storage_query_error)
}

/// GraphOrDefault → quad.g 形态（Default=None；Graph=Some(NamedNode)）
fn ref_graph_name(r: &GraphRefLit) -> Option<NamedNode> {
    match r {
        GraphRefLit::Default => None,
        GraphRefLit::Graph(iri) => Some(NamedNode::new(iri.clone())),
    }
}

/// CLEAR/DROP 目标图 quad 读取：Default=quads(None,None,None)；Graph=quads_in_graph 点查；
/// Named= named_graphs 枚举 + quads_in_graph；All=Default+Named。
/// 注：quads_in_graph 未实现的引擎返回空（红线 4 能力探测优雅降级）——
/// 此类引擎上 CLEAR NAMED/ALL 退化为只清默认图，如实注释不伪造。
/// 全量物化 Vec<Quad>（CLEAR NAMED/ALL 为 O(目标图) 内存，Debt #5 同类，v1 接受；
/// 边删边迭代会失效且 hook 签名要 &[Quad]，物化不可避）。
fn read_target_quads<G: Graph>(g: &G, target: &GraphTarget) -> Vec<Quad> {
    match target {
        GraphTarget::Default => g.quads(None, None, None).collect(),
        GraphTarget::Graph(iri) => g
            .quads_in_graph(&NamedNode::new(iri.clone()), None, None, None)
            .collect(),
        GraphTarget::Named => g
            .named_graphs()
            .flat_map(|gn| g.quads_in_graph(&gn, None, None, None))
            .collect(),
        GraphTarget::All => {
            let mut out: Vec<Quad> = g.quads(None, None, None).collect();
            for gn in g.named_graphs() {
                out.extend(g.quads_in_graph(&gn, None, None, None));
            }
            out
        }
    }
}

/// COPY/MOVE/ADD 图源 quad 读取
fn read_ref_quads<G: Graph>(g: &G, r: &GraphRefLit) -> Vec<Quad> {
    match r {
        GraphRefLit::Default => g.quads(None, None, None).collect(),
        GraphRefLit::Graph(iri) => g
            .quads_in_graph(&NamedNode::new(iri.clone()), None, None, None)
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// LOAD（批 E T4，ADR-E5：v1 本地文件范围——file:// 前缀剥离或本地路径；
// http(s)/其他 scheme 远程 LOAD：非 SILENT → Unsupported（真实远程抓取是 v2，
// 对齐 ADR-D9 SERVICE 真实联邦先例；环境约束 NO_PROXY，测试链路零联网），
// SILENT → 成功 no-op（SPARQL 1.1 SILENT 语义：错误降级为成功）。
// 相对路径按进程 cwd 解析（协议层批 H 接入时以请求上下文重定向）。
// 安全面：v1 库级 API 不限制可 LOAD 路径——协议层（批 H /update 端点）必须做路径白名单/根目录限制。
// ---------------------------------------------------------------------------

fn load_impl<D: Dataset>(
    ds: &D,
    source: &str,
    dest: Option<&str>,
    silent: bool,
    hook: PostWriteHook<'_>,
) -> Result<(), QueryError> {
    let path = if let Some(rest) = source.strip_prefix("file://") {
        rest.to_string()
    } else if source.contains("://") {
        if silent {
            return Ok(());
        }
        return Err(QueryError::Unsupported(format!(
            "remote LOAD not supported in v1: {source}"
        )));
    } else {
        source.to_string()
    };
    // 全量读入 + Vec<Quad> 全量收集后写入（超大文件双倍物化，Debt #5 同类，v1 接受；
    // 先收集后写入同时保证 SILENT 全或无语义：解析失败零写入）。
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            if silent {
                return Ok(());
            }
            return Err(QueryError::Eval(format!("LOAD read {path}: {e}")));
        }
    };
    let Some(parser) = parser_for_path(&path) else {
        if silent {
            return Ok(());
        }
        return Err(QueryError::Unsupported(format!(
            "LOAD unknown format (by extension): {path}"
        )));
    };
    let dest_name = dest.map(|d| NamedNode::new(d.to_string()));
    let mut ins = Vec::new();
    for res in parser.parse(&bytes) {
        match res {
            Ok(mut q) => {
                // INTO GRAPH 指定：全部 quad 落入目标图（文档内图名被目标覆盖）；
                // 未指定：quad 格式保留文档图名，三元组格式（g=None）落默认图
                if let Some(d) = &dest_name {
                    q.g = Some(d.clone());
                }
                ins.push(q);
            }
            Err(e) => {
                if silent {
                    return Ok(());
                }
                return Err(QueryError::Eval(format!("LOAD parse {path}: {e}")));
            }
        }
    }
    let mut tx = begin_write_backoff(ds)?;
    if let Some(graph) = dest {
        tx.create_graph(&NamedNode::new(graph))
            .map_err(storage_query_error)?;
    }
    for q in &ins {
        tx.insert(q).map_err(storage_query_error)?;
    }
    hook(&mut *tx, &[], &ins)?;
    tx.commit().map_err(storage_query_error)
}

/// 按扩展名分派解析器（复用 rena-rdf `RdfFormat::from_extension` + 批 C 各格式实现；
/// rena load 命令与 w3c runner load_data_file 同模式先例）
fn parser_for_path(path: &str) -> Option<Box<dyn RdfParser>> {
    let ext = path.rsplit('.').next()?;
    match RdfFormat::from_extension(ext)? {
        RdfFormat::NTriples => Some(Box::new(NTriplesStarParser)),
        RdfFormat::NQuads => Some(Box::new(NQuadsStarParser)),
        RdfFormat::Turtle => Some(Box::new(TurtleStarParser)),
        RdfFormat::TriG => Some(Box::new(TriGStarParser)),
        RdfFormat::JsonLd => Some(Box::new(JsonLdParser)),
        RdfFormat::YamlLd => Some(Box::new(rena_rdf::parser::yaml_ld::YamlLdParser)),
        RdfFormat::Toon => Some(Box::new(rena_rdf::parser::yaml_ld::ToonParser)),
        RdfFormat::RdfXml => Some(Box::new(RdfXmlParser)),
        RdfFormat::RdfA => Some(Box::new(RdfaParser)),
        // 批 CE 四格式（P3 #10）：LOAD 扩展名分派同面接入
        RdfFormat::Hdt => Some(Box::new(HdtParser)),
        RdfFormat::Obo => Some(Box::new(OboParser)),
        RdfFormat::GraphMl => Some(Box::new(GraphMlParser)),
        RdfFormat::Gexf => Some(Box::new(GexfParser)),
    }
}

#[cfg(test)]
mod bo_tests {
    //! 批 BO 单元锁：write_quads_validated 的版本验证→持门重物化逻辑。
    //! （并发烟测 spq243 的物化→begin_write 窗口为 µs 级，不足以确定性
    //! 复现病——本测试用「门占用 + 退避窗口插队」确定性注入交错。）

    use super::*;

    const MODIFY_VALUE: &str = r#"DELETE { <urn:record> <urn:value> ?old }
        INSERT { <urn:record> <urn:value> "final" }
        WHERE { <urn:record> <urn:value> ?old }"#;

    fn value_quad(value: &str) -> Quad {
        Quad {
            s: Term::NamedNode(NamedNode::new("urn:record")),
            p: NamedNode::new("urn:value"),
            o: Term::Literal(Literal {
                lexical: value.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
            g: None,
        }
    }

    fn seed_value(ds: &impl Dataset) {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.insert(&value_quad("original")).unwrap());
        tx.commit().unwrap();
    }

    fn replace_seed_value(ds: &impl Dataset) {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.remove(&value_quad("original")).unwrap());
        assert!(tx.insert(&value_quad("interposed")).unwrap());
        tx.commit().unwrap();
    }

    #[test]
    fn where_update_retries_when_commit_follows_materialization() {
        use rena_storage::Graph;

        let ds = rena_storage::MemoryDataset::new(1);
        seed_value(&ds);
        let request = crate::parser::parse_update(MODIFY_VALUE).unwrap();
        let UpdateOperation::Modify {
            with,
            delete,
            insert,
            using,
            using_named,
            where_pattern,
        } = &request.operations[0]
        else {
            panic!("expected a MODIFY operation");
        };
        let mut reads = 0;
        let mut rematerialize = || {
            let edits = modify_edits_inner(
                &ds,
                with.as_deref(),
                delete,
                insert,
                where_pattern,
                using,
                using_named,
                &Bindings::new(),
                0,
            )?;
            reads += 1;
            if reads == 1 {
                assert_eq!(edits.deletes, vec![value_quad("original")]);
                replace_seed_value(&ds);
            }
            Ok(edits)
        };
        let mut published_deletions = Vec::new();
        write_quads_validated(&ds, &mut rematerialize, &mut |_, del, _| {
            published_deletions.push(del.to_vec());
            Ok(())
        })
        .unwrap();

        let stored: Vec<_> = ds
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect();
        assert_eq!(stored, vec![value_quad("final")]);
        assert_eq!(reads, 2);
        assert_eq!(published_deletions, vec![vec![value_quad("interposed")]]);
    }

    // 保留实际磁盘旧图并模拟提交计数先于可读根被观察的交错。写和最终读取
    // 始终委托给同一个真实 DiskDataset。
    struct FirstDiskReadAtOldRoot {
        disk: rena_storage::DiskDataset,
        old_graph: std::cell::RefCell<Option<<rena_storage::DiskDataset as Dataset>::G>>,
    }

    impl Dataset for FirstDiskReadAtOldRoot {
        type G = <rena_storage::DiskDataset as Dataset>::G;
        type Tx = <rena_storage::DiskDataset as Dataset>::Tx;

        fn tenant(&self) -> u32 {
            self.disk.tenant()
        }

        fn default_graph(&self) -> Result<Self::G, rena_storage::StorageError> {
            match self.old_graph.borrow_mut().take() {
                Some(graph) => Ok(graph),
                None => self.disk.default_graph(),
            }
        }

        fn begin_write(&self) -> Result<Box<Self::Tx>, rena_storage::StorageError> {
            self.disk.begin_write()
        }

        fn committed_version(&self) -> Option<u64> {
            self.disk.committed_version()
        }
    }

    fn verify_update_with_older_disk_root(request: &str, remaining: Vec<Quad>) {
        use rena_storage::Graph;

        let tmp = tempfile::tempdir().unwrap();
        let disk = rena_storage::DiskDataset::open(tmp.path(), 1).unwrap();
        seed_value(&disk);
        let old_graph = disk.default_graph().unwrap();
        replace_seed_value(&disk);
        assert!(old_graph.snapshot_txid().unwrap() < disk.committed_version().unwrap());
        let ds = FirstDiskReadAtOldRoot {
            disk,
            old_graph: std::cell::RefCell::new(Some(old_graph)),
        };
        let request = crate::parser::parse_update(request).unwrap();
        let mut published_deletions = Vec::new();
        execute_update_with_hook(&ds, &request, &mut |_, del, _| {
            published_deletions.push(del.to_vec());
            Ok(())
        })
        .unwrap();

        let stored: Vec<_> = ds
            .disk
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect();
        assert_eq!(stored, remaining);
        assert_eq!(published_deletions, vec![vec![value_quad("interposed")]]);
    }

    #[test]
    fn where_update_modify_retries_when_disk_root_precedes_commit_counter() {
        verify_update_with_older_disk_root(MODIFY_VALUE, vec![value_quad("final")]);
    }

    #[test]
    fn where_update_delete_retries_when_disk_root_precedes_commit_counter() {
        verify_update_with_older_disk_root(
            "DELETE WHERE { <urn:record> <urn:value> ?old }",
            vec![],
        );
    }

    // 覆盖:测试设计批 BO 段 SPQ-246（版本验证重物化——物化后 begin_write
    // 退避窗口内有并发提交 → 释放门后重物化。）
    #[test]
    fn spq246_rematerialize_on_version_advance_during_backoff() {
        let ds = rena_storage::MemoryDataset::new(1);
        let mk_quad = |wc: &str| rena_rdf::term::Quad {
            s: rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode(
                "https://ex.dev/ch1".into(),
            )),
            p: rena_rdf::term::NamedNode("https://ex.dev/wc".into()),
            o: rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
                lexical: wc.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
            g: None,
        };
        // 种子 wc=2000
        {
            let mut tx = ds.begin_write().unwrap();
            tx.insert(&mk_quad("2000")).unwrap();
            tx.commit().unwrap();
        }
        // ① 线程 A 占写门（不提交）——主线程 begin_write 将冲突退避
        let mut hold_tx = ds.begin_write().unwrap();
        let holder = std::thread::spawn(move || {
            // 退避窗口（10ms 步进）内插队提交：wc 2000→3000（版本 +1）
            std::thread::sleep(std::time::Duration::from_millis(2));
            hold_tx.remove(&mk_quad("2000")).unwrap();
            hold_tx.insert(&mk_quad("3000")).unwrap();
            hold_tx.commit().unwrap();
        });
        // ② validated 写：闭包第一次物化返回「删 2000 插 5000」（基于
        // 旧状态的编辑——若不重物化将产出 {3000, 5000} 双值）；版本推进
        // 后释放门并重物化应返回「删 3000 插 5000」→ 终态单值 {5000}
        let mut calls = 0u32;
        let mut remat = || {
            calls += 1;
            let (del, ins) = if calls == 1 {
                (vec![mk_quad("2000")], vec![mk_quad("5000")])
            } else {
                (vec![mk_quad("3000")], vec![mk_quad("5000")])
            };
            Ok(MaterializedEdits {
                deletes: del,
                inserts: ins,
                read_txid: None,
            })
        };
        let mut hook: PostWriteHook = &mut |_, _, _| Ok(());
        write_quads_validated(&ds, &mut remat, &mut hook).expect("validated write");
        holder.join().expect("holder");
        assert_eq!(calls, 2, "插队提交后应释放门并重物化（闭包恰调 2 次）");
        // 终态单值断言：wc 谓语值集恰 {5000}
        let q = "SELECT ?v WHERE { ?c <https://ex.dev/wc> ?v }";
        let ast = crate::parser::parse_query(q).expect("parse");
        let alg = crate::algebra::translate(&ast).expect("translate");
        let mut values: Vec<String> = match crate::exec::execute_query(&ds, &alg).expect("exec") {
            crate::exec::QueryResult::Select(rows) => rows
                .iter()
                .map(|b| {
                    b.get("v")
                        .map(|t| match t {
                            rena_rdf::term::Term::Literal(l) => l.lexical.clone(),
                            other => format!("{other:?}"),
                        })
                        .unwrap_or_default()
                })
                .collect(),
            _ => panic!("期望 Select"),
        };
        values.sort();
        assert_eq!(
            values,
            vec!["5000".to_string()],
            "终态应单值（旧形态此处为双值 [3000,5000]）"
        );
    }

    // 覆盖:测试设计批 BO·续 SPQ-247（病态复现元测试——"测试的测试"）：
    // 对**旧两步形态 write_quads** 注入与 SPQ-246 相同的确定性交错
    // （门占用 + 退避窗口插队），断言双值**必然出现**——证明并发套件对该
    // 病理敏感（能抓住病），而非靠时序运气通过。同一交错下
    // write_quads_validated（SPQ-246）恒单值 = 病/修对照闭环。
    #[test]
    fn spq247_legacy_two_phase_form_reproduces_double_value() {
        let ds = rena_storage::MemoryDataset::new(1);
        let mk_quad = |wc: &str| rena_rdf::term::Quad {
            s: rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode(
                "https://ex.dev/ch1".into(),
            )),
            p: rena_rdf::term::NamedNode("https://ex.dev/wc".into()),
            o: rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
                lexical: wc.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
            g: None,
        };
        {
            let mut tx = ds.begin_write().unwrap();
            tx.insert(&mk_quad("2000")).unwrap();
            tx.commit().unwrap();
        }
        // 与 SPQ-246 同款交错：holder 持门 → 主线程"物化"（旧值 2000 基准的
        // 编辑集）→ holder 退避窗口内插队提交（2000→3000）→ 主线程持门应用
        // 旧编辑（删 2000 落空 + 插 5000）→ 双值 {3000, 5000}
        let mut hold_tx = ds.begin_write().unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            hold_tx.remove(&mk_quad("2000")).unwrap();
            hold_tx.insert(&mk_quad("3000")).unwrap();
            hold_tx.commit().unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(1));
        // 模拟旧形态：编辑集在事务外基于旧状态生成（Debt #74 病根的
        // 最小化复刻——闭包外物化、write_quads 直接应用）
        let del = vec![mk_quad("2000")];
        let ins = vec![mk_quad("5000")];
        let mut hook: PostWriteHook = &mut |_, _, _| Ok(());
        write_quads(&ds, &del, &ins, &mut hook).expect("legacy write");
        holder.join().expect("holder");
        let q = "SELECT ?v WHERE { ?c <https://ex.dev/wc> ?v }";
        let ast = crate::parser::parse_query(q).expect("parse");
        let alg = crate::algebra::translate(&ast).expect("translate");
        let mut values: Vec<String> = match crate::exec::execute_query(&ds, &alg).expect("exec") {
            crate::exec::QueryResult::Select(rows) => rows
                .iter()
                .map(|b| {
                    b.get("v")
                        .map(|t| match t {
                            rena_rdf::term::Term::Literal(l) => l.lexical.clone(),
                            other => format!("{other:?}"),
                        })
                        .unwrap_or_default()
                })
                .collect(),
            _ => panic!("期望 Select"),
        };
        values.sort();
        assert_eq!(
            values,
            vec!["3000".to_string(), "5000".to_string()],
            "旧两步形态同交错下应复现双值（并发套件病理敏感性证明）——若此处恒单值说明交错注入失效，套件失去抓病能力须修注入"
        );
    }
}
