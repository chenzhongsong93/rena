//! Living Ontology v2 单数据集运行时与 Overlay / 分支 Pin 生命周期管理（零 tokio / 锁外释 Pin）。

pub use crate::resolver::{DatasetRefResolver, PinnedBranchSnapshotView, RlsDatasetRefResolver};
use rena_lo_engine::{read_feed_watermarks, FeedCatchupMemo};
use rena_lo_spi::{LoError, LoQuotaPolicy, LoResult, LoWriteGate, TombstoneRing};
use rena_rdf::term::Quad;
use rena_storage::{Dataset, StorageError};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

static NEXT_OVERLAY_SEQ: AtomicU64 = AtomicU64::new(1);

/// 下一个进程级单调无冲突短 ID 序号
pub fn next_ref_seq() -> u64 {
    NEXT_OVERLAY_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 锁外安全释放 `DiskDataset::pin_snapshot()` 票据的 RAII 守卫
#[derive(Default)]
pub struct PinReleaseGuard(Option<Box<dyn FnOnce() + Send + Sync>>);

impl PinReleaseGuard {
    pub fn empty() -> Self {
        Self(None)
    }

    pub fn from_fn(f: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }
}

impl std::fmt::Debug for PinReleaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PinReleaseGuard")
            .field(&self.0.is_some())
            .finish()
    }
}

impl Drop for PinReleaseGuard {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

/// 在任何表锁外尝试钉扎当前数据集 MVCC 快照（`MemoryDataset` 优雅降级返回 `(empty, None)`）
pub fn try_make_pin_guard<D: Dataset + Send + Sync + 'static>(
    dataset: &Arc<D>,
) -> LoResult<(PinReleaseGuard, Option<u64>)> {
    match dataset.pin_snapshot() {
        Ok(ticket) => {
            let ticket_id = ticket.id;
            let weak = Arc::downgrade(dataset);
            let guard = PinReleaseGuard::from_fn(move || {
                if let Some(ds) = weak.upgrade() {
                    let _ = ds.release_pinned(ticket_id);
                }
            });
            Ok((guard, Some(ticket_id)))
        }
        Err(StorageError::Unsupported) => Ok((PinReleaseGuard::empty(), None)),
        Err(StorageError::PinLimitExceeded(cap)) => Err(LoError::QuotaExceeded(format!(
            "storage pinned snapshot capacity reached ({cap})"
        ))),
        Err(err) => Err(LoError::Storage(format!("pin snapshot failed: {err}"))),
    }
}

/// 进程内活跃 Ephemeral Overlay 记录（独立于 `LoReadCache`，到期自动进墓碑）
#[derive(Debug)]
pub struct ActiveOverlayRecord {
    pub id: String,
    pub base_ref: rena_lo_spi::LoRef,
    pub base_state_gen: u64,
    pub schema_epoch: u64,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub adds: Vec<Quad>,
    pub deletes: Vec<Quad>,
    pub pinned_ticket_id: Option<u64>,
    pub pin_guard: PinReleaseGuard,
}

/// 单数据集 Living Ontology 运行时状态（100% Per-Dataset 物理隔离，无跨库共享可变锁）
#[derive(Debug)]
pub struct DatasetLoRuntime {
    pub dataset_ptr: usize,
    pub write_gate: LoWriteGate,
    pub quota: RwLock<LoQuotaPolicy>,
    pub overlays: RwLock<BTreeMap<String, ActiveOverlayRecord>>,
    pub tombstones: RwLock<TombstoneRing>,
    pub min_next_expiry_ms: AtomicU64,
    pub feed_memo: RwLock<FeedCatchupMemo>,
    pub branch_pins: RwLock<BTreeMap<String, (u64, PinReleaseGuard)>>,
}

impl DatasetLoRuntime {
    pub fn new(dataset_ptr: usize) -> Self {
        Self {
            dataset_ptr,
            write_gate: LoWriteGate::default(),
            quota: RwLock::new(LoQuotaPolicy::default()),
            overlays: RwLock::new(BTreeMap::new()),
            tombstones: RwLock::new(TombstoneRing::default()),
            min_next_expiry_ms: AtomicU64::new(u64::MAX),
            feed_memo: RwLock::new(FeedCatchupMemo::default()),
            branch_pins: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn has_live_pin(&self, branch_name: &str) -> bool {
        self.branch_pins
            .read()
            .map(|m| m.contains_key(branch_name))
            .unwrap_or(false)
    }

    pub fn branch_pin_ticket(&self, branch_name: &str) -> Option<u64> {
        self.branch_pins
            .read()
            .ok()
            .and_then(|m| m.get(branch_name).map(|(tid, _)| *tid))
    }

    pub fn register_branch_pin(&self, branch_name: String, ticket_id: u64, guard: PinReleaseGuard) {
        let old = self
            .branch_pins
            .write()
            .ok()
            .and_then(|mut m| m.insert(branch_name, (ticket_id, guard)));
        drop(old);
    }

    pub fn remove_branch_pin(&self, branch_name: &str) {
        let old = self
            .branch_pins
            .write()
            .ok()
            .and_then(|mut m| m.remove(branch_name));
        drop(old);
    }

    pub fn feed_high_water(&self) -> u64 {
        self.feed_memo.read().map(|m| m.high_water).unwrap_or(0)
    }

    pub fn advance_feed_high_water(&self, gen: u64) {
        if let Ok(mut m) = self.feed_memo.write() {
            m.high_water = m.high_water.max(gen);
        }
    }

    pub fn sync_feed_high_water<D: Dataset>(&self, dataset: &D) {
        if let Ok(snap) = dataset.default_graph() {
            if let (_, Some(last)) = read_feed_watermarks(&snap) {
                self.advance_feed_high_water(last);
            }
        }
    }

    pub fn quota_snapshot(&self) -> LoResult<LoQuotaPolicy> {
        self.quota
            .read()
            .map(|q| q.clone())
            .map_err(|_| LoError::Storage("lo runtime quota lock poisoned".into()))
    }

    pub fn set_quota(&self, policy: LoQuotaPolicy) -> LoResult<()> {
        policy.validate().map_err(|msg| {
            rena_lo_spi::lo_bad_req("/quota", "invalid_quota_policy", msg, "valid LoQuotaPolicy")
        })?;
        let mut guard = self
            .quota
            .write()
            .map_err(|_| LoError::Storage("lo runtime quota lock poisoned".into()))?;
        *guard = policy;
        Ok(())
    }

    pub fn record_tombstones(&self, ids: &[String]) -> LoResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut guard = self
            .tombstones
            .write()
            .map_err(|_| LoError::Storage("lo tombstone ring lock poisoned".into()))?;
        for id in ids {
            guard.record(id.clone());
        }
        Ok(())
    }

    pub fn is_tombstoned(&self, id: &str) -> LoResult<bool> {
        let guard = self
            .tombstones
            .read()
            .map_err(|_| LoError::Storage("lo tombstone ring lock poisoned".into()))?;
        Ok(guard.contains(id))
    }

    pub fn note_expiry(&self, expires_at_ms: u64) {
        self.min_next_expiry_ms
            .fetch_min(expires_at_ms, Ordering::SeqCst);
    }

    pub fn recompute_min_expiry(&self, earliest_branch_exp: Option<u64>) -> LoResult<()> {
        let guard = self
            .overlays
            .read()
            .map_err(|_| LoError::Storage("lo overlays lock poisoned".into()))?;
        let min_ov = guard.values().map(|r| r.expires_at_ms).min();
        drop(guard);
        let next = match (min_ov, earliest_branch_exp) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => u64::MAX,
        };
        self.min_next_expiry_ms.store(next, Ordering::SeqCst);
        Ok(())
    }
}

/// 跨数据集 LO 运行时管理器（仅持短读锁取 Arc，严禁持锁做 IO/释放 Pin）
#[derive(Debug, Default)]
pub struct LoRuntimeManager {
    runtimes: RwLock<BTreeMap<String, Arc<DatasetLoRuntime>>>,
}

impl LoRuntimeManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve(
        &self,
        dataset_name: &str,
        dataset_ptr: usize,
    ) -> LoResult<Arc<DatasetLoRuntime>> {
        {
            let guard = self
                .runtimes
                .read()
                .map_err(|_| LoError::Storage("lo runtime manager lock poisoned".into()))?;
            if let Some(rt) = guard.get(dataset_name) {
                if rt.dataset_ptr == dataset_ptr {
                    return Ok(Arc::clone(rt));
                }
            }
        }
        let fresh = Arc::new(DatasetLoRuntime::new(dataset_ptr));
        let mut stale_overlays: Vec<ActiveOverlayRecord> = Vec::new();
        let mut stale_pins: BTreeMap<String, (u64, PinReleaseGuard)> = BTreeMap::new();
        let ret = {
            let mut guard = self
                .runtimes
                .write()
                .map_err(|_| LoError::Storage("lo runtime manager lock poisoned".into()))?;
            if let Some(existing) = guard.get(dataset_name) {
                if existing.dataset_ptr == dataset_ptr {
                    Arc::clone(existing)
                } else {
                    if let Some(old) = guard.insert(dataset_name.to_string(), Arc::clone(&fresh)) {
                        if let Ok(mut ov) = old.overlays.write() {
                            stale_overlays.extend(std::mem::take(&mut *ov).into_values());
                        }
                        if let Ok(mut bp) = old.branch_pins.write() {
                            stale_pins = std::mem::take(&mut *bp);
                        }
                    }
                    fresh
                }
            } else {
                guard.insert(dataset_name.to_string(), Arc::clone(&fresh));
                fresh
            }
        };
        drop(stale_overlays);
        drop(stale_pins);
        Ok(ret)
    }

    /// 原子筛选到期库句柄（空闲库仅一次原子读，`0` IO）
    pub fn due_runtimes(&self, now_ms: u64) -> Vec<(String, Arc<DatasetLoRuntime>)> {
        let Ok(guard) = self.runtimes.read() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter(|(_, rt)| rt.min_next_expiry_ms.load(Ordering::SeqCst) <= now_ms)
            .map(|(k, rt)| (k.clone(), Arc::clone(rt)))
            .collect()
    }

    /// 删库清理钩子：摘除运行时后在所有锁外释放 overlay 与 Storage Pin
    pub fn evict_dataset(&self, dataset_name: &str) {
        let removed = self
            .runtimes
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(dataset_name));
        if let Some(rt) = removed {
            let drained: Vec<ActiveOverlayRecord> = rt
                .overlays
                .write()
                .ok()
                .map(|mut ov| std::mem::take(&mut *ov).into_values().collect())
                .unwrap_or_default();
            let drained_pins: BTreeMap<String, (u64, PinReleaseGuard)> = rt
                .branch_pins
                .write()
                .ok()
                .map(|mut bp| std::mem::take(&mut *bp))
                .unwrap_or_default();
            drop(drained);
            drop(drained_pins);
        }
    }
}
