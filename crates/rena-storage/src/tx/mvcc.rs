//! MVCC 核心：Arc<Snapshot> 原子换版本（深查02§5.4 双版本思想）+ 单写者写门
//!
//! 读路径：`snapshot()` 读锁 Arc::clone 即得一致视图；读者持有旧 Arc 期间，
//! 并发提交的 commit_apply 换的是 RwLock 里的指针，旧快照字节不动（快照隔离）。
//! 写路径：AtomicBool compare_exchange 单写者门，第二个并发写事务即
//! WriteConflict（可重试信号）；提交 = clone 当前快照（im::OrdSet 结构共享
//! O(1)）→ 顺序 apply → version+1 → 写锁换 Arc，读者只见提交前/后（读已提交）。
//! 锁中毒按库惯例映射 Corruption，禁止 unwrap 锁。

#[path = "read_roots.rs"]
mod read_roots;
use crate::cold::{COLD_REBASE_LOG_MAX_OPS, COLD_REBASE_LOG_MAX_TX};
use crate::error::StorageError;
use crate::ifa::IfaSnapshot;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
pub use read_roots::ReadRootCohort;
use read_roots::RootIdentity;
use read_roots::SnapshotRoots;
pub(crate) use read_roots::{RootAdmission, SnapshotRootLease};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 锁中毒统一映射（T2 惯例：poison → Corruption 走错误分层）
fn read<T>(l: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>, StorageError> {
    l.read()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

fn write<T>(l: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>, StorageError> {
    l.write()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

/// `#154` 增量微冻结并发重演日志项：仅保最小事务操作切片，禁持完整 Snapshot
pub type ColdRebaseOp = (bool, (u64, u64, u32, u64));

#[derive(Clone)]
pub struct ColdCommittedTx {
    pub txid: u64,
    pub ops: Arc<[ColdRebaseOp]>,
}

/// 已提交状态的一个不可变版本：默认图三索引 + 命名图双索引 + IFA 邻接快照
/// （RecSet=im::OrdSet：Clone 为 O(1) 结构共享，换版本只复制路径上的节点）
#[derive(Clone)]
pub struct Snapshot {
    pub named_registry: im::OrdSet<u64>,
    pub inventory_complete: bool,
    pub storage_format: u32,
    /// 快照版本号：每次 commit_apply 换指针时 +1。**进程内提交计数**（open 起 0，
    /// 重启复位）——预留用途：审计/调试观测；批 CA 起不再是钉扎/会话坐标
    /// （ADR-CA1：坐标 = last_txid，跨进程持久、集群跨节点同一）
    pub version: u64,
    /// 批 CA（ADR-CA3）：本快照内容 = apply 完前缀 [..last_txid] 的状态——
    /// 持久版本坐标。commit_apply 随换版写入（txid 参数同源）；open 恢复点
    /// = max(last_ckpt, max_committed)。集群态经 apply_cluster_txn 同路径
    /// 推进 ⇒ 跨节点同 txid 同状态（raft 日志前缀确定性 apply）。
    pub last_txid: u64,
    pub default_ix: TripleIndex,
    pub named_ix: GraphIndexes,
    /// IFA 邻接快照（批 B T6，ADR-B1：IfaSnapshot 全 im::OrdSet 字段，
    /// Clone O(1) 结构共享；方案 b 下含稠密节点全部出边，dense_nodes 仅落盘标记。
    /// Edge Page 落盘侧（IfaStore）不可 Clone 不进 Snapshot，由 DiskDataset 持有）
    pub ifa: IfaSnapshot,
    /// `#148`（H6）：是否在本快照内维护内存 `IfaSnapshot` 双表（默认 `true` 保持库级兼容）
    pub enable_ifa: bool,
    /// 按字典图 ID（`DEFAULT_GRAPH = 0`，命名图为 TermId）记录最后变更 `txid`。
    /// 采用 `im::OrdMap<u64, u64>` 实现 O(1) 结构共享，`DROP GRAPH` 保留世代不回退。
    pub graph_generations: im::OrdMap<u64, u64>,
    /// Issue `#151` + `#192`: 跨图冷热分层 reifier 倒排索引（`hot_add`/`hot_del` + `RRX v1`）
    pub reifier_ix: crate::node::rdf12_cold::TieredReifierIndex,
    /// `#154` 冷基线代际（仅安装冷压缩段时推进，逻辑提交不改此值）
    pub cold_epoch: u64,
    /// `#154` 可安全重演并发增量日志的最低水位 txid（`cold_rebase_floor <= S_0.last_txid` 时可追平）
    pub cold_rebase_floor: u64,
    /// `#154` 有界最近提交操作日志（`<= COLD_REBASE_LOG_MAX_TX` 笔；单笔 `> COLD_REBASE_LOG_MAX_OPS` 推水位清空）
    pub cold_rebase_log: im::Vector<ColdCommittedTx>,
}

impl Snapshot {
    /// 记录一笔逻辑已提交事务到有界 `cold_rebase_log`（供并发冷冻结 `S_0 -> S_1` 追平）
    pub fn record_cold_rebase_tx(&mut self, txid: u64, ops: Arc<[ColdRebaseOp]>) {
        if ops.len() > COLD_REBASE_LOG_MAX_OPS {
            self.cold_rebase_log.clear();
            self.cold_rebase_floor = self.cold_rebase_floor.max(txid);
            return;
        }
        self.cold_rebase_log
            .push_back(ColdCommittedTx { txid, ops });
        while self.cold_rebase_log.len() > COLD_REBASE_LOG_MAX_TX {
            if let Some(evicted) = self.cold_rebase_log.pop_front() {
                self.cold_rebase_floor = self.cold_rebase_floor.max(evicted.txid);
            }
        }
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            named_registry: im::OrdSet::new(),
            inventory_complete: false,
            storage_format: 0,
            version: 0,
            last_txid: 0,
            default_ix: TripleIndex::default(),
            named_ix: GraphIndexes::default(),
            ifa: IfaSnapshot::default(),
            enable_ifa: true,
            graph_generations: im::OrdMap::new(),
            reifier_ix: crate::node::rdf12_cold::TieredReifierIndex::default(),
            cold_epoch: 0,
            cold_rebase_floor: 0,
            cold_rebase_log: im::Vector::new(),
        }
    }
}

/// 在释放 `committed`/`staged` 写锁与 `read_roots` 互斥锁之后回收旧快照强引用，
/// 避免 `ColdSegmentHandle::drop` 或大规模树析构落入临界区。
fn finish_snapshot_release(
    mut admission: Option<RootAdmission<'_>>,
    previous: Option<RootIdentity>,
    old_committed: Arc<Snapshot>,
    old_staged: Option<Arc<Snapshot>>,
) {
    drop(old_committed);
    if let (Some(a), Some(prev)) = (admission.as_mut(), previous) {
        a.after_publish(prev);
    }
    drop(admission);
    drop(old_staged);
}

pub struct MvccCore {
    /// 当前已提交快照（读者 Arc::clone 后持有，并发换指针不影响）
    committed: RwLock<Arc<Snapshot>>,
    /// `#150` 仅写门内可见的逻辑暂存快照（空闲为 `None`，等价于 `committed`；
    /// 避免空闲态额外持有 `committed` 的强引用影响托管读根回收）
    staged: RwLock<Option<Arc<Snapshot>>>,
    read_roots: Option<Arc<SnapshotRoots>>,
    /// 单写者门：Arc 持有使 WritePermit 可为 'static（trait 关联类型不允许借用）
    write_gate: Arc<AtomicBool>,
    /// 下一个待分配 txid（open 时 = max(last_ckpt, max_committed) + 1）
    pub next_txid: AtomicU64,
    /// 已提交最大 txid（commit durable 后推进；checkpoint 只推进到此，
    /// 未提交 txid 不被 Checkpoint 记录吞并——M6 不变量）。
    /// **批 CA（ADR-CA1）起 = Dataset::committed_version 的数据源**：持久
    /// 版本坐标（单机 = superblock last_ckpt + WAL 回放恢复；集群 = raft
    /// apply 驱动 + 快照续传）——跨进程持久、跨节点同一、单调允许 gap
    /// 绝不 reuse（孤儿 Commit 修复 = 批 CA ADR-CA2）
    pub last_committed_txid: AtomicU64,
    /// `#150` 逻辑已暂存最大 txid（仅在持写门入组提交队列后推进，恒 >= last_committed_txid；
    /// 供写门内冲突复核与显式 If-Match 检测尚未刷盘的流水线事务）
    pub staging_txid: AtomicU64,
    /// 批 BP（定向复测新观察）：自上次 checkpoint 以来的提交事务数
    /// ——WAL 积压的代理量纲（未 checkpoint 的提交全靠重启重放）。超阈值
    /// 由装配层 maybe_checkpoint 触发影子写（消除重放时间随写量线性增长）
    pending_commits: AtomicU64,
    /// 提交/checkpoint 互斥（T6 并发面新增）：checkpoint 在"读 last_committed →
    /// 写页 → truncate WAL"全程持有，commit 在"WAL append → commit_apply"全程持有，
    /// 防"commit 落在 snapshot 之后、truncate 之前 → 已提交数据既不在页也不在 WAL"
    /// 的并发丢失窗口（T5 单写直写路径无此面，trait 路径引入并发写后成为实风险）
    commit_lock: Mutex<()>,
    write_wakeup: Arc<(Mutex<()>, std::sync::Condvar)>,
}

impl MvccCore {
    pub fn new(snap: Snapshot, next_txid: u64, last_committed_txid: u64) -> Self {
        Self::new_internal(snap, next_txid, last_committed_txid, false)
    }
    /// Trusted Rust opt-in only; no GC/delete capability is granted.
    pub fn new_with_read_root_tracking(
        snap: Snapshot,
        next_txid: u64,
        last_committed_txid: u64,
    ) -> Self {
        Self::new_internal(snap, next_txid, last_committed_txid, true)
    }
    fn new_internal(
        snap: Snapshot,
        next_txid: u64,
        last_committed_txid: u64,
        tracking: bool,
    ) -> Self {
        let current = Arc::new(snap.clone());
        let read_roots = tracking.then(|| SnapshotRoots::new(&current));
        Self {
            committed: RwLock::new(current),
            staged: RwLock::new(None),
            read_roots,
            write_gate: Arc::new(AtomicBool::new(false)),
            next_txid: AtomicU64::new(next_txid),
            last_committed_txid: AtomicU64::new(last_committed_txid),
            staging_txid: AtomicU64::new(last_committed_txid),
            pending_commits: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            write_wakeup: Arc::new((Mutex::new(()), std::sync::Condvar::new())),
        }
    }

    /// 提交/checkpoint 互斥 guard（语义见字段注释）
    pub fn lock_commit(&self) -> Result<MutexGuard<'_, ()>, StorageError> {
        lock(&self.commit_lock)
    }

    /// 读视图：Arc::clone 当前已提交快照（读已提交 = 每次调用取新快照）
    pub fn snapshot(&self) -> Result<Arc<Snapshot>, StorageError> {
        let _admission = self.read_root_admission()?;
        let guard = read(&self.committed)?;
        Ok(Arc::clone(&guard))
    }
    pub(crate) fn read_root_admission(&self) -> Result<Option<RootAdmission<'_>>, StorageError> {
        self.read_roots
            .as_ref()
            .map(|roots| roots.admission())
            .transpose()
    }
    pub(crate) fn snapshot_under_admission(
        &self,
        admission: &Option<RootAdmission<'_>>,
    ) -> Result<Arc<Snapshot>, StorageError> {
        if self
            .read_roots
            .as_ref()
            .is_some_and(|owner| !admission.as_ref().is_some_and(|a| a.belongs_to(owner)))
        {
            return Err(StorageError::Corruption(
                "wrong original root admission".into(),
            ));
        }
        let committed = read(&self.committed)?;
        Ok(Arc::clone(&committed))
    }
    pub(crate) fn managed_snapshot(
        &self,
    ) -> Result<(Arc<Snapshot>, Option<SnapshotRootLease>), StorageError> {
        let mut admission = self.read_root_admission()?;
        let snap = self.snapshot_under_admission(&admission)?;
        let lease = admission.as_mut().map(|a| a.lease(&snap)).transpose()?;
        Ok((snap, lease))
    }

    /// `#150` 只读探测当前写门是否被占用（用于单写者大批量装载零额外分配直通）
    pub fn is_write_gate_busy(&self) -> bool {
        self.write_gate.load(Ordering::SeqCst)
    }

    /// `#150` 当前逻辑暂存版本（`>= last_committed_txid`）
    pub fn staging_txid(&self) -> u64 {
        self.staging_txid.load(Ordering::SeqCst)
    }

    /// `#150` 仅写门内调用：读取当前最新逻辑暂存快照（空闲时直接复用 `committed`）
    pub fn staging_snapshot(&self) -> Result<Arc<Snapshot>, StorageError> {
        if let Some(snap) = read(&self.staged)?.as_ref() {
            return Ok(Arc::clone(snap));
        }
        self.snapshot()
    }

    /// `#150` 仅写门内调用：读取写事务基线快照（最新 `staged`）并在托管模式下绑定当前已提交根租约
    pub(crate) fn managed_staging_snapshot(
        &self,
    ) -> Result<(Arc<Snapshot>, Option<SnapshotRootLease>), StorageError> {
        if self.read_roots.is_some() {
            let (committed_snap, lease) = self.managed_snapshot()?;
            let snap = match read(&self.staged)?.as_ref() {
                Some(s) => Arc::clone(s),
                None => committed_snap,
            };
            return Ok((snap, lease));
        }
        Ok((self.staging_snapshot()?, None))
    }

    /// `#150` 仅写门内调用：基于当前最新暂存快照克隆并应用单笔事务变更，推进 `staged` 与 `staging_txid`。
    /// 绝不修改对外可见的 `committed` 快照（持久发布归组提交 Leader 在 `Wal::sync()` 成功后执行）。
    #[allow(dead_code)]
    pub fn stage_apply<F: FnOnce(&mut Snapshot)>(
        &self,
        txid: u64,
        apply: F,
    ) -> Result<Arc<Snapshot>, StorageError> {
        self.try_stage_apply(txid, None, |snap| {
            apply(snap);
            Ok(())
        })
    }

    pub fn try_stage_apply<F: FnOnce(&mut Snapshot) -> Result<(), StorageError>>(
        &self,
        txid: u64,
        cold_ops: Option<Arc<[ColdRebaseOp]>>,
        apply: F,
    ) -> Result<Arc<Snapshot>, StorageError> {
        let base = self.staging_snapshot()?;
        let mut next = (*base).clone();
        apply(&mut next)?;
        next.version += 1;
        next.last_txid = txid;
        match cold_ops {
            Some(ops) => next.record_cold_rebase_tx(txid, ops),
            None => {
                next.cold_rebase_floor = next.cold_rebase_floor.max(txid);
                next.cold_rebase_log.clear();
            }
        }
        let next = Arc::new(next);
        let old_staged = {
            let mut staged = write(&self.staged)?;
            staged.replace(Arc::clone(&next))
        };
        self.staging_txid.fetch_max(txid, Ordering::SeqCst);
        drop(old_staged);
        Ok(next)
    }

    /// `#154` 组提交双向 Rebase 发布（仅由持 `commit_lock` 的 Leader 调用）：
    /// 若提交期间发生过冷安装导致 `committed.cold_epoch != prepared_next.cold_epoch`，
    /// 则基于最新 `committed` 重演 `rebase` 并以 `expected_staged` 按指针精准条件清 `*staged`。
    pub fn publish_prepared_or_rebased<F>(
        &self,
        prepared_next: Arc<Snapshot>,
        expected_staged: &Arc<Snapshot>,
        commit_count: u64,
        last_txid: u64,
        rebase: F,
    ) -> Result<(), StorageError>
    where
        F: FnOnce(&mut Snapshot) -> Result<(), StorageError>,
    {
        let _next_floor = last_txid
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("WAL_TRANSACTION_ID_EXHAUSTED".into()))?;
        let mut admission = self.read_root_admission()?;
        let mut committed = write(&self.committed)?;
        let mut staged = write(&self.staged)?;
        let next = if committed.cold_epoch == prepared_next.cold_epoch {
            prepared_next
        } else {
            let mut candidate = (**committed).clone();
            rebase(&mut candidate)?;
            Arc::new(candidate)
        };
        let previous = admission.as_mut().map(|a| a.publish(&next)).transpose()?;

        // Step 4: 唯一不可失败交换点（旧指针移出 RwLockWriteGuard 与 admission 锁外再 Drop）
        let old_committed = std::mem::replace(&mut *committed, Arc::clone(&next));
        let old_staged = if staged
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, expected_staged))
        {
            staged.take()
        } else {
            None
        };
        self.last_committed_txid
            .fetch_max(last_txid, Ordering::SeqCst);
        self.staging_txid.fetch_max(last_txid, Ordering::SeqCst);
        self.pending_commits
            .fetch_add(commit_count, Ordering::SeqCst);
        drop(staged);
        drop(committed);
        finish_snapshot_release(admission, previous, old_committed, old_staged);
        Ok(())
    }

    /// `#154` 在持 `commit_lock` 下安装冻结/压缩后的冷基线（严格校验 `floor <= base_last_txid`，
    /// 继承 `committed` 非索引元数据并仅重演 `txid > base_last_txid` 的 `ops`，不改 `version`/`last_txid`/`*staged`）。
    /// 返回 `Ok(false)` 表示并发写超越可重演窗口，调用方安全放弃安装并清理未挂载 `.rci`。
    pub fn install_cold_baseline(
        &self,
        base_last_txid: u64,
        base_cold_epoch: u64,
        mut frozen_default: TripleIndex,
        mut frozen_named: GraphIndexes,
        new_dense_cold: Option<Option<Arc<crate::ifa::dense_cold::ColdDenseSubjects>>>,
        new_rix_cold: Option<Vec<Arc<crate::node::rdf12_cold::reader::FrozenRixRun>>>,
    ) -> Result<bool, StorageError> {
        let mut admission = self.read_root_admission()?;
        let mut committed = write(&self.committed)?;
        if committed.cold_epoch != base_cold_epoch || committed.cold_rebase_floor > base_last_txid {
            return Ok(false);
        }
        let mut rebased_def_ops = Vec::new();
        for tx in committed.cold_rebase_log.iter() {
            if tx.txid <= base_last_txid {
                continue;
            }
            let mut def_ops = Vec::new();
            let mut nam_ops = Vec::new();
            let mut def_has_del = false;
            let mut nam_has_del = false;
            for &(is_insert, (g, s, p, o)) in tx.ops.iter() {
                if g == crate::index::DEFAULT_GRAPH {
                    if !is_insert {
                        def_has_del = true;
                    }
                    def_ops.push((is_insert, s, p, o));
                    if new_dense_cold.is_some() && is_insert {
                        rebased_def_ops.push((is_insert, s, p, o));
                    }
                } else {
                    if !is_insert {
                        nam_has_del = true;
                    }
                    nam_ops.push((is_insert, g, s, p, o));
                }
            }
            if !def_ops.is_empty() {
                frozen_default
                    .core
                    .try_apply_batch(&def_ops, !def_has_del)?;
            }
            if !nam_ops.is_empty() {
                frozen_named.core.try_apply_batch(&nam_ops, !nam_has_del)?;
            }
        }
        let next_epoch = committed
            .cold_epoch
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("COLD_EPOCH_EXHAUSTED".into()))?;
        let mut next = (**committed).clone();
        next.default_ix = frozen_default;
        next.named_ix = frozen_named;
        if next.enable_ifa {
            if let Some(opt_rds) = new_dense_cold {
                next.ifa.replace_dense_baseline(im::OrdSet::new(), opt_rds);
            }
            next.ifa.sync_tiered_index(&next.default_ix);
            if !rebased_def_ops.is_empty() {
                let mut seen = std::collections::HashSet::new();
                for &(_, s, _, _) in &rebased_def_ops {
                    if !seen.insert(s) || next.ifa.try_is_edge_page(s)? {
                        continue;
                    }
                    if next
                        .default_ix
                        .try_count_subject_up_to(s, crate::ifa::EDGE_PAGE_THRESHOLD + 1)?
                        > crate::ifa::EDGE_PAGE_THRESHOLD
                    {
                        next.ifa.mark_dense(s);
                    }
                }
            }
        }
        if let Some(rix_runs) = new_rix_cold {
            next.reifier_ix.replace_cold_and_clear_hot(rix_runs);
        }
        next.cold_epoch = next_epoch;
        let next = Arc::new(next);
        let previous = admission.as_mut().map(|a| a.publish(&next)).transpose()?;

        let old_committed = std::mem::replace(&mut *committed, next);
        drop(committed);
        finish_snapshot_release(admission, previous, old_committed, None);
        Ok(true)
    }

    /// `#150` + `#151` (`V6-M04` Step 3-4 线性化):
    /// Step 3 先完成全部可败算术/锁/admission 校检；
    /// Step 4 在唯一不可败交换点原子替换 `*committed` 并保留 `Arc::ptr_eq` 按条件清理 `*staged`。
    pub fn publish_prepared_snapshot(
        &self,
        next: Arc<Snapshot>,
        commit_count: u64,
        last_txid: u64,
    ) -> Result<(), StorageError> {
        let expected = Arc::clone(&next);
        self.publish_prepared_or_rebased(next, &expected, commit_count, last_txid, |_| Ok(()))
    }

    /// 集群 Apply 专用原子发布（Step 3-4 线性化）：同步推进 `last_committed_txid` / `next_txid` / `pending_commits`
    #[cfg_attr(not(feature = "raft"), allow(dead_code))]
    pub fn publish_cluster_snapshot(
        &self,
        mut next: Arc<Snapshot>,
        txid: u64,
    ) -> Result<(), StorageError> {
        let next_floor = txid
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("CLUSTER_TRANSACTION_ID_EXHAUSTED".into()))?;
        {
            let snap = Arc::make_mut(&mut next);
            snap.cold_rebase_floor = snap.cold_rebase_floor.max(txid);
            snap.cold_rebase_log.clear();
        }
        let mut admission = self.read_root_admission()?;
        let mut committed = write(&self.committed)?;
        let mut staged = write(&self.staged)?;
        let previous = admission.as_mut().map(|a| a.publish(&next)).transpose()?;

        // Step 4: 唯一不可失败交换点
        let old_committed = std::mem::replace(&mut *committed, Arc::clone(&next));
        let old_staged = staged.take();
        self.last_committed_txid.fetch_max(txid, Ordering::SeqCst);
        self.staging_txid.fetch_max(txid, Ordering::SeqCst);
        self.next_txid.fetch_max(next_floor, Ordering::SeqCst);
        self.pending_commits.fetch_add(1, Ordering::SeqCst);
        drop(staged);
        drop(committed);
        finish_snapshot_release(admission, previous, old_committed, old_staged);
        Ok(())
    }
    pub fn read_root_cohort(&self) -> Result<ReadRootCohort<'_>, StorageError> {
        let admission = self
            .read_root_admission()?
            .ok_or(StorageError::Unsupported)?;
        // Never wait for an existing writer while holding root admission.
        let writer = WritePermit::acquire(&self.write_gate)?;
        Ok(ReadRootCohort::new(admission, writer))
    }

    /// 单写者门：占用成功返 WritePermit（Drop 复位）；已占用 → WriteConflict
    pub fn acquire_writer(&self) -> Result<WritePermit, StorageError> {
        let _admission = self.read_root_admission()?;
        self.write_gate
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| StorageError::WriteConflict)?;
        Ok(WritePermit {
            gate: Arc::clone(&self.write_gate),
            wakeup: Some(Arc::clone(&self.write_wakeup)),
        })
    }

    /// 基于 Condvar 的写门阻塞等待获取：并发写无固定轮询睡眠延迟，Drop 时精准唤醒一个等待者
    pub fn acquire_writer_wait(
        &self,
        timeout: std::time::Duration,
    ) -> Result<WritePermit, StorageError> {
        match self.acquire_writer() {
            Ok(p) => return Ok(p),
            Err(StorageError::WriteConflict) => {}
            Err(e) => return Err(e),
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let guard = lock(&self.write_wakeup.0)?;
            if !self.write_gate.load(Ordering::SeqCst) {
                drop(guard);
            } else {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(StorageError::WriteConflict);
                }
                let wait_dur = deadline.saturating_duration_since(now);
                let (g, _) = self
                    .write_wakeup
                    .1
                    .wait_timeout(guard, wait_dur)
                    .map_err(|_| StorageError::Corruption("lock poisoned".into()))?;
                drop(g);
            }
            match self.acquire_writer() {
                Ok(p) => return Ok(p),
                Err(StorageError::WriteConflict) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(StorageError::WriteConflict);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// 提交应用：clone 当前快照 → 顺序 apply → version+1 + last_txid 推进 →
    /// 写锁换 Arc。读者持旧 Arc 不受影响；WAL durable 之后才允许调用（调用方
    /// 保证次序）。txid = 本次提交的事务 id（批 CA：last_txid 单源——快照
    /// 坐标与快照内容严格同源，消「换版后、读坐标前并发插队」错位窗口）
    pub fn commit_apply<F: FnOnce(&mut Snapshot)>(
        &self,
        txid: u64,
        apply: F,
    ) -> Result<(), StorageError> {
        self.try_commit_apply(txid, |snap| {
            apply(snap);
            Ok(())
        })
    }

    pub fn try_commit_apply<F: FnOnce(&mut Snapshot) -> Result<(), StorageError>>(
        &self,
        txid: u64,
        apply: F,
    ) -> Result<(), StorageError> {
        let _next_floor = txid
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("WAL_TRANSACTION_ID_EXHAUSTED".into()))?;
        let mut admission = self.read_root_admission()?;
        let mut committed = write(&self.committed)?;
        let mut staged = write(&self.staged)?;
        let mut next = (**committed).clone();
        apply(&mut next)?;
        next.version += 1;
        next.last_txid = txid;
        next.cold_rebase_floor = next.cold_rebase_floor.max(txid);
        next.cold_rebase_log.clear();
        let next = Arc::new(next);
        let previous = admission.as_mut().map(|a| a.publish(&next)).transpose()?;

        // Step 4: 唯一不可失败交换点
        let old_committed = std::mem::replace(&mut *committed, next);
        let old_staged = staged.take();
        self.last_committed_txid.fetch_max(txid, Ordering::SeqCst);
        self.pending_commits.fetch_add(1, Ordering::SeqCst);
        self.staging_txid.fetch_max(txid, Ordering::SeqCst);
        drop(staged);
        drop(committed);
        finish_snapshot_release(admission, previous, old_committed, old_staged);
        Ok(())
    }

    /// 批 BP：未 checkpoint 提交数（WAL 积压代理）/ checkpoint 后清零
    pub fn pending_commits(&self) -> u64 {
        self.pending_commits.load(Ordering::SeqCst)
    }

    pub fn reset_pending_commits(&self) {
        self.pending_commits.store(0, Ordering::SeqCst);
    }

    /// 批 BU（集群态 apply）：提交积压计数 +1（集群 apply 复用 maybe_checkpoint
    /// 阈值链路——驱动线程周期 checkpoint 的触发代理）
    pub fn add_pending_commit(&self) {
        self.pending_commits.fetch_add(1, Ordering::SeqCst);
    }
}

/// 写门占用凭证：Drop 复位门闩（含 commit 失败/事务 drop 的回滚路径）
pub struct WritePermit {
    gate: Arc<AtomicBool>,
    wakeup: Option<Arc<(Mutex<()>, std::sync::Condvar)>>,
}

impl WritePermit {
    /// 批 BO：独立写门占用（MemoryDataset 等非 MvccCore 引擎复用同语义）
    pub fn acquire(gate: &Arc<AtomicBool>) -> Result<Self, StorageError> {
        gate.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| StorageError::WriteConflict)?;
        Ok(WritePermit {
            gate: Arc::clone(gate),
            wakeup: None,
        })
    }
}

impl Drop for WritePermit {
    fn drop(&mut self) {
        self.gate.store(false, Ordering::SeqCst);
        if let Some(wakeup) = &self.wakeup {
            if let Ok(_g) = wakeup.0.lock() {
                wakeup.1.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_rebase_log_floor_expected_staged_and_commit_apply_invariants() {
        let mvcc = MvccCore::new(Snapshot::default(), 1, 0);

        // 1. >1024 ops 大事务推高 cold_rebase_floor == last_txid，install_cold_baseline(base == last_txid) 成功
        let big_ops: Arc<[ColdRebaseOp]> = (0..=COLD_REBASE_LOG_MAX_OPS as u64)
            .map(|i| (true, (0, i + 1, 1, i + 100)))
            .collect::<Vec<_>>()
            .into();
        let s_big = mvcc
            .try_stage_apply(1, Some(Arc::clone(&big_ops)), |s| {
                s.default_ix.core.try_insert(1, 1, 100)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(s_big.cold_rebase_floor, 1);
        assert!(s_big.cold_rebase_log.is_empty());
        mvcc.publish_prepared_or_rebased(Arc::clone(&s_big), &s_big, 1, 1, |_| Ok(()))
            .unwrap();
        let _c = mvcc.lock_commit().unwrap();
        assert!(mvcc
            .install_cold_baseline(
                1,
                0,
                s_big.default_ix.clone(),
                s_big.named_ix.clone(),
                None,
                None,
            )
            .unwrap());
        drop(_c);
        assert_eq!(mvcc.snapshot().unwrap().cold_epoch, 1);

        // 2. 并发新写者更新 staged 时，expected_staged 守卫不得误清更新后的 *staged
        let s2 = mvcc
            .try_stage_apply(2, None, |s| {
                s.default_ix.core.try_insert(2, 1, 200)?;
                Ok(())
            })
            .unwrap();
        let s3 = mvcc
            .try_stage_apply(3, None, |s| {
                s.default_ix.core.try_insert(3, 1, 300)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s2), &s2, 1, 2, |_| Ok(()))
            .unwrap();
        assert!(Arc::ptr_eq(&mvcc.staging_snapshot().unwrap(), &s3));
        mvcc.publish_prepared_or_rebased(Arc::clone(&s3), &s3, 1, 3, |_| Ok(()))
            .unwrap();

        // 3. >64 笔日志淘汰推高 floor，install_cold_baseline(旧 txid) 安全放弃
        let old_snap = mvcc.snapshot().unwrap();
        for i in 4..=4 + COLD_REBASE_LOG_MAX_TX as u64 {
            let small_ops: Arc<[ColdRebaseOp]> = vec![(true, (0, i + 10, 1, i + 200))].into();
            let s = mvcc
                .try_stage_apply(i, Some(small_ops), |_snap| Ok(()))
                .unwrap();
            mvcc.publish_prepared_or_rebased(Arc::clone(&s), &s, 1, i, |_| Ok(()))
                .unwrap();
        }
        let _c2 = mvcc.lock_commit().unwrap();
        assert!(!mvcc
            .install_cold_baseline(
                old_snap.last_txid,
                old_snap.cold_epoch,
                TripleIndex::default(),
                GraphIndexes::default(),
                None,
                None,
            )
            .unwrap());
        drop(_c2);

        // 4. try_commit_apply 与 publish_cluster_snapshot 一律推进 cold_rebase_floor
        mvcc.commit_apply(90, |s| {
            let _ = s.version;
        })
        .unwrap();
        let after_ca = mvcc.snapshot().unwrap();
        assert_eq!(after_ca.cold_rebase_floor, 90);
        assert!(after_ca.cold_rebase_log.is_empty());

        let mut cand = (*after_ca).clone();
        cand.version += 1;
        cand.last_txid = 91;
        mvcc.publish_cluster_snapshot(Arc::new(cand), 91).unwrap();
        let after_cl = mvcc.snapshot().unwrap();
        assert_eq!(after_cl.cold_rebase_floor, 91);
        assert!(after_cl.cold_rebase_log.is_empty());
    }

    #[test]
    fn cold_rebase_log_replays_concurrent_small_txns_into_cold_baseline() {
        let mvcc = MvccCore::new(Snapshot::default(), 1, 0);
        let dg = crate::index::DEFAULT_GRAPH;

        let init_ops: Arc<[ColdRebaseOp]> = vec![
            (true, (dg, 1, 1, 100)),
            (true, (dg, 1, 1, 101)),
            (true, (10, 1, 1, 1000)),
            (true, (10, 1, 2, 1001)),
        ]
        .into();
        let s1 = mvcc
            .try_stage_apply(1, Some(Arc::clone(&init_ops)), |s| {
                s.default_ix.try_insert(1, 1, 100)?;
                s.default_ix.try_insert(1, 1, 101)?;
                s.named_ix.try_insert(10, 1, 1, 1000)?;
                s.named_ix.try_insert(10, 1, 2, 1001)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s1), &s1, 1, 1, |_| Ok(()))
            .unwrap();

        let base_snap = mvcc.snapshot().unwrap();
        let base_def = base_snap.default_ix.clone();
        let base_nam = base_snap.named_ix.clone();
        assert_eq!(base_snap.cold_rebase_floor, 0);
        assert_eq!(base_snap.cold_rebase_log.len(), 1);

        // 并发冻结窗口内先后提交 3 笔小事务（含 default/named 增删）
        let ops2: Arc<[ColdRebaseOp]> =
            vec![(true, (dg, 2, 1, 200)), (true, (10, 2, 1, 2000))].into();
        let s2 = mvcc
            .try_stage_apply(2, Some(Arc::clone(&ops2)), |s| {
                s.default_ix.try_insert(2, 1, 200)?;
                s.named_ix.try_insert(10, 2, 1, 2000)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s2), &s2, 1, 2, |_| Ok(()))
            .unwrap();

        let ops3: Arc<[ColdRebaseOp]> =
            vec![(false, (dg, 1, 1, 101)), (false, (10, 1, 2, 1001))].into();
        let s3 = mvcc
            .try_stage_apply(3, Some(Arc::clone(&ops3)), |s| {
                s.default_ix.try_remove(1, 1, 101)?;
                s.named_ix.try_remove(10, 1, 2, 1001)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s3), &s3, 1, 3, |_| Ok(()))
            .unwrap();

        let ops4: Arc<[ColdRebaseOp]> = vec![(true, (dg, 3, 1, 300))].into();
        let s4 = mvcc
            .try_stage_apply(4, Some(Arc::clone(&ops4)), |s| {
                s.default_ix.try_insert(3, 1, 300)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s4), &s4, 1, 4, |_| Ok(()))
            .unwrap();

        let _c = mvcc.lock_commit().unwrap();
        assert!(mvcc
            .install_cold_baseline(
                base_snap.last_txid,
                base_snap.cold_epoch,
                base_def,
                base_nam,
                None,
                None,
            )
            .unwrap());
        drop(_c);

        let installed = mvcc.snapshot().unwrap();
        assert_eq!(installed.cold_epoch, 1);
        assert_eq!(installed.last_txid, 4);
        assert_eq!(installed.cold_rebase_floor, 0);
        assert_eq!(installed.cold_rebase_log.len(), 4);
        assert!(installed.default_ix.core.try_contains(1, 1, 100).unwrap());
        assert!(!installed.default_ix.core.try_contains(1, 1, 101).unwrap());
        assert!(installed.default_ix.core.try_contains(2, 1, 200).unwrap());
        assert!(installed.default_ix.core.try_contains(3, 1, 300).unwrap());
        let g_rows = installed
            .named_ix
            .try_scan_graph(10, None, None, None)
            .unwrap();
        assert_eq!(g_rows, vec![(1, 1, 1000), (2, 1, 2000)]);
    }

    #[test]
    fn concurrent_staged_pipeline_rebases_cleanly_across_cold_epoch_switch() {
        let mvcc = MvccCore::new(Snapshot::default(), 1, 0);
        let dg = crate::index::DEFAULT_GRAPH;
        let ops1: Arc<[ColdRebaseOp]> = vec![(true, (dg, 1, 1, 100))].into();
        let s1 = mvcc
            .try_stage_apply(1, Some(Arc::clone(&ops1)), |s| {
                s.default_ix.try_insert(1, 1, 100)?;
                Ok(())
            })
            .unwrap();
        mvcc.publish_prepared_or_rebased(Arc::clone(&s1), &s1, 1, 1, |_| Ok(()))
            .unwrap();
        let base_snap = mvcc.snapshot().unwrap();

        let ops2: Arc<[ColdRebaseOp]> = vec![(true, (dg, 2, 1, 200))].into();
        let s2 = mvcc
            .try_stage_apply(2, Some(Arc::clone(&ops2)), |s| {
                s.default_ix.try_insert(2, 1, 200)?;
                Ok(())
            })
            .unwrap();
        let ops3: Arc<[ColdRebaseOp]> = vec![(true, (dg, 3, 1, 300))].into();
        let s3 = mvcc
            .try_stage_apply(3, Some(Arc::clone(&ops3)), |s| {
                s.default_ix.try_insert(3, 1, 300)?;
                Ok(())
            })
            .unwrap();

        let _c = mvcc.lock_commit().unwrap();
        assert!(mvcc
            .install_cold_baseline(
                base_snap.last_txid,
                base_snap.cold_epoch,
                base_snap.default_ix.clone(),
                base_snap.named_ix.clone(),
                None,
                None,
            )
            .unwrap());
        drop(_c);

        // s2 与 s3 皆基于 cold_epoch=0 暂存；发布时须自动 rebase 至 cold_epoch=1 且保留 s3 为 staged
        mvcc.publish_prepared_or_rebased(Arc::clone(&s2), &s2, 1, 2, |rebased| {
            rebased.default_ix.try_insert(2, 1, 200)?;
            rebased.record_cold_rebase_tx(2, Arc::clone(&ops2));
            rebased.version += 1;
            rebased.last_txid = rebased.last_txid.max(2);
            Ok(())
        })
        .unwrap();
        let mid = mvcc.snapshot().unwrap();
        assert_eq!(mid.cold_epoch, 1);
        assert_eq!(mid.last_txid, 2);
        assert!(mid.default_ix.core.try_contains(2, 1, 200).unwrap());
        assert!(!mid.default_ix.core.try_contains(3, 1, 300).unwrap());

        mvcc.publish_prepared_or_rebased(Arc::clone(&s3), &s3, 1, 3, |rebased| {
            rebased.default_ix.try_insert(3, 1, 300)?;
            rebased.record_cold_rebase_tx(3, Arc::clone(&ops3));
            rebased.version += 1;
            rebased.last_txid = rebased.last_txid.max(3);
            Ok(())
        })
        .unwrap();
        let done = mvcc.snapshot().unwrap();
        assert_eq!(done.cold_epoch, 1);
        assert_eq!(done.last_txid, 3);
        assert!(done.default_ix.core.try_contains(1, 1, 100).unwrap());
        assert!(done.default_ix.core.try_contains(2, 1, 200).unwrap());
        assert!(done.default_ix.core.try_contains(3, 1, 300).unwrap());
    }
}
