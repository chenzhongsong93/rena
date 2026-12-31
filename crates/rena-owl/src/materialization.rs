//! 物化接线（ADR-G3）：rena-sparql PostWriteHook 消费位（批 E 接线位 update.rs L33-60）。
//!
//! 批 W（ADR-W1/W2，Debt #18 清偿）：派生标记位·会话侧表 + 删除级联——base 排除
//! 旧派生（v1 单调累积病根：base = committed 全量含历史派生 ⇒ 旧派生永不消失），
//! 无支撑旧派生经 tx.remove 级联回收；纯插入（正规则集）走增量半朴素（ADR-W3）。
//!
//! 批 X（ADR-X1/X2，Debt #72/#73 清偿）：DerivedState 导出/恢复协议（跨会话标记
//! 持久化——持久介质归组装层，库不触盘）+ 纯删除增量（OD 标记传播 + 受影响规则
//! 重推导——替代删除路径的全量重算）。
//!
//! 接缝三守则（批 F 终审 C-1「跨 crate 接缝缓存/状态污染」教训的设计期消解；
//! 守则②批 W 有意修订——侧表是偿还本体非缓存）：
//! ①hook 内派生写入/删除不递归触发 hook——PostWriteHook 唯一触发点是 rena-sparql
//!   write_quads（update.rs L175）；本模块的 tx.insert/tx.remove 是对 &mut dyn WriteTx
//!   的直接调用、不经过 write_quads，结构性无递归；
//! ②derived 侧表 = **受控业务状态**（ADR-W1 标记位）：只经同步路径写（run 成功后
//!   才 mutate——Err 上抛零残留，INT-016 熔断回滚语义保持）；on_write 入口
//!   synced_size 哨兵检测回滚/外部写漂移强制重算路径自愈（ADR-W4-3）；
//! ③Lazy 脏标单所有权——全部可变方法走 &mut self，无内部可变性、无跨线程共享；
//!   pending del/ins 双集随脏标累积（v1 catch_up 全量重算无此面；批 W 增量路径
//!   需要真实 delta——空 delta 增量为 no-op，不记 pending 会漏追平），
//!   catch_up 与 on_write 经同一 &mut 借用序列化，编译期杜绝并发污染。

use crate::engine::{
    try_read_all_quads, DatalogEngine, MaterializeLimits, MaterializeStats, RuleEngine, RulesetId,
    RulesetSpec,
};
use crate::error::ReasonerError;
use crate::id_fact_store::{HotIdFacts, IdQuad};
use crate::rule::{BodyAtom, RlConfig, Rule};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 物化模式（详设 §3.4.4 MaterializeMode 的库级形态；None = 不挂 hook，组装层决定）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializeMode {
    /// 同事务物化：hook 内闭包维护 + 派生增删同 tx 写入（INT-013/015/016）
    Eager,
    /// 标脏追平：hook 仅标脏并累积 pending，catch_up 自开事务追平（INT-014）
    Lazy,
}

/// 批 X ADR-X1（Debt #72 清偿）：会话派生标记持久化协议。
/// **信任契约**：derived 须来自同一数据集谱系的 `export_derived_state`（侧表是
/// 图上事实的标记真源，非可重算推导值）；committed_size = 保存时图规模投影
///（= synced_size 哨兵值）——恢复时 fail-closed 校验，吸收「状态与图不同代」的
/// 常见错配（外部写/回滚）。持久介质归组装层自持（sidecar 文件/专用表），
/// rena-owl 不触盘（库不持 IO 策略，批 S2 IMPORTS 沙箱同型纪律）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DerivedState {
    /// 会话侧表快照（图上派生集标记位）
    pub derived: HashSet<Quad>,
    /// 保存时图规模投影（恢复校验基准）
    pub committed_size: usize,
}

/// 增量物化单次写事务对派生侧表的净变化（O(|delta|) 原地同步持久化侧表用）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DerivedStateDelta {
    pub prev_committed_size: usize,
    pub committed_size: usize,
    pub removed: Vec<Quad>,
    pub added: Vec<Quad>,
}

/// 分层 CoW 派生集快照：`Arc<DerivedState>`（只读基线）+ 小规模互斥 `added` / `removed` 覆盖层，
/// 使单次增量更新摆脱对万级/十万级 `DerivedState` 的全量哈希重建与深拷贝。
#[derive(Debug, Clone, Default)]
pub struct CompactDerivedState {
    base: Arc<DerivedState>,
    /// 严格与 `base.derived` 不相交的新增派生
    added: HashSet<Quad>,
    /// 严格属于 `base.derived` 的待移除派生（与 `added` 互斥）
    removed: HashSet<Quad>,
    pub committed_size: usize,
}

impl CompactDerivedState {
    pub fn from_derived(state: DerivedState) -> Self {
        let committed_size = state.committed_size;
        Self {
            base: Arc::new(state),
            added: HashSet::new(),
            removed: HashSet::new(),
            committed_size,
        }
    }

    pub fn from_arc(state: Arc<DerivedState>) -> Self {
        let committed_size = state.committed_size;
        Self {
            base: state,
            added: HashSet::new(),
            removed: HashSet::new(),
            committed_size,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.base.derived.len() + self.added.len() - self.removed.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains(&self, quad: &Quad) -> bool {
        self.added.contains(quad)
            || (self.base.derived.contains(quad) && !self.removed.contains(quad))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Quad> {
        self.base
            .derived
            .iter()
            .filter(|q| !self.removed.contains(*q))
            .chain(self.added.iter())
    }

    pub fn to_derived_state(&self) -> DerivedState {
        if self.added.is_empty() && self.removed.is_empty() {
            return DerivedState {
                derived: self.base.derived.clone(),
                committed_size: self.committed_size,
            };
        }
        let mut derived: HashSet<Quad> = HashSet::with_capacity(self.len());
        for q in self.iter() {
            derived.insert(q.clone());
        }
        DerivedState {
            derived,
            committed_size: self.committed_size,
        }
    }

    pub fn to_derived_arc(&self) -> Arc<DerivedState> {
        if self.added.is_empty()
            && self.removed.is_empty()
            && self.base.committed_size == self.committed_size
        {
            Arc::clone(&self.base)
        } else {
            Arc::new(self.to_derived_state())
        }
    }

    pub fn apply_incremental(
        &self,
        remove_from_derived: &[Quad],
        add_to_derived: &[Quad],
        committed_size: usize,
    ) -> (Arc<Self>, DerivedStateDelta) {
        let prev_committed_size = self.committed_size;
        let mut added = self.added.clone();
        let mut removed = self.removed.clone();
        let mut delta_removed = Vec::new();
        let mut delta_added = Vec::new();

        for q in remove_from_derived {
            if added.remove(q) || (self.base.derived.contains(q) && removed.insert(q.clone())) {
                delta_removed.push(q.clone());
            }
        }
        for q in add_to_derived {
            if removed.remove(q) || (!self.base.derived.contains(q) && added.insert(q.clone())) {
                delta_added.push(q.clone());
            }
        }

        let delta = DerivedStateDelta {
            prev_committed_size,
            committed_size,
            removed: delta_removed,
            added: delta_added,
        };
        let next = if added.len() + removed.len() > 2048 {
            let compacted = Self {
                base: Arc::clone(&self.base),
                added,
                removed,
                committed_size,
            };
            Self::from_derived(compacted.to_derived_state())
        } else {
            Self {
                base: Arc::clone(&self.base),
                added,
                removed,
                committed_size,
            }
        };
        (Arc::new(next), delta)
    }
}

/// 推理会话（dataset 级；批 W 起 = 派生侧表持有者 + 双路径闭包维护）
pub struct ReasonerSession<'d, D: Dataset> {
    ds: &'d D,
    engine: DatalogEngine,
    ruleset: RulesetId,
    mode: MaterializeMode,
    limits: MaterializeLimits,
    dirty: bool,
    last_stats: Option<MaterializeStats>,
    /// 派生标记位·会话侧表（分层 Arc CoW，O(|delta|) 增量推进，错误零污染）
    derived_state: Arc<CompactDerivedState>,
    /// 本次增量写对派生侧表的净变化（供持久侧表 O(|delta|) 原地更新）
    last_derived_delta: Option<DerivedStateDelta>,
    /// 不可变 CoW 整数全图宇宙快照（default + named graphs）；命中时跳过二次 read_all_quads
    hot_facts: Option<Arc<HotIdFacts>>,
    /// 批 AS ADR-AS4：derivation 记录·会话侧表
    derivations: HashMap<Quad, crate::provenance::Derivation>,
    /// 本会话已完成至少一次全量同步
    synced: bool,
    /// 规则集含 Neg 原子
    has_neg: bool,
    /// Lazy 待追平操作累积
    pending_del: HashSet<Quad>,
    pending_ins: HashSet<Quad>,
}

impl<'d, D: Dataset> ReasonerSession<'d, D> {
    fn init_with_engine(
        ds: &'d D,
        engine: DatalogEngine,
        ruleset: RulesetId,
        mode: MaterializeMode,
        limits: MaterializeLimits,
    ) -> Self {
        let has_neg = ruleset_has_neg(&engine, ruleset);
        Self {
            ds,
            engine,
            ruleset,
            mode,
            limits,
            dirty: false,
            last_stats: None,
            derived_state: Arc::new(CompactDerivedState::default()),
            last_derived_delta: None,
            hot_facts: None,
            derivations: HashMap::new(),
            synced: false,
            has_neg,
            pending_del: HashSet::new(),
            pending_ins: HashSet::new(),
        }
    }

    /// OWL RL 会话（内嵌 78 条规则库，RlConfig 门控）
    pub fn new_owl_rl(
        ds: &'d D,
        mode: MaterializeMode,
        config: RlConfig,
        limits: MaterializeLimits,
    ) -> Result<Self, ReasonerError> {
        let mut engine = DatalogEngine::default();
        let ruleset = engine.register_ruleset(RulesetSpec::BuiltinOwlRl(config))?;
        Ok(Self::init_with_engine(ds, engine, ruleset, mode, limits))
    }

    /// OWL EL 会话
    pub fn new_owl_el(
        ds: &'d D,
        mode: MaterializeMode,
        limits: MaterializeLimits,
    ) -> Result<Self, ReasonerError> {
        let mut engine = DatalogEngine::default();
        let ruleset = engine.register_ruleset(RulesetSpec::BuiltinOwlEl)?;
        Ok(Self::init_with_engine(ds, engine, ruleset, mode, limits))
    }

    /// RDFS 会话
    pub fn new_rdfs(
        ds: &'d D,
        mode: MaterializeMode,
        limits: MaterializeLimits,
    ) -> Result<Self, ReasonerError> {
        let mut engine = DatalogEngine::default();
        let ruleset = engine.register_ruleset(RulesetSpec::BuiltinRdfs)?;
        Ok(Self::init_with_engine(ds, engine, ruleset, mode, limits))
    }

    /// 自定义规则集会话
    pub fn new_custom(
        ds: &'d D,
        mode: MaterializeMode,
        name: &str,
        rules: Vec<Rule>,
        limits: MaterializeLimits,
    ) -> Result<Self, ReasonerError> {
        let mut engine = DatalogEngine::default();
        let ruleset = engine.register_ruleset(RulesetSpec::Custom {
            name: name.to_string(),
            rules,
        })?;
        Ok(Self::init_with_engine(ds, engine, ruleset, mode, limits))
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn last_stats(&self) -> Option<MaterializeStats> {
        self.last_stats.clone()
    }

    pub fn mode(&self) -> MaterializeMode {
        self.mode
    }

    /// 派生标记位查询
    pub fn is_derived(&self, quad: &Quad) -> bool {
        self.derived_state.contains(quad)
    }

    /// 派生集快照迭代
    pub fn derived_quads(&self) -> impl Iterator<Item = &Quad> {
        self.derived_state.iter()
    }

    /// 会话派生标记状态导出（按值兼容旧口）
    pub fn export_derived_state(&self) -> DerivedState {
        self.derived_state.to_derived_state()
    }

    /// 导出 `Arc<DerivedState>`（兼容外部测试与快照消费）
    pub fn export_derived_state_arc(&self) -> Arc<DerivedState> {
        self.derived_state.to_derived_arc()
    }

    /// O(1) 导出分层 `Arc<CompactDerivedState>`（供热推理缓存与写提交暂存复用）
    pub fn export_derived_state_compact(&self) -> Arc<CompactDerivedState> {
        Arc::clone(&self.derived_state)
    }

    /// 取出最近一次增量写产生的侧表净变化（非增量写返回 `None`）
    pub fn take_last_derived_delta(&mut self) -> Option<DerivedStateDelta> {
        self.last_derived_delta.take()
    }

    /// O(1) 导出不可变 CoW `HotIdFacts` 全图宇宙快照
    pub fn hot_id_facts(&self) -> Option<Arc<HotIdFacts>> {
        self.hot_facts.as_ref().map(Arc::clone)
    }

    /// 注入预热 `Arc<DerivedState>` 与可选 `Arc<HotIdFacts>`；同版本且整数宇宙规模匹配时零扫盘恢复
    pub fn attach_hot_state(
        &mut self,
        state: Arc<DerivedState>,
        hot: Option<Arc<HotIdFacts>>,
        same_version: bool,
    ) -> Result<usize, ReasonerError> {
        self.attach_hot_state_compact(
            Arc::new(CompactDerivedState::from_arc(state)),
            hot,
            same_version,
        )
    }

    /// 注入分层 `Arc<CompactDerivedState>` 与可选 `Arc<HotIdFacts>`；同版本且规模匹配时 O(1) 零深拷贝恢复
    pub fn attach_hot_state_compact(
        &mut self,
        state: Arc<CompactDerivedState>,
        hot: Option<Arc<HotIdFacts>>,
        same_version: bool,
    ) -> Result<usize, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        if same_version {
            if let Some(hf) = hot.as_ref() {
                if hf.len() == state.committed_size {
                    if let Some(actual_len) = count_all_graph_triples(&g)? {
                        if actual_len == state.committed_size {
                            self.derived_state = state;
                            self.last_derived_delta = None;
                            self.hot_facts = Some(Arc::clone(hf));
                            self.synced = true;
                            return Ok(self.derived_state.len());
                        }
                    }
                }
            }
        }
        let owned = state.to_derived_state();
        if !same_version || self.restore_derived_state(owned.clone()).is_err() {
            self.restore_derived_state_for_resync(owned)
        } else {
            Ok(self.derived_state.len())
        }
    }

    /// 批 X ADR-X1：严格恢复派生标记状态
    pub fn restore_derived_state(&mut self, state: DerivedState) -> Result<usize, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let committed = try_read_all_quads(&g)?;
        if committed.len() != state.committed_size {
            return Err(ReasonerError::Unsupported(format!(
                "DerivedState 与图不同代：状态投影 {} ≠ 当前图规模 {}——\
                 须全量重同步后重建会话（fail-closed，ADR-X1 信任契约）",
                state.committed_size,
                committed.len()
            )));
        }
        let kept = self.restore_derived_markers(state, &committed, true);
        self.hot_facts = Some(HotIdFacts::from_quads(&committed));
        self.synced = true;
        Ok(kept)
    }

    /// 组装层漂移自愈入口
    pub fn restore_derived_state_for_resync(
        &mut self,
        state: DerivedState,
    ) -> Result<usize, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let committed = try_read_all_quads(&g)?;
        let kept = self.restore_derived_markers(state, &committed, false);
        self.hot_facts = Some(HotIdFacts::from_quads(&committed));
        self.synced = false;
        self.derivations.clear();
        self.dirty = false;
        self.pending_del.clear();
        self.pending_ins.clear();
        Ok(kept)
    }

    fn restore_derived_markers(
        &mut self,
        state: DerivedState,
        committed: &[Quad],
        _strict: bool,
    ) -> usize {
        let cset: HashSet<&Quad> = committed.iter().collect();
        let derived: HashSet<Quad> = state
            .derived
            .into_iter()
            .filter(|quad| cset.contains(quad))
            .collect();
        let kept = derived.len();
        self.derived_state = Arc::new(CompactDerivedState::from_derived(DerivedState {
            derived,
            committed_size: committed.len(),
        }));
        self.last_derived_delta = None;
        kept
    }

    /// 强制全量重算重建 derivation 表
    pub fn rebuild_derivations(
        &mut self,
        tx: &mut dyn WriteTx,
    ) -> Result<MaterializeStats, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let committed = try_read_all_quads(&g)?;
        self.hot_facts = None;
        self.synced = false;
        self.materialize_recompute(tx, Some(&committed), &[], &[], &[], &[])
    }

    /// Issue #95：只读重建请求作用域临时 session 的 derivation 表
    pub fn rebuild_derivations_readonly(&mut self) -> Result<MaterializeStats, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let committed = try_read_all_quads(&g)?;
        let asserted: Vec<Quad> = committed
            .iter()
            .filter(|q| !self.derived_state.contains(q))
            .cloned()
            .collect();
        let (result, total_ids, interner) =
            self.engine
                .compute_with_hot(&asserted, self.ruleset, &self.limits)?;
        let derived: HashSet<Quad> = result.derived.iter().cloned().collect();
        let committed_size = asserted.len() + derived.len();
        self.derived_state = Arc::new(CompactDerivedState::from_derived(DerivedState {
            derived,
            committed_size,
        }));
        self.last_derived_delta = None;
        self.hot_facts = Some(HotIdFacts::from_layered(total_ids, interner));
        self.derivations = result.derivations;
        self.synced = true;
        Ok(result.stats)
    }

    /// PostWriteHook 消费位
    pub fn on_write(
        &mut self,
        tx: &mut dyn WriteTx,
        del: &[Quad],
        ins: &[Quad],
    ) -> Result<(), ReasonerError> {
        self.on_write_scoped(tx, del, ins, false)
    }

    /// 带作用域的写钩子：当 `default_graph_only` 为真时（HTTP 生产写路径），
    /// 仅默认图三元组进入规则推理触发，但 `HotIdFacts` 按未过滤全量 `(del, ins)` 更新
    pub fn on_write_scoped(
        &mut self,
        tx: &mut dyn WriteTx,
        universe_del: &[Quad],
        universe_ins: &[Quad],
        default_graph_only: bool,
    ) -> Result<(), ReasonerError> {
        let (del_owned, ins_owned);
        let (reason_del, reason_ins): (&[Quad], &[Quad]) = if default_graph_only {
            del_owned = universe_del
                .iter()
                .filter(|q| q.g.is_none())
                .cloned()
                .collect::<Vec<_>>();
            ins_owned = universe_ins
                .iter()
                .filter(|q| q.g.is_none())
                .cloned()
                .collect::<Vec<_>>();
            (&del_owned, &ins_owned)
        } else {
            (universe_del, universe_ins)
        };
        match self.mode {
            MaterializeMode::Lazy => {
                self.dirty = true;
                self.pending_ins.retain(|q| !reason_del.contains(q));
                for q in reason_ins {
                    self.pending_ins.insert(q.clone());
                }
                self.pending_del.retain(|q| !reason_ins.contains(q));
                for q in reason_del {
                    self.pending_del.insert(q.clone());
                }
                Ok(())
            }
            MaterializeMode::Eager => {
                let stats =
                    self.materialize_into(tx, universe_del, universe_ins, reason_del, reason_ins)?;
                self.last_stats = Some(stats);
                Ok(())
            }
        }
    }

    /// Lazy 追平
    pub fn catch_up(&mut self) -> Result<MaterializeStats, ReasonerError> {
        if !self.dirty {
            return Ok(self.last_stats.clone().unwrap_or_default());
        }
        let del: Vec<Quad> = self.pending_del.iter().cloned().collect();
        let ins: Vec<Quad> = self.pending_ins.iter().cloned().collect();
        let mut tx = self
            .ds
            .begin_write()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let stats = self.materialize_into(&mut *tx, &del, &ins, &del, &ins)?;
        tx.commit()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        self.dirty = false;
        self.pending_del.clear();
        self.pending_ins.clear();
        self.last_stats = Some(stats.clone());
        Ok(stats)
    }

    fn materialize_into(
        &mut self,
        tx: &mut dyn WriteTx,
        universe_del: &[Quad],
        universe_ins: &[Quad],
        reason_del: &[Quad],
        reason_ins: &[Quad],
    ) -> Result<MaterializeStats, ReasonerError> {
        let g = self
            .ds
            .default_graph()
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        let mut cold_committed: Option<Vec<Quad>> = None;
        let mut warm_ok = false;
        if let Some(hf) = self.hot_facts.as_ref() {
            if let Some(actual_len) = count_all_graph_triples(&g)? {
                if actual_len == hf.len()
                    && (!self.synced || actual_len == self.derived_state.committed_size)
                {
                    warm_ok = true;
                }
            }
        }
        let drifted = if warm_ok {
            false
        } else {
            self.hot_facts = None;
            let committed = try_read_all_quads(&g)?;
            let d = self.synced && committed.len() != self.derived_state.committed_size;
            cold_committed = Some(committed);
            d
        };

        // 若推理事由双空且已同步无漂移（如仅命名图写入），免除推理闭环，仅不可变 CoW 推进宇宙快照
        if self.synced && !drifted && reason_del.is_empty() && reason_ins.is_empty() {
            let base_hot = match (&self.hot_facts, cold_committed.as_deref()) {
                (Some(hf), _) => Arc::clone(hf),
                (None, Some(c)) => HotIdFacts::from_quads(c),
                (None, None) => unreachable!(),
            };
            let next_hot = base_hot.with_tx_sequence(universe_del, universe_ins, &[], &[]);
            let next_size = next_hot.len();
            let (next_state, delta) = self.derived_state.apply_incremental(&[], &[], next_size);
            self.derived_state = next_state;
            self.last_derived_delta = Some(delta);
            self.hot_facts = Some(next_hot);
            return Ok(MaterializeStats::default());
        }

        let is_srl = self
            .engine
            .get_ruleset(self.ruleset)
            .is_some_and(|rs| rs.srl.is_some());
        let incremental = self.synced
            && !drifted
            && (universe_del.is_empty() || universe_ins.is_empty())
            && !self.has_neg
            && !is_srl;

        if incremental {
            if universe_del.is_empty() {
                return self.materialize_incremental(
                    tx,
                    cold_committed.as_deref(),
                    universe_ins,
                    reason_ins,
                );
            }
            return self.materialize_delete_incremental(
                tx,
                cold_committed.as_deref(),
                universe_del,
                reason_del,
            );
        }
        self.materialize_recompute(
            tx,
            cold_committed.as_deref(),
            universe_del,
            universe_ins,
            reason_del,
            reason_ins,
        )
    }

    fn materialize_incremental(
        &mut self,
        tx: &mut dyn WriteTx,
        cold_committed: Option<&[Quad]>,
        universe_ins: &[Quad],
        reason_ins: &[Quad],
    ) -> Result<MaterializeStats, ReasonerError> {
        let hot_ref = self.hot_facts.as_deref();
        let committed_slice = cold_committed.unwrap_or(&[]);
        let ((new_derived, _seed_count, mut stats, new_derivations), total_ids, interner) =
            self.engine.compute_incremental_hot(
                hot_ref,
                committed_slice,
                reason_ins,
                self.derived_state.len(),
                self.ruleset,
                &self.limits,
            )?;
        for q in &new_derived {
            tx.insert(q)
                .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        }
        let reason_ins_set: HashSet<&Quad> = reason_ins.iter().collect();
        self.derivations.retain(|q, _| !reason_ins_set.contains(q));
        self.derivations.extend(new_derivations);

        let same_universe = universe_ins == reason_ins;
        let next_hot = if same_universe {
            HotIdFacts::from_layered(total_ids, interner)
        } else {
            let base_hot = match (&self.hot_facts, cold_committed) {
                (Some(hf), _) => Arc::clone(hf),
                (None, Some(c)) => HotIdFacts::from_quads(c),
                (None, None) => unreachable!(),
            };
            base_hot.with_tx_sequence(&[], universe_ins, &[], &new_derived)
        };
        let committed_size = next_hot.len();
        let (next_state, delta) =
            self.derived_state
                .apply_incremental(reason_ins, &new_derived, committed_size);
        self.derived_state = next_state;
        self.last_derived_delta = Some(delta);
        self.hot_facts = Some(next_hot);
        self.synced = true;
        stats.retracted = 0;
        Ok(stats)
    }

    fn materialize_delete_incremental(
        &mut self,
        tx: &mut dyn WriteTx,
        cold_committed: Option<&[Quad]>,
        universe_del: &[Quad],
        reason_del: &[Quad],
    ) -> Result<MaterializeStats, ReasonerError> {
        let base_hot = match (&self.hot_facts, cold_committed) {
            (Some(hf), _) => Arc::clone(hf),
            (None, Some(c)) => HotIdFacts::from_quads(c),
            (None, None) => unreachable!(),
        };
        let del_set: HashSet<&Quad> = reason_del.iter().collect();
        // 从整数 HotIdFacts 提取断言面（避免冷路径二次建图或保留重全量克隆）
        let mut old_derived_ids: HashSet<IdQuad> = HashSet::with_capacity(self.derived_state.len());
        for q in self.derived_state.iter() {
            if let Some(iq) = base_hot.interner.try_lookup_quad(q) {
                old_derived_ids.insert(iq);
            }
        }
        let mut del_ids: HashSet<IdQuad> = HashSet::with_capacity(reason_del.len());
        for q in reason_del {
            if let Some(iq) = base_hot.interner.try_lookup_quad(q) {
                del_ids.insert(iq);
            }
        }
        let asserted_prime: Vec<Quad> = base_hot
            .store
            .iter_all()
            .filter(|iq| !old_derived_ids.contains(iq) && !del_ids.contains(iq))
            .map(|iq| base_hot.interner.quad(iq))
            .collect();

        let (outcome, dpp, interner, asserted_ids) = self.engine.compute_deletion_incremental_hot(
            Some(&base_hot),
            &[],
            &asserted_prime,
            reason_del,
            self.ruleset,
            &self.limits,
            false,
        )?;

        for q in &outcome.rederived {
            tx.insert(q)
                .map_err(|e| ReasonerError::Storage(e.to_string()))?;
        }
        let mut derived_next: HashSet<Quad> = HashSet::new();
        for iq in dpp.iter_all() {
            if !asserted_ids.contains(&iq) {
                derived_next.insert(interner.quad(iq));
            }
        }
        let mut tx_removed: Vec<Quad> = Vec::new();
        let mut retracted = 0u64;
        for q in self.derived_state.iter() {
            if !del_set.contains(q) && !derived_next.contains(q) {
                let alive = interner
                    .try_lookup_quad(q)
                    .is_some_and(|iq| dpp.contains(&iq));
                if !alive {
                    tx.remove(q)
                        .map_err(|e| ReasonerError::Storage(e.to_string()))?;
                    tx_removed.push(q.clone());
                    retracted += 1;
                }
            }
        }

        self.derivations.retain(|q, _| derived_next.contains(q));
        self.derivations.extend(outcome.derivations);

        let same_universe = universe_del == reason_del;
        let next_hot = if same_universe {
            HotIdFacts::from_layered(dpp, interner)
        } else {
            base_hot.with_tx_sequence(universe_del, &[], &tx_removed, &outcome.rederived)
        };
        let committed_size = next_hot.len();
        self.derived_state = Arc::new(CompactDerivedState::from_derived(DerivedState {
            derived: derived_next,
            committed_size,
        }));
        self.last_derived_delta = None;
        self.hot_facts = Some(next_hot);
        self.synced = true;
        let mut stats = outcome.stats;
        stats.retracted = retracted;
        Ok(stats)
    }

    fn materialize_recompute(
        &mut self,
        tx: &mut dyn WriteTx,
        cold_committed: Option<&[Quad]>,
        universe_del: &[Quad],
        universe_ins: &[Quad],
        reason_del: &[Quad],
        reason_ins: &[Quad],
    ) -> Result<MaterializeStats, ReasonerError> {
        let base_hot = match (&self.hot_facts, cold_committed) {
            (Some(hf), _) => Arc::clone(hf),
            (None, Some(c)) => HotIdFacts::from_quads(c),
            (None, None) => unreachable!(),
        };
        let committed_vec: Vec<Quad> = match cold_committed {
            Some(c) => c.to_vec(),
            None => base_hot
                .store
                .iter_all()
                .map(|iq| base_hot.interner.quad(iq))
                .collect(),
        };
        let del_set: HashSet<&Quad> = reason_del.iter().collect();
        let mut asserted: Vec<Quad> = committed_vec
            .iter()
            .filter(|q| !self.derived_state.contains(q) && !del_set.contains(q))
            .cloned()
            .collect();
        let mut asserted_dedup: HashSet<Quad> = asserted.iter().cloned().collect();
        for q in reason_ins {
            if asserted_dedup.insert(q.clone()) {
                asserted.push(q.clone());
            }
        }
        let (result, total_ids, interner) =
            self.engine
                .compute_with_hot(&asserted, self.ruleset, &self.limits)?;
        let derived_set: HashSet<Quad> = result.derived.iter().cloned().collect();
        let mut target: HashSet<&Quad> = HashSet::with_capacity(asserted.len() + derived_set.len());
        target.extend(asserted.iter());
        target.extend(derived_set.iter());
        let current_view: HashSet<&Quad> = committed_vec
            .iter()
            .filter(|q| !del_set.contains(q))
            .chain(reason_ins.iter())
            .collect();
        let mut tx_inserted: Vec<Quad> = Vec::new();
        for q in &result.derived {
            if !current_view.contains(q) {
                tx.insert(q)
                    .map_err(|e| ReasonerError::Storage(e.to_string()))?;
                tx_inserted.push(q.clone());
            }
        }
        let mut tx_removed: Vec<Quad> = Vec::new();
        let mut retracted = 0u64;
        for q in self.derived_state.iter() {
            if !del_set.contains(q) && !target.contains(q) {
                tx.remove(q)
                    .map_err(|e| ReasonerError::Storage(e.to_string()))?;
                tx_removed.push(q.clone());
                retracted += 1;
            }
        }
        let same_universe = universe_del == reason_del && universe_ins == reason_ins;
        let next_hot = if same_universe {
            HotIdFacts::from_layered(total_ids, interner)
        } else {
            base_hot.with_tx_sequence(universe_del, universe_ins, &tx_removed, &tx_inserted)
        };
        let committed_size = next_hot.len();
        self.derived_state = Arc::new(CompactDerivedState::from_derived(DerivedState {
            derived: derived_set,
            committed_size,
        }));
        self.last_derived_delta = None;
        self.hot_facts = Some(next_hot);
        self.derivations = result.derivations;
        self.synced = true;
        let mut stats = result.stats;
        stats.retracted = retracted;
        Ok(stats)
    }

    /// 批 AS（ADR-AS2/AS5）：证明链抽取
    pub fn explain(&self, quad: &Quad) -> Result<crate::provenance::ProofNode, ReasonerError> {
        if self
            .engine
            .get_ruleset(self.ruleset)
            .is_some_and(|rs| rs.srl.is_some())
        {
            return Err(ReasonerError::Unsupported(
                "SRL 规则集证明链未实化（srl/eval.rs 独立数据结构体系，ADR-AS5 归后续批）".into(),
            ));
        }
        if !self.synced {
            return Err(ReasonerError::NotDerived(format!(
                "会话未同步（尚无物化记录）：{quad:?}"
            )));
        }
        if !self.derived_state.contains(quad) {
            return Err(ReasonerError::NotDerived(format!(
                "quad 非本会话派生（断言或未知）：{quad:?}"
            )));
        }
        if !self.derivations.contains_key(quad) {
            return Err(ReasonerError::NotDerived(format!(
                "quad 为派生但 derivation 记录缺失（记录关闭/截断/跨会话未重建）：{quad:?}"
            )));
        }
        crate::provenance::explain_quad(&self.derivations, quad)
    }
}

fn count_all_graph_triples<G: Graph + ?Sized>(g: &G) -> Result<Option<usize>, ReasonerError> {
    let def = g.count_graph_triples(None);
    if let Some(err) = g.take_scan_error() {
        return Err(ReasonerError::Storage(err.to_string()));
    }
    let Some(mut total) = def else {
        return Ok(None);
    };
    let ngs: Vec<NamedNode> = g.named_graphs().collect();
    if let Some(err) = g.take_scan_error() {
        return Err(ReasonerError::Storage(err.to_string()));
    }
    for ng in ngs {
        let cnt = g.count_graph_triples(Some(&ng));
        if let Some(err) = g.take_scan_error() {
            return Err(ReasonerError::Storage(err.to_string()));
        }
        let Some(c) = cnt else {
            return Ok(None);
        };
        total = total.saturating_add(c);
    }
    Ok(Some(total))
}

/// 规则集 Neg 原子探测（增量路径门条件②——ADR-W3 fail-closed）
fn ruleset_has_neg(engine: &DatalogEngine, id: RulesetId) -> bool {
    engine
        .get_ruleset(id)
        .map(|rs| {
            rs.rules()
                .iter()
                .any(|r| r.body.iter().any(|a| matches!(a, BodyAtom::Neg(_))))
        })
        .unwrap_or(false)
}
