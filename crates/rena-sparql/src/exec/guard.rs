//! 批 BJ（ADR-BJ4，工单 R3）+ Issue `#148`（RENA-DATASET-10）：
//! 查询级资源护栏（墙钟 / 取消 / 单查询行配额）与进程级全局查询内存预算池（`GlobalQueryMemoryPool`）。
//!
//! - 单查询护栏超限（墙钟 / 取消 / `max_records`）→ `ExprError::ResourceLimit` → HTTP `400`；
//! - 进程级全局内存池耗尽 → `ExprError::GlobalMemoryExhausted`（`is_static() == true`）→
//!   HTTP `503 Service Unavailable` + `Retry-After: 1`；
//! - 双状态租约 `QueryMemoryLease` 独立维护 `used_bytes` 与 `reserved_bytes`，按块向全局池原子预扣，
//!   算子退出可通过 `MemoryScopeGuard` 核销多余整块，最后一个 `Arc<QueryMemoryLease>` `Drop` 时
//!   通过非饱和精确 `fetch_sub` 100% 归还零泄漏。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 物化行配额缺省（CLI `--max-query-records` 可配）
pub const DEFAULT_MAX_QUERY_RECORDS: u64 = 20_000_000;

/// 全局查询内存池默认分批预扣块大小：1 MiB
pub const LEASE_CHUNK_BYTES: u64 = 1024 * 1024;

/// 进程级全局查询内存预算池（`#148` H7/H8）
pub struct GlobalQueryMemoryPool {
    limit_bytes: u64,
    used_bytes: AtomicU64,
    chunk_bytes: u64,
}

impl GlobalQueryMemoryPool {
    /// 创建全局查询内存池：`limit_bytes == 0` 表示禁用（库级默认，零开销）
    pub fn new(limit_bytes: u64) -> Self {
        let chunk_bytes = if limit_bytes == 0 {
            LEASE_CHUNK_BYTES
        } else {
            LEASE_CHUNK_BYTES.min(limit_bytes).max(4096)
        };
        Self {
            limit_bytes,
            used_bytes: AtomicU64::new(0),
            chunk_bytes,
        }
    }

    /// 按 MiB 构造（`0` = 禁用）
    pub fn from_mb(limit_mb: u64) -> Self {
        Self::new(limit_mb.saturating_mul(1024 * 1024))
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.limit_bytes > 0
    }

    #[inline]
    pub fn limit_bytes(&self) -> u64 {
        self.limit_bytes
    }

    #[inline]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::SeqCst)
    }

    #[inline]
    pub fn chunk_bytes(&self) -> u64 {
        self.chunk_bytes
    }

    /// 内部原子 CAS 预扣 `delta` 字节；若超 `limit_bytes` 或溢出，保持旧账纹丝不动并返 `false`
    fn try_reserve_raw(&self, delta: u64) -> bool {
        if delta == 0 {
            return true;
        }
        let mut cur = self.used_bytes.load(Ordering::SeqCst);
        loop {
            let Some(next) = cur.checked_add(delta) else {
                return false;
            };
            if next > self.limit_bytes {
                return false;
            }
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// 内部非饱和精确归还（绝不使用 `saturating_sub` 掩盖二次归还或记账泄漏！）
    fn release_exact_raw(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        let prev = self.used_bytes.fetch_sub(delta, Ordering::SeqCst);
        debug_assert!(
            prev >= delta,
            "GlobalQueryMemoryPool underflow: prev={prev} < delta={delta}"
        );
    }

    /// 非阻塞查询准入：若池禁用返回 `Ok(None)`；若池启用则尝试预扣首块，满池立即返 `Err`
    pub fn try_acquire_lease(self: &Arc<Self>) -> Result<Option<Arc<QueryMemoryLease>>, String> {
        if !self.is_enabled() {
            return Ok(None);
        }
        let initial = self.chunk_bytes;
        if !self.try_reserve_raw(initial) {
            return Err(format!(
                "global query memory pool exhausted (used={}B / limit={}B, need={}B)",
                self.used_bytes(),
                self.limit_bytes,
                initial
            ));
        }
        Ok(Some(Arc::new(QueryMemoryLease {
            pool: Arc::clone(self),
            used_bytes: AtomicU64::new(0),
            reserved_bytes: AtomicU64::new(initial),
            released: AtomicBool::new(false),
            scale_lock: Mutex::new(()),
        })))
    }
}

/// 单查询双状态 RAII 内存租约（H7）：
/// - `used_bytes`：本查询当前已登记使用的估算字节；
/// - `reserved_bytes`：本查询当前向全局池批量预留的真实字节（恒 `>= used_bytes`）；
/// - 最后一个 `Arc<QueryMemoryLease>` `Drop` 时通过非饱和 `fetch_sub` 精确归还全部 `reserved_bytes`。
pub struct QueryMemoryLease {
    pool: Arc<GlobalQueryMemoryPool>,
    used_bytes: AtomicU64,
    reserved_bytes: AtomicU64,
    released: AtomicBool,
    scale_lock: Mutex<()>,
}

impl QueryMemoryLease {
    #[inline]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::SeqCst)
    }

    #[inline]
    pub fn reserved_bytes(&self) -> u64 {
        self.reserved_bytes.load(Ordering::SeqCst)
    }

    #[inline]
    pub fn pool(&self) -> &Arc<GlobalQueryMemoryPool> {
        &self.pool
    }

    /// 返回所属全局查询内存池当前剩余可用字节（`limit_bytes.saturating_sub(used_bytes)`）
    #[inline]
    pub fn available_headroom_bytes(&self) -> u64 {
        self.pool
            .limit_bytes()
            .saturating_sub(self.pool.used_bytes())
    }

    /// 按向上取整块步长计算需要追加预留的字节数（全 checked arithmetic 防溢出）
    fn ceil_to_chunk(need: u64, chunk: u64) -> Option<u64> {
        let step = chunk.max(1);
        let rem = need % step;
        if rem == 0 {
            Some(need)
        } else {
            need.checked_add(step - rem)
        }
    }

    /// 登记增量内存占用（`Ordering::SeqCst` Dekker 协议，Blocker-1 修复）：
    /// - 快路径：`SeqCst` CAS 更新 `used_bytes` 后立即 `SeqCst` 复核 `reserved_bytes`（Dekker Store->Load），
    ///   若撞上并发缩容则用 `fetch_update` 精确回滚 `delta` 并走 `scale_lock` 慢路径；
    /// - 慢路径：锁内以 `SeqCst` CAS 循环提交，绝不 `.store()` 盲写覆盖并发快路径；
    /// - 全局池拒载或算术溢出时保持 `used_bytes` 与 `reserved_bytes` 净增量 `0` 并返 `GlobalMemoryExhausted`。
    pub fn charge(&self, delta: u64) -> Result<(), crate::error::ExprError> {
        if delta == 0 {
            return Ok(());
        }
        // 快路径：未超已预留额度时 CAS 推进 used_bytes，随后复核 reserved_bytes
        let cur_used = self.used_bytes.load(Ordering::SeqCst);
        let cur_res = self.reserved_bytes.load(Ordering::SeqCst);
        if let Some(new_used) = cur_used.checked_add(delta) {
            if new_used <= cur_res
                && self
                    .used_bytes
                    .compare_exchange(cur_used, new_used, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                if new_used <= self.reserved_bytes.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let _ = self
                    .used_bytes
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |u| {
                        Some(u.saturating_sub(delta))
                    });
            }
        }

        // 慢路径：持 scale_lock 扩容并与并发 fast-path CAS 循环协调
        let _guard = self.scale_lock.lock().map_err(|_| {
            crate::error::ExprError::GlobalMemoryExhausted("memory lease lock poisoned".into())
        })?;
        if self.released.load(Ordering::SeqCst) {
            return Err(crate::error::ExprError::GlobalMemoryExhausted(
                "memory lease already released".into(),
            ));
        }
        loop {
            let cur_used = self.used_bytes.load(Ordering::SeqCst);
            let cur_res = self.reserved_bytes.load(Ordering::SeqCst);
            let Some(new_used) = cur_used.checked_add(delta) else {
                return Err(crate::error::ExprError::GlobalMemoryExhausted(
                    "query memory charge overflow".into(),
                ));
            };
            if new_used > cur_res {
                let deficit = new_used - cur_res;
                let chunk = self.pool.chunk_bytes();
                let Some(add_reserve) = Self::ceil_to_chunk(deficit, chunk) else {
                    return Err(crate::error::ExprError::GlobalMemoryExhausted(
                        "query memory reservation overflow".into(),
                    ));
                };
                if !self.pool.try_reserve_raw(add_reserve) {
                    return Err(crate::error::ExprError::GlobalMemoryExhausted(format!(
                        "global query memory pool exhausted (pool_used={}B / limit={}B, query_used={}B, delta={}B)",
                        self.pool.used_bytes(),
                        self.pool.limit_bytes(),
                        cur_used,
                        delta
                    )));
                }
                let new_res = cur_res + add_reserve;
                self.reserved_bytes.store(new_res, Ordering::SeqCst);
            }
            if self
                .used_bytes
                .compare_exchange(cur_used, new_used, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    /// 核销算子释放的临时大表字节（`Ordering::SeqCst` Dekker 协议，Blocker-1 修复）：
    /// `fetch_update` 原子扣减 `used_bytes` 后，先 `SeqCst` 试探下调 `reserved_bytes = floor_res`，
    /// 再 `SeqCst` 读 `latest_used` 校验并发快路径，若越界则抬回 `safe_res` 再退还多余整块给全局池。
    pub fn release_bytes(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        let Ok(_guard) = self.scale_lock.lock() else {
            return;
        };
        if self.released.load(Ordering::SeqCst) {
            return;
        }
        let prev_used = self
            .used_bytes
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |u| {
                Some(u.saturating_sub(delta))
            })
            .expect("Some always succeeds");
        let new_used = prev_used.saturating_sub(delta);
        let cur_res = self.reserved_bytes.load(Ordering::SeqCst);

        let chunk = self.pool.chunk_bytes();
        let floor_res = Self::ceil_to_chunk(new_used, chunk)
            .unwrap_or(cur_res)
            .max(chunk)
            .min(cur_res);
        if cur_res > floor_res && (cur_res - floor_res) >= chunk {
            // Dekker Store #1: 先发布 floor_res
            self.reserved_bytes.store(floor_res, Ordering::SeqCst);
            // Dekker Load #2: 复核是否有并发快路径同时拉高了 used_bytes
            let latest_used = self.used_bytes.load(Ordering::SeqCst);
            let safe_res = if latest_used > floor_res {
                let raised = Self::ceil_to_chunk(latest_used, chunk)
                    .unwrap_or(cur_res)
                    .max(chunk)
                    .min(cur_res);
                self.reserved_bytes.store(raised, Ordering::SeqCst);
                raised
            } else {
                floor_res
            };
            let give_back = cur_res.saturating_sub(safe_res);
            if give_back > 0 {
                self.pool.release_exact_raw(give_back);
            }
        }
    }
}

impl Drop for QueryMemoryLease {
    fn drop(&mut self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            let held = self.reserved_bytes.swap(0, Ordering::SeqCst);
            self.used_bytes.store(0, Ordering::SeqCst);
            self.pool.release_exact_raw(held);
        }
    }
}

/// 算子临时内存作用域 RAII 核销守卫（H8 / Blocker-1）：
/// - 对小行增量先在 `pending` 累计，满 `LOCAL_CHARGE_BATCH_BYTES`（64 KiB）或显式 `flush_pending()` /
///   `adjust_to()` / `transfer_to_retained()` 时刷入 `QueryMemoryLease`；
/// - `Drop` 时精确归还已刷入的 `charged` 字节。
pub(crate) struct MemoryScopeGuard {
    lease: Option<Arc<QueryMemoryLease>>,
    charged: u64,
    pending: u64,
}

const LOCAL_CHARGE_BATCH_BYTES: u64 = 64 * 1024;

impl MemoryScopeGuard {
    pub(crate) fn new() -> Self {
        Self {
            lease: current_memory_lease(),
            charged: 0,
            pending: 0,
        }
    }

    #[inline]
    pub(crate) fn has_lease(&self) -> bool {
        self.lease.is_some()
    }

    #[inline]
    pub(crate) fn total_accounted(&self) -> u64 {
        self.charged.saturating_add(self.pending)
    }

    #[inline]
    pub(crate) fn charge(&mut self, delta: u64) -> Result<(), crate::error::ExprError> {
        if delta == 0 || self.lease.is_none() {
            return Ok(());
        }
        self.pending = self.pending.saturating_add(delta);
        if self.pending >= LOCAL_CHARGE_BATCH_BYTES {
            self.flush_pending()?;
        }
        Ok(())
    }

    /// 立即将尚未刷入全局租约的 `pending` 增量核入 `charged`
    pub(crate) fn flush_pending(&mut self) -> Result<(), crate::error::ExprError> {
        if self.pending == 0 {
            return Ok(());
        }
        let batch = self.pending;
        if let Some(ref lease) = self.lease {
            lease.charge(batch)?;
            self.charged = self.charged.saturating_add(batch);
        }
        self.pending = 0;
        Ok(())
    }

    /// 将当前守卫精确调整到 `target_bytes`（仅按净差额增扣/退还，消除 2x 峰值与零记账窗）
    pub(crate) fn adjust_to(&mut self, target_bytes: u64) -> Result<(), crate::error::ExprError> {
        let Some(ref lease) = self.lease else {
            self.charged = 0;
            self.pending = 0;
            return Ok(());
        };
        if target_bytes > self.charged {
            let diff = target_bytes - self.charged;
            lease.charge(diff)?;
            self.charged = target_bytes;
        } else if target_bytes < self.charged {
            let diff = self.charged - target_bytes;
            lease.release_bytes(diff);
            self.charged = target_bytes;
        }
        self.pending = 0;
        Ok(())
    }

    /// 吸收另一个守卫的记账额度并 disarm 对方（用于 Union / Join 等合并输出）
    pub(crate) fn absorb(&mut self, mut other: Self) -> Result<(), crate::error::ExprError> {
        let other_pending = std::mem::take(&mut other.pending);
        let other_charged = std::mem::take(&mut other.charged);
        if self.lease.is_none() {
            return Ok(());
        }
        self.charged = self.charged.saturating_add(other_charged);
        self.charge(other_pending)
    }

    /// 按净差额将算子持有的租约记账平滑迁移给结果留存期（仅 `Ok` 时 `disarm`，`Err` 由 `Drop` 回收）
    pub(crate) fn transfer_to_retained(
        mut self,
        retained: u64,
    ) -> Result<(), crate::error::ExprError> {
        if self.lease.is_none() {
            self.charged = 0;
            self.pending = 0;
            return Ok(());
        }
        self.adjust_to(retained)?;
        self.charged = 0;
        self.pending = 0;
        Ok(())
    }

    /// 释放给下游（不再由本算子 Drop 核销，转由结果留存期持有）
    #[allow(dead_code)]
    pub(crate) fn disarm(mut self) {
        self.charged = 0;
        self.pending = 0;
    }
}

/// 携带作用域内存守卫的物理执行输出（消除嵌套算子中间结果脱离全局池监管或双扣/空窗）
pub(crate) struct TrackedRows {
    pub rows: Vec<crate::exec::Bindings>,
    pub mem: MemoryScopeGuard,
}

impl TrackedRows {
    #[inline]
    pub(crate) fn untracked(rows: Vec<crate::exec::Bindings>) -> Self {
        Self {
            rows,
            mem: MemoryScopeGuard::new(),
        }
    }

    #[inline]
    pub(crate) fn new(rows: Vec<crate::exec::Bindings>, mem: MemoryScopeGuard) -> Self {
        Self { rows, mem }
    }
}

impl Drop for MemoryScopeGuard {
    fn drop(&mut self) {
        self.pending = 0;
        if self.charged > 0 {
            if let Some(ref lease) = self.lease {
                lease.release_bytes(self.charged);
            }
        }
    }
}

/// 估算单个 `Term` 字节数（含真实字符串长度，捕获“少行超长文本”场景）
#[inline]
pub fn estimate_term_bytes(t: &rena_rdf::term::Term) -> u64 {
    use rena_rdf::term::Term;
    match t {
        Term::NamedNode(nn) => 32 + nn.0.len() as u64,
        Term::BlankNode(b) => 32 + b.len() as u64,
        Term::Literal(lit) => {
            64 + lit.lexical.len() as u64
                + lit.datatype.as_ref().map_or(0, |d| 32 + d.0.len() as u64)
                + lit.lang.as_ref().map_or(0, |l| l.len() as u64)
        }
        Term::Triple(tt) => {
            48 + estimate_term_bytes(tt.s())
                + 32
                + tt.p.0.len() as u64
                + estimate_term_bytes(tt.o())
        }
    }
}

/// 估算单行 `Bindings` 实际堆字节数
#[inline]
pub fn estimate_bindings_bytes(row: &crate::exec::Bindings) -> u64 {
    let mut total = 64u64;
    for (k, v) in row {
        total = total.saturating_add(32 + k.len() as u64 + estimate_term_bytes(v));
    }
    total
}

pub(crate) fn estimate_rows_bytes(rows: &[crate::exec::Bindings]) -> u64 {
    let mut total = 0u64;
    for r in rows {
        total = total.saturating_add(estimate_bindings_bytes(r));
    }
    total
}

/// 估算单条 `Quad` 实际堆字节数
#[inline]
pub fn estimate_quad_bytes(q: &rena_rdf::term::Quad) -> u64 {
    48u64
        .saturating_add(q.g.as_ref().map_or(0, |g| 32 + g.0.len() as u64))
        .saturating_add(estimate_term_bytes(&q.s))
        .saturating_add(32 + q.p.0.len() as u64)
        .saturating_add(estimate_term_bytes(&q.o))
}

/// 护栏四参数（deadline + cancel + max_records + 可选进程级 `QueryMemoryLease`）
pub struct QueryGuard {
    pub deadline: crate::exec::physical::WallInstant,
    pub timeout_ms: u64,
    /// 取消标志（None = 无取消面——纯墙钟/配额护栏）
    pub cancel: Option<Arc<AtomicBool>>,
    pub max_records: u64,
    /// `#148`：可选进程级全局查询内存租约（`None` = 禁用全局池，兼容库级调用方）
    pub memory_lease: Option<Arc<QueryMemoryLease>>,
}

/// `#147` + `#20`：跨线程流式接力护栏快照（`Send`），完整延续同一墙钟 `deadline`、取消信号与 `QueryMemoryLease`
#[derive(Clone)]
pub struct QueryGuardSnapshot {
    pub deadline: crate::exec::physical::WallInstant,
    pub timeout_ms: u64,
    pub cancel: Option<Arc<AtomicBool>>,
    pub max_records: u64,
    pub memory_lease: Option<Arc<QueryMemoryLease>>,
}

impl QueryGuardSnapshot {
    /// 捕获当前请求线程绑定的 `QueryGuard`
    pub fn capture_current() -> Option<Self> {
        GUARD.with(|g| {
            let Ok(g) = g.try_borrow() else {
                return None;
            };
            g.as_ref().map(|guard| Self {
                deadline: guard.deadline,
                timeout_ms: guard.timeout_ms,
                cancel: guard.cancel.clone(),
                max_records: guard.max_records,
                memory_lease: guard.memory_lease.clone(),
            })
        })
    }

    /// 在流式后台 Producer 线程重装 `QueryGuard`，保持同一 `deadline`/`cancel`/`max_records`/`memory_lease`
    pub fn reinstall(self) -> QueryGuardHandle {
        set_query_guard(QueryGuard {
            deadline: self.deadline,
            timeout_ms: self.timeout_ms,
            cancel: self.cancel,
            max_records: self.max_records,
            memory_lease: self.memory_lease,
        })
    }
}

/// Issue `#195`: 返回当前线程 `QueryGuard` 剩余允许的 `max_records` 行配额，用于微批波幅钳位。
pub(crate) fn remaining_records(records_seen: u64) -> Option<u64> {
    GUARD.with(|g| {
        g.try_borrow().ok().and_then(|guard| {
            guard
                .as_ref()
                .map(|q| q.max_records.saturating_sub(records_seen))
        })
    })
}

thread_local! {
    static GUARD: RefCell<Option<QueryGuard>> = const { RefCell::new(None) };
}

/// RAII 护栏句柄：Drop 清除线程局部
pub struct QueryGuardHandle;

impl Drop for QueryGuardHandle {
    fn drop(&mut self) {
        GUARD.with(|g| {
            *g.borrow_mut() = None;
        });
    }
}

/// 装配层入口：在线程局部设置护栏，返回 RAII 句柄（作用域结束自动清除）
pub fn set_query_guard(g: QueryGuard) -> QueryGuardHandle {
    GUARD.with(|slot| {
        *slot.borrow_mut() = Some(g);
    });
    QueryGuardHandle
}

/// 克隆当前执行线程绑定的全局内存租约（若未启用则为 `None`）
#[inline]
pub fn current_memory_lease() -> Option<Arc<QueryMemoryLease>> {
    GUARD.with(|g| {
        let Ok(g) = g.try_borrow() else {
            return None;
        };
        g.as_ref().and_then(|guard| guard.memory_lease.clone())
    })
}

/// 返回当前执行线程全局内存池剩余 headroom（池未启用时返回 `None`）
#[inline]
pub(crate) fn current_memory_headroom() -> Option<u64> {
    current_memory_lease().map(|lease| lease.available_headroom_bytes())
}

/// `#148`（H9）：检查当前执行线程的取消标志或墙钟 deadline，用于流式编码许可等待的可取消轮询
pub fn check_cancelled_or_expired() -> Option<String> {
    GUARD.with(|g| {
        let Ok(g) = g.try_borrow() else {
            return None;
        };
        let guard = g.as_ref()?;
        if let Some(c) = &guard.cancel {
            if c.load(Ordering::Relaxed) {
                return Some("查询已取消（等待流式编码许可期间客户端断开）".into());
            }
        }
        if crate::exec::physical::WallInstant::now() > guard.deadline {
            return Some(format!(
                "查询超墙钟上限 {}ms（等待流式编码许可超时）",
                guard.timeout_ms
            ));
        }
        None
    })
}

/// 直接向当前执行线程的全局内存租约记账（留存结果集 / CONSTRUCT 等调用）
#[inline]
pub(crate) fn charge_current_memory(delta: u64) -> Result<(), crate::error::ExprError> {
    if delta == 0 {
        return Ok(());
    }
    let Some(lease) = current_memory_lease() else {
        return Ok(());
    };
    lease.charge(delta)
}

/// 检查点硬检（ExecCx 每 1024 物化行调用）：Err = ResourceLimit 终止。
pub(crate) fn check(cancel_hint: &mut bool) -> Result<(), crate::error::ExprError> {
    GUARD.with(|g| {
        let Ok(g) = g.try_borrow() else {
            return Ok(());
        };
        let Some(guard) = g.as_ref() else {
            return Ok(());
        };
        if let Some(c) = &guard.cancel {
            if c.load(Ordering::Relaxed) {
                *cancel_hint = true;
                return Err(crate::error::ExprError::ResourceLimit(
                    "查询已取消（客户端断开/服务端终止）".into(),
                ));
            }
        }
        if crate::exec::physical::WallInstant::now() > guard.deadline {
            return Err(crate::error::ExprError::ResourceLimit(format!(
                "查询超墙钟上限 {}ms，服务端终止",
                guard.timeout_ms
            )));
        }
        Ok(())
    })
}

/// 行配额检（records_seen 为本查询累计物化行——ExecCx 侧计数器传入）
pub(crate) fn check_records(records_seen: u64) -> Result<(), crate::error::ExprError> {
    GUARD.with(|g| {
        let Ok(g) = g.try_borrow() else {
            return Ok(());
        };
        if let Some(guard) = g.as_ref() {
            if records_seen > guard.max_records {
                return Err(crate::error::ExprError::ResourceLimit(format!(
                    "查询物化行数超配额终止（{records_seen} > {}）",
                    guard.max_records
                )));
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn transfer_to_retained_avoids_2x_spike_and_recovers_on_error() {
        let pool = Arc::new(GlobalQueryMemoryPool::new(1024 * 1024));
        let lease = pool.try_acquire_lease().unwrap().unwrap();
        let _qh = set_query_guard(QueryGuard {
            deadline: crate::exec::physical::WallInstant::now()
                + std::time::Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: DEFAULT_MAX_QUERY_RECORDS,
            memory_lease: Some(Arc::clone(&lease)),
        });

        // 1. 1 MiB 池下持有 800 KiB 并等额迁移至 retained = 800 KiB，绝不触发 2x 假 OOM
        let eight_hundred_k = 800 * 1024;
        let mut g1 = MemoryScopeGuard::new();
        g1.charge(eight_hundred_k).unwrap();
        g1.flush_pending().unwrap();
        assert_eq!(lease.used_bytes(), eight_hundred_k);
        g1.transfer_to_retained(eight_hundred_k).unwrap();
        assert_eq!(lease.used_bytes(), eight_hundred_k);
        lease.release_bytes(eight_hundred_k);
        assert_eq!(lease.used_bytes(), 0);

        // 2. 净增迁移失败（600K + 500K > 1M）不得 disarm，Drop 自动归还原 600K
        let mut g2 = MemoryScopeGuard::new();
        g2.charge(600 * 1024).unwrap();
        g2.flush_pending().unwrap();
        assert_eq!(lease.used_bytes(), 600 * 1024);
        assert!(g2.transfer_to_retained(1_100 * 1024).is_err());
        assert_eq!(lease.used_bytes(), 0);

        // 3. 净减迁移（700K -> 200K）精确释放 500K
        let mut g3 = MemoryScopeGuard::new();
        g3.charge(700 * 1024).unwrap();
        g3.flush_pending().unwrap();
        g3.transfer_to_retained(200 * 1024).unwrap();
        assert_eq!(lease.used_bytes(), 200 * 1024);
        lease.release_bytes(200 * 1024);
        drop(_qh);
        drop(lease);
        assert_eq!(pool.used_bytes(), 0);
    }

    #[test]
    fn dekker_seqcst_charge_release_never_exceeds_pool_or_corrupts_used() {
        let pool = Arc::new(GlobalQueryMemoryPool::new(8 * 1024 * 1024));
        let lease = pool.try_acquire_lease().unwrap().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));

        let observer = {
            let pool = Arc::clone(&pool);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    assert!(pool.used_bytes() <= pool.limit_bytes());
                }
            })
        };

        let mut workers = Vec::new();
        for t in 0..4 {
            let lease = Arc::clone(&lease);
            let b = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || -> u64 {
                b.wait();
                let mut local_held = 0u64;
                let step = if t % 2 == 0 { 17 * 1024 } else { 96 * 1024 };
                for iter in 0..400 {
                    if lease.charge(step).is_ok() {
                        local_held += step;
                    }
                    if iter % 3 == 0 && local_held >= step {
                        lease.release_bytes(step);
                        local_held -= step;
                    }
                }
                local_held
            }));
        }
        barrier.wait();
        let total_held: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
        stop.store(true, Ordering::Relaxed);
        observer.join().unwrap();

        assert_eq!(lease.used_bytes(), total_held);
        assert!(lease.used_bytes() <= lease.reserved_bytes());
        assert!(pool.used_bytes() <= pool.limit_bytes());
        assert_eq!(pool.used_bytes(), lease.reserved_bytes());

        lease.release_bytes(total_held);
        assert_eq!(lease.used_bytes(), 0);
        drop(lease);
        assert_eq!(pool.used_bytes(), 0);
    }
}
