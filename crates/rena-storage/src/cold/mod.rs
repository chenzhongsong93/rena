//! `#154` 存储冷热分层压缩引擎：类型、常量与跨层边界契约

pub mod batch_probe;
pub mod block_cache;
pub mod codec;
pub mod cursors;
pub mod format;
pub mod group_count;
#[cfg(not(target_arch = "wasm32"))]
pub mod lifecycle;
pub mod merge;
pub mod morsel_split;
pub mod page_hint;
pub mod range_iter;
pub mod region;
pub mod seek;
pub mod tiered_graph;
pub mod tiered_triple;
pub mod view;
#[cfg(not(target_arch = "wasm32"))]
pub mod writer;
#[cfg(not(target_arch = "wasm32"))]
pub mod writer_par;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod writer_par_enc;

pub use tiered_graph::FrozenGraphRun;
pub use tiered_triple::FrozenTripleRun;

use crate::error::StorageError;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub type ColdScanRows = Vec<(u64, u32, u64)>;

/// 单个冷压缩块固定最大记录数（除尾块外恒为 128，支撑 O(log B) 无解码区间计数跳过）
pub const COLD_BLOCK_CAP: usize = 128;
/// 单侧运行期冷段（`FrozenTripleRun` / `FrozenGraphRun`）最大数量（超出后触发 `major_compact`）
pub const MAX_COLD_RUNS: usize = 4;
/// 自动增量微冻结默认净热插入阈值（40×25k=1M 装载期间仅 3 次轻量冻结，避免尾部全合并抖动）
pub const DEFAULT_COLD_FREEZE_THRESHOLD: usize = 250_000;
/// `ColdRegion::Paged` 64 分片 4KB CLOCK 有界缓存默认字节上限（32 MiB）
pub const DEFAULT_COLD_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 范围扫描超过此块数（`64 * 128 = 8,192` 条）时不再 1-hit 直入缓存（`64 < span <= min(total_blocks/8, 4096)` 走 2-hit 幽灵门卫，超出永久旁路）
pub const COLD_SCAN_BYPASS_BLOCKS: u64 = 64;
/// `#227` 单次 `TwoHit` 扫描硬上限（`4,096` 块 ≈ `16 MiB` / `524,288` 条），防止 `256 MiB` 缓存误放 `WD_C3` 等巨型全表扫描冲刷整池
pub const COLD_SCAN_TWO_HIT_MAX_BLOCKS: u64 = 4_096;
const _: () = assert!(COLD_SCAN_BYPASS_BLOCKS <= COLD_SCAN_TWO_HIT_MAX_BLOCKS);

/// `#226` / `#227` 冷段范围扫描三档缓存准入策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScanCachePolicy {
    Direct,
    TwoHit,
    Bypass,
}

#[inline]
pub(crate) fn classify_scan_policy(
    span_blocks: u64,
    cache: Option<&block_cache::ColdBlockCache>,
) -> ScanCachePolicy {
    let Some(c) = cache.filter(|c| c.is_enabled()) else {
        return ScanCachePolicy::Bypass;
    };
    if span_blocks <= COLD_SCAN_BYPASS_BLOCKS {
        return ScanCachePolicy::Direct;
    }
    let medium_cap =
        (c.total_blocks() / 8).clamp(COLD_SCAN_BYPASS_BLOCKS, COLD_SCAN_TWO_HIT_MAX_BLOCKS);
    if span_blocks <= medium_cap {
        ScanCachePolicy::TwoHit
    } else {
        ScanCachePolicy::Bypass
    }
}
/// 并发冻结追平日志上限（超过后推进 `cold_rebase_floor` 安全放弃）
pub const COLD_REBASE_LOG_MAX_TX: usize = 64;
/// 单事务进入 `cold_rebase_log` 的最大操作数（超过推进 `cold_rebase_floor = txid`）
pub const COLD_REBASE_LOG_MAX_OPS: usize = 1024;

/// `#154` 冷压缩段只读区域访问模式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColdReadMode {
    /// Unix 默认 `Mmap`，Windows 默认 `Paged`，`wasm32` 默认 `InMemory`
    #[default]
    Auto,
    /// Unix `libc::mmap`（非 Unix 平台显式指定返回 `Err(StorageError::Unsupported)`）
    Mmap,
    /// 跨平台独立 8 只读句柄池 + 64 分片 4KB CLOCK 有界页缓存（`wasm32` 不支持）
    Paged,
    /// 全段只读载入 `Arc<[u8]>`（全平台及 `wasm32` 可用）
    InMemory,
}

impl ColdReadMode {
    /// 解析目标平台有效只读模式，非支持组合显式返回 `StorageError::Unsupported`
    pub fn resolve_effective(self) -> Result<Self, StorageError> {
        match self {
            Self::Auto => {
                #[cfg(unix)]
                {
                    Ok(Self::Mmap)
                }
                #[cfg(all(not(unix), not(target_arch = "wasm32")))]
                {
                    Ok(Self::Paged)
                }
                #[cfg(target_arch = "wasm32")]
                {
                    Ok(Self::InMemory)
                }
            }
            Self::Mmap => {
                #[cfg(unix)]
                {
                    Ok(Self::Mmap)
                }
                #[cfg(not(unix))]
                {
                    Err(StorageError::Unsupported)
                }
            }
            Self::Paged => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    Ok(Self::Paged)
                }
                #[cfg(target_arch = "wasm32")]
                {
                    Err(StorageError::Unsupported)
                }
            }
            Self::InMemory => Ok(Self::InMemory),
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "mmap" => Some(Self::Mmap),
            "paged" => Some(Self::Paged),
            "in-memory" | "in_memory" | "inmemory" => Some(Self::InMemory),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mmap => "mmap",
            Self::Paged => "paged",
            Self::InMemory => "in-memory",
        }
    }
}

/// `#154` 诚实可观测冷热内存与文件账本（不与进程 `VmRSS` 混报，冷文件字节按唯一句柄去重）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColdMemoryStats {
    pub cold_tier_enabled: bool,
    pub active_read_mode: ColdReadMode,
    /// 按物理段句柄（唯一路径）去重累加的压缩侧车文件物理字节数
    pub cold_file_bytes: u64,
    /// 等价逻辑未压缩字节估算（`default_cold_records * 72 + named_cold_records * 96`）
    pub logical_uncompressed_bytes: u64,
    /// `logical_uncompressed_bytes / cold_file_bytes`；`cold_file_bytes == 0` 时固定为 `0.0`
    pub compression_ratio: f64,
    pub default_cold_run_count: usize,
    pub named_cold_run_count: usize,
    pub default_cold_records: usize,
    pub named_cold_records: usize,
    pub hot_insert_records: usize,
    pub hot_tombstone_records: usize,
    pub paged_cache_bytes: usize,
    pub decoded_cache_bytes: usize,
    pub decoded_cache_cap_bytes: usize,
    pub minor_freeze_count: u64,
    pub major_compact_count: u64,
    pub block_decode_count: u64,
}

/// 全局冷热运行计数器（挂载于 `DiskDataset` 与段句柄）
#[derive(Debug)]
pub struct ColdRuntimeCounters {
    pub minor_freeze_count: AtomicU64,
    pub major_compact_count: AtomicU64,
    pub block_decode_count: Arc<AtomicU64>,
    pub block_cache: Arc<block_cache::ColdBlockCache>,
}

impl Default for ColdRuntimeCounters {
    fn default() -> Self {
        Self::with_cache_bytes(DEFAULT_COLD_CACHE_MAX_BYTES)
    }
}

impl ColdRuntimeCounters {
    pub fn with_cache_bytes(decoded_cache_bytes: usize) -> Self {
        Self {
            minor_freeze_count: AtomicU64::new(0),
            major_compact_count: AtomicU64::new(0),
            block_decode_count: Arc::new(AtomicU64::new(0)),
            block_cache: Arc::new(block_cache::ColdBlockCache::new(decoded_cache_bytes)),
        }
    }
}

/// 将总 `cold_cache_max_bytes` 拆分为 `(region_cache_bytes, decoded_cache_bytes)`：
/// - `Mmap` / `InMemory` 下底层区域不占 4 KiB 页缓存池，全部预算归已解码块缓存；
/// - `Paged` 下按 50/50 拆分，保证 `Paged + Decoded <= cold_cache_max_bytes`。
#[inline]
pub fn split_cold_cache_budget(mode: ColdReadMode, total_bytes: usize) -> (usize, usize) {
    match mode {
        ColdReadMode::Paged => {
            let decoded = total_bytes / 2;
            (total_bytes - decoded, decoded)
        }
        _ => (total_bytes, total_bytes),
    }
}

pub fn collect_snapshot_handles(
    default_core: &tiered_triple::TieredTripleCore,
    named_core: &tiered_graph::TieredGraphCore,
) -> Vec<Arc<region::ColdSegmentHandle>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in default_core.cold_runs_slice() {
        let ptr = Arc::as_ptr(&r.handle) as usize;
        if seen.insert(ptr) {
            out.push(Arc::clone(&r.handle));
        }
    }
    for r in named_core.cold_runs_slice() {
        let ptr = Arc::as_ptr(&r.handle) as usize;
        if seen.insert(ptr) {
            out.push(Arc::clone(&r.handle));
        }
    }
    out
}

pub fn collect_cold_memory_stats(
    default_core: &tiered_triple::TieredTripleCore,
    named_core: &tiered_graph::TieredGraphCore,
    cold_tier_enabled: bool,
    active_read_mode: ColdReadMode,
    counters: &ColdRuntimeCounters,
) -> ColdMemoryStats {
    let handles = collect_snapshot_handles(default_core, named_core);
    let mut cold_file_bytes = 0u64;
    let mut paged_cache_bytes = 0usize;
    for h in handles {
        cold_file_bytes = cold_file_bytes.saturating_add(h.file_bytes);
        if let Ok(r) = h.region() {
            paged_cache_bytes = paged_cache_bytes.saturating_add(r.cache_resident_bytes());
        }
    }
    let default_cold_records = default_core.cold_total_len;
    let named_cold_records = named_core.cold_total_len;
    let logical_uncompressed_bytes = (default_cold_records as u64)
        .saturating_mul(72)
        .saturating_add((named_cold_records as u64).saturating_mul(96));
    let compression_ratio = if cold_file_bytes == 0 {
        0.0
    } else {
        logical_uncompressed_bytes as f64 / cold_file_bytes as f64
    };
    ColdMemoryStats {
        cold_tier_enabled,
        active_read_mode,
        cold_file_bytes,
        logical_uncompressed_bytes,
        compression_ratio,
        default_cold_run_count: default_core.cold_runs_slice().len(),
        named_cold_run_count: named_core.cold_runs_slice().len(),
        default_cold_records,
        named_cold_records,
        hot_insert_records: default_core.spo.len() + named_core.gspo.len(),
        hot_tombstone_records: default_core.hot_del_spo.len() + named_core.hot_del_gspo.len(),
        paged_cache_bytes,
        decoded_cache_bytes: counters.block_cache.resident_bytes(),
        decoded_cache_cap_bytes: counters.block_cache.max_bytes(),
        minor_freeze_count: counters.minor_freeze_count.load(Ordering::Relaxed),
        major_compact_count: counters.major_compact_count.load(Ordering::Relaxed),
        block_decode_count: counters
            .block_decode_count
            .load(Ordering::Relaxed)
            .saturating_add(counters.block_cache.decode_miss_count()),
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn classify_scan_policy_caps_two_hit_across_cache_budgets() {
        let disabled = block_cache::ColdBlockCache::new(0);
        assert_eq!(classify_scan_policy(1, None), ScanCachePolicy::Bypass);
        assert_eq!(
            classify_scan_policy(1, Some(&disabled)),
            ScanCachePolicy::Bypass
        );

        let c_1m = block_cache::ColdBlockCache::new(1024 * 1024);
        assert_eq!(c_1m.total_blocks(), 256);
        assert_eq!(
            classify_scan_policy(64, Some(&c_1m)),
            ScanCachePolicy::Direct
        );
        assert_eq!(
            classify_scan_policy(65, Some(&c_1m)),
            ScanCachePolicy::Bypass
        );

        let c_16m = block_cache::ColdBlockCache::new(16 * 1024 * 1024);
        assert_eq!(c_16m.total_blocks(), 4_096);
        assert_eq!(
            classify_scan_policy(65, Some(&c_16m)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(512, Some(&c_16m)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(513, Some(&c_16m)),
            ScanCachePolicy::Bypass
        );

        let c_32m = block_cache::ColdBlockCache::new(32 * 1024 * 1024);
        assert_eq!(c_32m.total_blocks(), 8_192);
        assert_eq!(
            classify_scan_policy(1_024, Some(&c_32m)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(1_025, Some(&c_32m)),
            ScanCachePolicy::Bypass
        );

        let c_128m = block_cache::ColdBlockCache::new(128 * 1024 * 1024);
        assert_eq!(c_128m.total_blocks(), 32_768);
        assert_eq!(
            classify_scan_policy(4_096, Some(&c_128m)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(4_097, Some(&c_128m)),
            ScanCachePolicy::Bypass
        );

        let c_256m = block_cache::ColdBlockCache::new(256 * 1024 * 1024);
        assert_eq!(c_256m.total_blocks(), 65_536);
        assert_eq!(
            classify_scan_policy(4_096, Some(&c_256m)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(4_097, Some(&c_256m)),
            ScanCachePolicy::Bypass
        );
        assert_eq!(
            classify_scan_policy(32_562, Some(&c_256m)),
            ScanCachePolicy::Bypass
        );

        let c_1g = block_cache::ColdBlockCache::new(1024 * 1024 * 1024);
        assert_eq!(
            classify_scan_policy(4_096, Some(&c_1g)),
            ScanCachePolicy::TwoHit
        );
        assert_eq!(
            classify_scan_policy(4_097, Some(&c_1g)),
            ScanCachePolicy::Bypass
        );
    }
}
