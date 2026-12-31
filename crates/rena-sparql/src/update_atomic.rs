//! 单事务原子 SPARQL Update 执行器（Issue #94）
//!
//! 职责：
//! - 通过内存叠层（OverlayDataset / OverlayGraph / OverlayTx）隔离多操作 SPARQL Update 的中间态，
//!   完整复用 `update::execute_operation` 全部 11 种操作语义；
//! - 在唯一写事务提交前运行可选 `pre_commit` 校验回调（如 SHACL 验证）；
//! - 校验可选乐观锁版本号 `expected_version`，并在单次 `WriteTx` 内原子提交净差分与推理 `PostWriteHook`；
//! - 任意操作失败、超限、版本冲突或提交前校验失败均丢弃叠层与写事务（零半提交残留）。

use crate::ast::{GraphRefLit, GraphTarget, Update, UpdateOperation};
use crate::error::QueryError;
use crate::update::{
    begin_write_backoff, execute_operation, noop_hook, storage_query_error, PostWriteHook,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, StorageError, TenantId, WriteTx};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use thiserror::Error;

const MAX_ATOMIC_RETRIES: usize = 8;

/// 原子更新资源护栏（防止病态多操作请求在内存叠层无限膨胀）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicUpdateLimits {
    /// 叠层允许累积的最大净变更四元组数（|added| + |removed|）
    pub max_overlay_quads: usize,
    /// 单次原子更新请求允许的最大 operation 数
    pub max_operations: usize,
}

impl Default for AtomicUpdateLimits {
    fn default() -> Self {
        Self {
            max_overlay_quads: 200_000,
            max_operations: 100,
        }
    }
}

/// 原子 SPARQL Update 执行错误
#[derive(Debug, Error)]
pub enum AtomicUpdateError<V = String> {
    #[error("optimistic version conflict: expected {expected}, actual {actual:?}")]
    VersionConflict { expected: u64, actual: Option<u64> },
    #[error("atomic update limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("pre-commit validation failed")]
    ValidationFailed(V),
    #[error(transparent)]
    Query(#[from] QueryError),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

#[derive(Debug, Default)]
pub(crate) struct OverlayClearedTracker {
    pub cleared_targets: HashSet<Option<NamedNode>>,
    pub cleared_all_named: bool,
}

#[derive(Debug, Default)]
struct OverlayInner {
    version: u64,
    added: HashSet<Quad>,
    removed: HashSet<Quad>,
    created_graphs: HashSet<NamedNode>,
    dropped_graphs: HashSet<NamedNode>,
    cleared_tracker: OverlayClearedTracker,
}

/// OverlayGraph 相对底图快照的净变更（单事务原子校验消费）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayGraphDelta {
    /// true 表示目标图在叠加层被执行过 DROP GRAPH 或整图 CLEAR/COPY/MOVE 重置，增量引擎须 Fail-Closed 全检
    pub graph_dropped: bool,
    pub removed: Vec<(Term, NamedNode, Term)>,
    pub added: Vec<(Term, NamedNode, Term)>,
}

/// execute_update_atomic 在持有排他 WriteTx 前采样并提交后立即复验返回的提交回执：
/// 彻底封堵 commit() 释放写门后的并发写偏移（write skew）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtomicCommitReceipt {
    pub noop: bool,
    /// Some(txid) iff tx.pending_txid() == Some(txid) AND post_commit default_graph().snapshot_txid() == Some(txid)
    /// AND target_gen_after.is_some()
    pub exact_txid: Option<u64>,
    pub committed_version: Option<u64>,
    pub shapes_gen_after: Option<u64>,
    pub target_gen_after: Option<u64>,
}

impl OverlayInner {
    fn contains_quad<G: Graph>(&self, base: &G, q: &Quad) -> bool {
        if self.added.contains(q) {
            return true;
        }
        if self.removed.contains(q) {
            return false;
        }
        if q.g
            .as_ref()
            .is_some_and(|g| self.dropped_graphs.contains(g))
        {
            return false;
        }
        base_contains_quad(base, q)
    }

    fn graph_exists<G: Graph>(&self, base: &G, g: &NamedNode) -> bool {
        if self.dropped_graphs.contains(g) {
            return false;
        }
        if self.created_graphs.contains(g) || self.added.iter().any(|q| q.g.as_ref() == Some(g)) {
            return true;
        }
        base_graph_exists(base, g)
    }

    fn net_change_count(&self) -> usize {
        self.added.len().saturating_add(self.removed.len())
    }
}

fn base_contains_quad<G: Graph>(base: &G, q: &Quad) -> bool {
    match &q.g {
        None => base
            .quads(Some(&q.s), Some(&q.p), Some(&q.o))
            .any(|x| x == *q),
        Some(g) => base
            .quads_in_graph(g, Some(&q.s), Some(&q.p), Some(&q.o))
            .any(|x| x == *q),
    }
}

fn base_graph_exists<G: Graph>(base: &G, g: &NamedNode) -> bool {
    if let Some(exists) = base.named_graph_exists(g) {
        return exists;
    }
    base.named_graphs().any(|n| n == *g)
}

fn matches_spo(q: &Quad, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> bool {
    s.is_none_or(|sv| &q.s == sv) && p.is_none_or(|pv| &q.p == pv) && o.is_none_or(|ov| &q.o == ov)
}

/// 基图与内存叠层净差分构成的只读叠加图视图。
///
/// 实现 `rena_storage::Graph` 后自动获得 SHACL `ReadOnlySnapshot` 能力（blanket impl），
/// 供提交前 SHACL 验证与多操作顺序读回直接消费。
pub struct OverlayGraph<'a, G: Graph> {
    base: &'a G,
    state: Arc<RwLock<OverlayInner>>,
}

impl<'a, G: Graph> OverlayGraph<'a, G> {
    /// 读取本次重试周期底层基图快照的事务标识（`snapshot_txid`）
    pub fn base_snapshot_txid(&self) -> Option<u64> {
        self.base.snapshot_txid()
    }

    /// 读取本次重试周期底层指定图（`None` = 默认图，`Some(gn)` = 具名图）的世代号
    pub fn base_graph_generation(&self, g: Option<&NamedNode>) -> Option<u64> {
        self.base.graph_generation(g)
    }

    /// 导出目标图相对底图快照的净差分；若同事务曾 DROP 或整图 CLEAR/COPY/MOVE 重置，返回 `graph_dropped = true`
    pub fn delta_for_graph(&self, target: Option<&NamedNode>) -> OverlayGraphDelta {
        let Ok(st) = self.state.read() else {
            return OverlayGraphDelta {
                graph_dropped: true,
                removed: Vec::new(),
                added: Vec::new(),
            };
        };
        let target_owned = target.cloned();
        let cleared_or_dropped = target
            .is_some_and(|g| st.dropped_graphs.contains(g) || st.cleared_tracker.cleared_all_named)
            || st.cleared_tracker.cleared_targets.contains(&target_owned);
        if cleared_or_dropped {
            return OverlayGraphDelta {
                graph_dropped: true,
                removed: Vec::new(),
                added: Vec::new(),
            };
        }
        let removed = st
            .removed
            .iter()
            .filter(|q| q.g.as_ref() == target)
            .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
            .collect();
        let added = st
            .added
            .iter()
            .filter(|q| q.g.as_ref() == target)
            .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
            .collect();
        OverlayGraphDelta {
            graph_dropped: false,
            removed,
            added,
        }
    }

    /// 检测本叠加事务是否触及指定 Shapes 具名图（含直接三元组增删或 CREATE/DROP/CLEAR/COPY/MOVE）
    pub fn shapes_graph_modified(&self, shapes_nn: &NamedNode) -> bool {
        let Ok(st) = self.state.read() else {
            return true;
        };
        st.dropped_graphs.contains(shapes_nn)
            || st.created_graphs.contains(shapes_nn)
            || st.cleared_tracker.cleared_all_named
            || st
                .cleared_tracker
                .cleared_targets
                .contains(&Some(shapes_nn.clone()))
            || st.added.iter().any(|q| q.g.as_ref() == Some(shapes_nn))
            || st.removed.iter().any(|q| q.g.as_ref() == Some(shapes_nn))
    }
}

impl<G: Graph> Graph for OverlayGraph<'_, G> {
    fn has_named_graph_registry(&self) -> bool {
        self.base.has_named_graph_registry()
    }

    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        if !self.base.has_named_graph_registry() {
            return None;
        }
        let st = self.state.read().ok()?;
        if st.dropped_graphs.contains(graph) {
            return Some(false);
        }
        if st.created_graphs.contains(graph) || st.added.iter().any(|q| q.g.as_ref() == Some(graph))
        {
            return Some(true);
        }
        self.base.named_graph_exists(graph)
    }

    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let Ok(st) = self.state.read() else {
            return Box::new(std::iter::empty());
        };
        let mut out: Vec<Quad> = self
            .base
            .quads(s, p, o)
            .filter(|q| !st.removed.contains(q))
            .collect();
        for q in &st.added {
            if q.g.is_none() && matches_spo(q, s, p, o) {
                out.push(q.clone());
            }
        }
        Box::new(out.into_iter())
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let Ok(st) = self.state.read() else {
            return Box::new(std::iter::empty());
        };
        if st.dropped_graphs.contains(g) {
            return Box::new(std::iter::empty());
        }
        let mut out: Vec<Quad> = self
            .base
            .quads_in_graph(g, s, p, o)
            .filter(|q| !st.removed.contains(q))
            .collect();
        for q in &st.added {
            if q.g.as_ref() == Some(g) && matches_spo(q, s, p, o) {
                out.push(q.clone());
            }
        }
        Box::new(out.into_iter())
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        let Ok(st) = self.state.read() else {
            return Box::new(std::iter::empty());
        };
        let has_registry = self.base.has_named_graph_registry();
        let mut graphs: BTreeSet<NamedNode> = BTreeSet::new();
        for g in self.base.named_graphs() {
            if st.dropped_graphs.contains(&g) {
                continue;
            }
            if has_registry
                || st.created_graphs.contains(&g)
                || st.added.iter().any(|q| q.g.as_ref() == Some(&g))
                || self
                    .base
                    .quads_in_graph(&g, None, None, None)
                    .any(|q| !st.removed.contains(&q))
            {
                graphs.insert(g);
            }
        }
        for g in &st.created_graphs {
            if !st.dropped_graphs.contains(g) {
                graphs.insert(g.clone());
            }
        }
        for q in &st.added {
            if let Some(g) = &q.g {
                if !st.dropped_graphs.contains(g) {
                    graphs.insert(g.clone());
                }
            }
        }
        let out: Vec<NamedNode> = graphs.into_iter().collect();
        Box::new(out.into_iter())
    }

    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        Some(self.quads_in_graph(g, None, None, None).next().is_some())
    }

    fn len(&self) -> usize {
        let Ok(st) = self.state.read() else {
            return 0;
        };
        let base_len = self.base.len();
        let rm_def = st.removed.iter().filter(|q| q.g.is_none()).count();
        let add_def = st.added.iter().filter(|q| q.g.is_none()).count();
        base_len.saturating_sub(rm_def).saturating_add(add_def)
    }

    fn count_graph_triples(&self, graph: Option<&NamedNode>) -> Option<usize> {
        let base_count = self.base.count_graph_triples(graph)?;
        let st = self.state.read().ok()?;
        if let Some(g) = graph {
            if st.dropped_graphs.contains(g) {
                return Some(0);
            }
        }
        let rm = st.removed.iter().filter(|q| q.g.as_ref() == graph).count();
        let add = st.added.iter().filter(|q| q.g.as_ref() == graph).count();
        Some(base_count.saturating_sub(rm).saturating_add(add))
    }

    fn take_scan_error(&self) -> Option<StorageError> {
        self.base.take_scan_error()
    }
}

struct OverlayDataset<'a, G: Graph> {
    tenant: TenantId,
    base: &'a G,
    state: Arc<RwLock<OverlayInner>>,
    max_overlay_quads: usize,
    limit_exceeded: Arc<Mutex<Option<String>>>,
}

impl<'a, G: Graph> OverlayDataset<'a, G> {
    fn new(tenant: TenantId, base: &'a G, max_overlay_quads: usize) -> Self {
        Self {
            tenant,
            base,
            state: Arc::new(RwLock::new(OverlayInner::default())),
            max_overlay_quads,
            limit_exceeded: Arc::new(Mutex::new(None)),
        }
    }

    fn take_limit_exceeded(&self) -> Option<String> {
        self.limit_exceeded.lock().ok().and_then(|mut g| g.take())
    }
}

impl<'a, G: Graph + 'a> Dataset for OverlayDataset<'a, G> {
    type G = OverlayGraph<'a, G>;
    type Tx = OverlayTx<'a, G>;

    fn tenant(&self) -> TenantId {
        self.tenant
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        Ok(OverlayGraph {
            base: self.base,
            state: Arc::clone(&self.state),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Ok(Box::new(OverlayTx {
            base: self.base,
            state: Arc::clone(&self.state),
            max_overlay_quads: self.max_overlay_quads,
            limit_exceeded: Arc::clone(&self.limit_exceeded),
            local_inserts: HashSet::new(),
            local_removes: HashSet::new(),
            local_graph_states: HashMap::new(),
        }))
    }

    fn committed_version(&self) -> Option<u64> {
        self.state.read().ok().map(|st| st.version)
    }
}

struct OverlayTx<'a, G: Graph> {
    base: &'a G,
    state: Arc<RwLock<OverlayInner>>,
    max_overlay_quads: usize,
    limit_exceeded: Arc<Mutex<Option<String>>>,
    local_inserts: HashSet<Quad>,
    local_removes: HashSet<Quad>,
    local_graph_states: HashMap<NamedNode, bool>,
}

impl<G: Graph> WriteTx for OverlayTx<'_, G> {
    fn create_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let exists = match self.local_graph_states.get(graph).copied() {
            Some(v) => v,
            None => self
                .state
                .read()
                .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?
                .graph_exists(self.base, graph),
        };
        self.local_graph_states.insert(graph.clone(), true);
        Ok(!exists)
    }

    fn drop_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let exists = match self.local_graph_states.get(graph).copied() {
            Some(v) => v,
            None => self
                .state
                .read()
                .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?
                .graph_exists(self.base, graph),
        };
        if !exists {
            return Ok(false);
        }
        let visible_quads: Vec<Quad> = {
            let st = self
                .state
                .read()
                .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?;
            let mut quads: Vec<Quad> = self
                .base
                .quads_in_graph(graph, None, None, None)
                .filter(|q| !st.removed.contains(q))
                .collect();
            for q in &st.added {
                if q.g.as_ref() == Some(graph) {
                    quads.push(q.clone());
                }
            }
            quads
        };
        for q in visible_quads {
            self.remove(&q)?;
        }
        self.local_inserts.retain(|q| q.g.as_ref() != Some(graph));
        self.local_graph_states.insert(graph.clone(), false);
        Ok(true)
    }

    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        if let Some(g) = &quad.g {
            self.local_graph_states.insert(g.clone(), true);
        }
        self.local_removes.remove(quad);
        if self.local_inserts.contains(quad) {
            return Ok(false);
        }
        let already = self
            .state
            .read()
            .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?
            .contains_quad(self.base, quad);
        if already {
            return Ok(false);
        }
        self.local_inserts.insert(quad.clone());
        Ok(true)
    }

    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        if self.local_inserts.remove(quad) {
            return Ok(true);
        }
        let exists = self
            .state
            .read()
            .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?
            .contains_quad(self.base, quad);
        if exists {
            return Ok(self.local_removes.insert(quad.clone()));
        }
        Ok(false)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        let mut st = self
            .state
            .write()
            .map_err(|_| StorageError::Corruption("overlay lock poisoned".into()))?;
        for q in self.local_removes {
            if !st.added.remove(&q) && base_contains_quad(self.base, &q) {
                st.removed.insert(q);
            }
        }
        for q in self.local_inserts {
            if let Some(g) = &q.g {
                st.dropped_graphs.remove(g);
                if !base_graph_exists(self.base, g) {
                    st.created_graphs.insert(g.clone());
                }
            }
            if !st.removed.remove(&q) && !base_contains_quad(self.base, &q) {
                st.added.insert(q);
            }
        }
        for (graph, exists) in self.local_graph_states {
            if exists {
                st.dropped_graphs.remove(&graph);
                if !base_graph_exists(self.base, &graph) {
                    st.created_graphs.insert(graph);
                }
            } else {
                st.created_graphs.remove(&graph);
                st.added.retain(|q| q.g.as_ref() != Some(&graph));
                if base_graph_exists(self.base, &graph) {
                    st.dropped_graphs.insert(graph);
                }
            }
        }
        let total = st.net_change_count();
        if total > self.max_overlay_quads {
            let msg = format!(
                "overlay quad count {total} exceeds max_overlay_quads ({})",
                self.max_overlay_quads
            );
            if let Ok(mut g) = self.limit_exceeded.lock() {
                *g = Some(msg);
            }
            return Err(StorageError::ExportLimitExceeded(
                "atomic update overlay quad limit exceeded",
            ));
        }
        st.version += 1;
        Ok(())
    }
}

fn record_cleared_target(tracker: &mut OverlayClearedTracker, target: &GraphTarget) {
    match target {
        GraphTarget::Default => {
            tracker.cleared_targets.insert(None);
        }
        GraphTarget::Graph(iri) => {
            tracker
                .cleared_targets
                .insert(Some(NamedNode::new(iri.clone())));
        }
        GraphTarget::Named => {
            tracker.cleared_all_named = true;
        }
        GraphTarget::All => {
            tracker.cleared_targets.insert(None);
            tracker.cleared_all_named = true;
        }
    }
}

fn graph_ref_to_opt(r: &GraphRefLit) -> Option<NamedNode> {
    match r {
        GraphRefLit::Default => None,
        GraphRefLit::Graph(iri) => Some(NamedNode::new(iri.clone())),
    }
}

fn record_cleared_for_op(state: &RwLock<OverlayInner>, op: &UpdateOperation) {
    let Ok(mut st) = state.write() else {
        return;
    };
    match op {
        UpdateOperation::Clear { target, .. } | UpdateOperation::Drop { target, .. } => {
            record_cleared_target(&mut st.cleared_tracker, target);
        }
        UpdateOperation::Copy { source, dest, .. } if source != dest => {
            st.cleared_tracker
                .cleared_targets
                .insert(graph_ref_to_opt(dest));
        }
        UpdateOperation::Move { source, dest, .. } if source != dest => {
            st.cleared_tracker
                .cleared_targets
                .insert(graph_ref_to_opt(dest));
            st.cleared_tracker
                .cleared_targets
                .insert(graph_ref_to_opt(source));
        }
        _ => {}
    }
}

/// 在单事务（all-or-nothing）模式下执行 SPARQL 1.1 Update 请求。
///
/// 执行流程：
/// 1. 在内存叠层 `OverlayDataset` 上按文档顺序执行全部 `operations`（任何错误均直接中止并零落盘）；
/// 2. 在提交前若提供 `pre_commit`，则传入完整后态视图 `&OverlayGraph` 执行校验（如 SHACL 门禁）；
/// 3. 获取唯一真实 `WriteTx`，复核 `expected_version`（若并发推进则冲突返回或按 `None` 无锁重试），
///    将净增删集 + 推理 `PostWriteHook` 在同一事务提交。
pub fn execute_update_atomic<D, V, E>(
    ds: &D,
    upd: &Update,
    expected_version: Option<u64>,
    limits: AtomicUpdateLimits,
    pre_commit: Option<&mut V>,
    hook: PostWriteHook<'_>,
) -> Result<(), AtomicUpdateError<E>>
where
    D: Dataset,
    V: FnMut(&OverlayGraph<'_, D::G>) -> Result<(), E>,
{
    execute_update_atomic_with_receipt(
        ds,
        upd,
        expected_version,
        limits,
        pre_commit,
        hook,
        None,
        None,
    )
    .map(|_| ())
}

/// 与 [`execute_update_atomic`] 等价，但额外在持有/释放唯一真实 `WriteTx` 前后采集并复验提交回执
/// [`AtomicCommitReceipt`]（含 `exact_txid`、`committed_version` 与 `shapes_gen_after` / `target_gen_after`）。
#[allow(clippy::too_many_arguments)]
pub fn execute_update_atomic_with_receipt<D, V, E>(
    ds: &D,
    upd: &Update,
    expected_version: Option<u64>,
    limits: AtomicUpdateLimits,
    mut pre_commit: Option<&mut V>,
    hook: PostWriteHook<'_>,
    shapes_graph: Option<&NamedNode>,
    target_graph: Option<&NamedNode>,
) -> Result<AtomicCommitReceipt, AtomicUpdateError<E>>
where
    D: Dataset,
    V: FnMut(&OverlayGraph<'_, D::G>) -> Result<(), E>,
{
    if upd.operations.len() > limits.max_operations {
        return Err(AtomicUpdateError::LimitExceeded(format!(
            "operation count {} exceeds max_operations ({})",
            upd.operations.len(),
            limits.max_operations
        )));
    }
    let mut retries = 0usize;
    loop {
        let v0 = ds.committed_version();
        if let Some(exp) = expected_version {
            if v0 != Some(exp) {
                return Err(AtomicUpdateError::VersionConflict {
                    expected: exp,
                    actual: v0,
                });
            }
        }

        let base = ds.default_graph().map_err(AtomicUpdateError::Storage)?;
        let read_version = match (v0, base.snapshot_txid()) {
            (Some(b), Some(s)) => Some(b.min(s)),
            (Some(b), None) => Some(b),
            (None, s) => s,
        };
        if let Some(exp) = expected_version {
            if read_version != Some(exp) {
                return Err(AtomicUpdateError::VersionConflict {
                    expected: exp,
                    actual: read_version,
                });
            }
        }
        let overlay = OverlayDataset::new(ds.tenant(), &base, limits.max_overlay_quads);
        let mut no_hook = noop_hook;
        for (op_seq, op) in upd.operations.iter().enumerate() {
            if let Err(err) = execute_operation(&overlay, op, op_seq as u64, &mut no_hook) {
                if let Some(limit_msg) = overlay.take_limit_exceeded() {
                    return Err(AtomicUpdateError::LimitExceeded(limit_msg));
                }
                return Err(AtomicUpdateError::Query(err));
            }
            record_cleared_for_op(&overlay.state, op);
        }

        let overlay_graph = overlay
            .default_graph()
            .map_err(AtomicUpdateError::Storage)?;
        let overlay_quads = overlay
            .state
            .read()
            .map_err(|_| {
                AtomicUpdateError::Storage(StorageError::Corruption("overlay lock poisoned".into()))
            })?
            .net_change_count();
        if overlay_quads > limits.max_overlay_quads {
            return Err(AtomicUpdateError::LimitExceeded(format!(
                "overlay quad count {overlay_quads} exceeds max_overlay_quads ({})",
                limits.max_overlay_quads
            )));
        }

        if let Some(validator) = pre_commit.as_deref_mut() {
            validator(&overlay_graph).map_err(AtomicUpdateError::ValidationFailed)?;
        }

        let final_state = std::mem::take(&mut *overlay.state.write().map_err(|_| {
            AtomicUpdateError::Storage(StorageError::Corruption("overlay lock poisoned".into()))
        })?);
        drop(overlay_graph);
        drop(overlay);

        if final_state.added.is_empty()
            && final_state.removed.is_empty()
            && final_state.created_graphs.is_empty()
            && final_state.dropped_graphs.is_empty()
        {
            if let Some(exp) = expected_version {
                let actual = ds.staging_version();
                if actual != Some(exp) {
                    return Err(AtomicUpdateError::VersionConflict {
                        expected: exp,
                        actual,
                    });
                }
            }
            return Ok(AtomicCommitReceipt {
                noop: true,
                exact_txid: None,
                committed_version: ds.committed_version(),
                shapes_gen_after: None,
                target_gen_after: None,
            });
        }

        let mut tx = begin_write_backoff(ds).map_err(AtomicUpdateError::Query)?;
        let v_now = ds.staging_version();
        if let Some(exp) = expected_version {
            if v_now != Some(exp) {
                drop(tx);
                return Err(AtomicUpdateError::VersionConflict {
                    expected: exp,
                    actual: v_now,
                });
            }
        } else if read_version.is_some() && v_now != read_version {
            let pending_durable = v_now != ds.committed_version();
            drop(tx);
            retries += 1;
            if retries >= MAX_ATOMIC_RETRIES {
                return Err(AtomicUpdateError::Storage(StorageError::WriteConflict));
            }
            if pending_durable {
                // 等待在飞组提交刷盘发布 committed，避免空转耗尽重试预算
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            continue;
        }

        drop(base);
        // 确保基图视图在 commit 前释放（避免不同存储实现持有旧读视图影响资源清理）
        for g in &final_state.created_graphs {
            match tx.create_graph(g) {
                Ok(_) | Err(StorageError::Unsupported) => {}
                Err(e) => return Err(AtomicUpdateError::Query(storage_query_error(e))),
            }
        }
        let mut fallback_drop_quad_remove: HashSet<NamedNode> = HashSet::new();
        for g in &final_state.dropped_graphs {
            match tx.drop_graph(g) {
                Ok(_) => {}
                Err(StorageError::Unsupported) => {
                    fallback_drop_quad_remove.insert(g.clone());
                }
                Err(e) => return Err(AtomicUpdateError::Query(storage_query_error(e))),
            }
        }

        let mut del_vec: Vec<Quad> = Vec::with_capacity(final_state.removed.len());
        for q in final_state.removed {
            let dropped_atomically = q.g.as_ref().is_some_and(|g| {
                final_state.dropped_graphs.contains(g) && !fallback_drop_quad_remove.contains(g)
            });
            if !dropped_atomically {
                tx.remove(&q).map_err(AtomicUpdateError::Storage)?;
            }
            del_vec.push(q);
        }

        let mut ins_vec: Vec<Quad> = Vec::with_capacity(final_state.added.len());
        for q in final_state.added {
            tx.insert(&q).map_err(AtomicUpdateError::Storage)?;
            ins_vec.push(q);
        }

        hook(&mut *tx, &del_vec, &ins_vec).map_err(AtomicUpdateError::Query)?;
        let pending_txid = tx.pending_txid();
        tx.commit().map_err(AtomicUpdateError::Storage)?;
        let committed_version = ds.committed_version();
        let post_g = ds.default_graph().map_err(AtomicUpdateError::Storage)?;
        let post_snap = post_g.snapshot_txid();
        let shapes_gen_after = shapes_graph.and_then(|g| post_g.graph_generation(Some(g)));
        let target_gen_after = post_g.graph_generation(target_graph);
        let exact_txid = match (pending_txid, post_snap, target_gen_after) {
            (Some(p), Some(s), Some(_)) if p == s => Some(p),
            _ => None,
        };
        return Ok(AtomicCommitReceipt {
            noop: false,
            exact_txid,
            committed_version,
            shapes_gen_after,
            target_gen_after,
        });
    }
}
