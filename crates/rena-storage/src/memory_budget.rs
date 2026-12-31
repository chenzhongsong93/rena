//! `#192` 统一可配置内存总预算控制器（`MemoryBudgetPlan`）
//!
//! 当 `--memory-budget-mb = M`（`>= 64`）启用时，按 `max(20%·M, 32 MiB)` 保留与
//! 池内 `34/15/12/10/11/6/6/3/3`（`M = 64` 实算和 `32 + 27 = 59 <= 64`）比例推导全部
//! 查询/缓存上限，并联动收敛冻结阈值、`dict_logged`、WAL 检查点与检查点并发度；
//! `0` / 缺省保持既有默认零回归，`< 64 && != 0` 启动 Fail-Fast。

use crate::cold::{DEFAULT_COLD_CACHE_MAX_BYTES, DEFAULT_COLD_FREEZE_THRESHOLD};
use crate::error::StorageError;
use crate::node::{
    DEFAULT_DICT_CACHE_MAX_BYTES, DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES,
    DEFAULT_DICT_FREEZE_THRESHOLD, DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES,
    DEFAULT_PAGE_CACHE_MAX_BYTES,
};

pub const MIN_MEMORY_BUDGET_MB: usize = 64;
pub const DEFAULT_WAL_CHECKPOINT_MB: usize = 1024;
pub const DEFAULT_WAL_CHECKPOINT_BYTES: u64 = (DEFAULT_WAL_CHECKPOINT_MB as u64) * 1024 * 1024;
pub const DEFAULT_DICT_LOGGED_MAX_ENTRIES: usize = 524_288;
pub const DEFAULT_IFA_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_RDF12_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_RDF12_FREEZE_THRESHOLD: usize = 250_000;
pub const DEFAULT_AUX_CACHE_MAX_MB: usize = 128;
pub const DEFAULT_GLOBAL_QUERY_MEMORY_MB: usize = 2048;
/// `--memory-budget-mb` 自动派生冷块解码缓存的默认软顶（`256 MiB`，约 `65,536` 热块）：
/// - `m <= 1,611 MiB`（整百 `1,600 MiB`）相对 `#224` 旧软顶（`128 MiB`）零变化；
/// - `m <= 3,211 MiB`（整百 `3,200 MiB`，`pool_mb <= 2,569 MiB`）按 `pool_mb` 的 `10%` 完整派生不受此软顶截断；
/// - `m >= 3,212 MiB` 钳位于 `256 MiB`（`Mmap`/`InMemory` 全归解码缓存，`Paged` 50/50 拆分为 `128+128 MiB`）；
/// - 显式 `--cold-cache-max-mb`（含 `0`）始终优先。
pub const DEFAULT_DERIVED_COLD_CACHE_CAP_MB: usize = 256;

/// 显式 `Option<T>` 覆盖集：用于无歧义落实 `CLI > Env > Budget > Default` 优先级
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryBudgetOverrides {
    pub memory_budget_mb: Option<usize>,
    pub global_query_memory_mb: Option<usize>,
    pub dict_cache_max_mb: Option<usize>,
    pub dict_forward_cache_max_mb: Option<usize>,
    pub cold_cache_max_mb: Option<usize>,
    pub aux_cache_max_mb: Option<usize>,
    pub dict_str_index_cache_max_mb: Option<usize>,
    pub page_cache_max_mb: Option<usize>,
    pub ifa_cache_max_mb: Option<usize>,
    pub rdf12_cache_max_mb: Option<usize>,
    pub cold_freeze_threshold: Option<usize>,
    pub dict_freeze_threshold: Option<usize>,
    pub rdf12_freeze_threshold: Option<usize>,
    pub dict_logged_max_entries: Option<usize>,
    pub wal_checkpoint_mb: Option<usize>,
    pub checkpoint_max_parallel_writers: Option<usize>,
}

/// 求解后的全系统有效内存治理配额
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudgetPlan {
    pub budget_mb: usize,
    pub reserve_mb: usize,
    pub pool_mb: usize,
    pub global_query_memory_mb: usize,
    pub dict_cache_max_mb: usize,
    pub dict_forward_cache_max_mb: usize,
    pub cold_cache_max_mb: usize,
    pub aux_cache_max_mb: usize,
    pub dict_str_index_cache_max_mb: usize,
    pub page_cache_max_mb: usize,
    pub ifa_cache_max_mb: usize,
    pub rdf12_cache_max_mb: usize,
    pub cold_freeze_threshold: usize,
    pub dict_freeze_threshold: usize,
    pub rdf12_freeze_threshold: usize,
    pub dict_logged_max_entries: usize,
    pub wal_checkpoint_mb: usize,
    pub checkpoint_max_parallel_writers: usize,
    pub allocated_pool_mb: usize,
    pub over_budget: bool,
}

#[inline]
fn share(pool_mb: usize, pct: usize) -> usize {
    (pool_mb.saturating_mul(pct) / 100).max(1)
}

impl MemoryBudgetPlan {
    /// 按 `CLI/Env Option > Budget 派生 > 既有 Default` 计算并校验内存预算方案
    pub fn resolve(ov: MemoryBudgetOverrides) -> Result<Self, StorageError> {
        let m = ov.memory_budget_mb.unwrap_or(0);
        if m > 0 && m < MIN_MEMORY_BUDGET_MB {
            return Err(StorageError::InvalidArgument(format!(
                "memory_budget_mb={m} 非法：若启用预算控制，至少需 {MIN_MEMORY_BUDGET_MB} MiB（0 表示使用既有默认配额）"
            )));
        }
        let legacy_dict_mb = DEFAULT_DICT_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_page_mb = DEFAULT_PAGE_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_cold_mb = DEFAULT_COLD_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_fwd_mb = DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_str_mb = DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_ifa_mb = DEFAULT_IFA_CACHE_MAX_BYTES / (1024 * 1024);
        let legacy_rdf12_mb = DEFAULT_RDF12_CACHE_MAX_BYTES / (1024 * 1024);

        if m == 0 {
            let global_query_memory_mb = ov
                .global_query_memory_mb
                .unwrap_or(DEFAULT_GLOBAL_QUERY_MEMORY_MB);
            let dict_cache_max_mb = ov.dict_cache_max_mb.unwrap_or(legacy_dict_mb);
            let dict_forward_cache_max_mb = ov.dict_forward_cache_max_mb.unwrap_or(legacy_fwd_mb);
            let cold_cache_max_mb = ov.cold_cache_max_mb.unwrap_or(legacy_cold_mb);
            let aux_cache_max_mb = ov.aux_cache_max_mb.unwrap_or(DEFAULT_AUX_CACHE_MAX_MB);
            let dict_str_index_cache_max_mb =
                ov.dict_str_index_cache_max_mb.unwrap_or(legacy_str_mb);
            let page_cache_max_mb = ov.page_cache_max_mb.unwrap_or(legacy_page_mb);
            let ifa_cache_max_mb = ov.ifa_cache_max_mb.unwrap_or(legacy_ifa_mb);
            let rdf12_cache_max_mb = ov.rdf12_cache_max_mb.unwrap_or(legacy_rdf12_mb);
            let allocated_pool_mb = global_query_memory_mb
                + dict_cache_max_mb
                + dict_forward_cache_max_mb
                + cold_cache_max_mb
                + aux_cache_max_mb
                + dict_str_index_cache_max_mb
                + page_cache_max_mb
                + ifa_cache_max_mb
                + rdf12_cache_max_mb;
            return Ok(Self {
                budget_mb: 0,
                reserve_mb: 0,
                pool_mb: 0,
                global_query_memory_mb,
                dict_cache_max_mb,
                dict_forward_cache_max_mb,
                cold_cache_max_mb,
                aux_cache_max_mb,
                dict_str_index_cache_max_mb,
                page_cache_max_mb,
                ifa_cache_max_mb,
                rdf12_cache_max_mb,
                cold_freeze_threshold: ov
                    .cold_freeze_threshold
                    .unwrap_or(DEFAULT_COLD_FREEZE_THRESHOLD),
                dict_freeze_threshold: ov
                    .dict_freeze_threshold
                    .unwrap_or(DEFAULT_DICT_FREEZE_THRESHOLD),
                rdf12_freeze_threshold: ov
                    .rdf12_freeze_threshold
                    .unwrap_or(DEFAULT_RDF12_FREEZE_THRESHOLD),
                dict_logged_max_entries: ov
                    .dict_logged_max_entries
                    .unwrap_or(DEFAULT_DICT_LOGGED_MAX_ENTRIES),
                wal_checkpoint_mb: ov.wal_checkpoint_mb.unwrap_or(DEFAULT_WAL_CHECKPOINT_MB),
                checkpoint_max_parallel_writers: ov.checkpoint_max_parallel_writers.unwrap_or(0),
                allocated_pool_mb,
                over_budget: false,
            });
        }

        let reserve_mb = (m.saturating_mul(20) / 100).max(32);
        let pool_mb = m - reserve_mb;
        let global_query_memory_mb = ov
            .global_query_memory_mb
            .unwrap_or_else(|| share(pool_mb, 34));
        let dict_cache_max_mb = ov.dict_cache_max_mb.unwrap_or_else(|| share(pool_mb, 15));
        let dict_forward_cache_max_mb = ov
            .dict_forward_cache_max_mb
            .unwrap_or_else(|| share(pool_mb, 12));
        let cold_cache_max_mb = ov
            .cold_cache_max_mb
            .unwrap_or_else(|| share(pool_mb, 10).min(DEFAULT_DERIVED_COLD_CACHE_CAP_MB));
        let aux_cache_max_mb = ov.aux_cache_max_mb.unwrap_or_else(|| share(pool_mb, 11));
        let dict_str_index_cache_max_mb = ov
            .dict_str_index_cache_max_mb
            .unwrap_or_else(|| share(pool_mb, 6));
        let page_cache_max_mb = ov.page_cache_max_mb.unwrap_or_else(|| share(pool_mb, 6));
        let ifa_cache_max_mb = ov.ifa_cache_max_mb.unwrap_or_else(|| share(pool_mb, 3));
        let rdf12_cache_max_mb = ov.rdf12_cache_max_mb.unwrap_or_else(|| share(pool_mb, 3));

        let freeze_default = if m <= 512 {
            100_000
        } else if m <= 1536 {
            200_000
        } else {
            250_000
        };
        let logged_default = if m <= 512 {
            65_536
        } else if m <= 1536 {
            131_072
        } else {
            262_144
        };
        let parallel_default = if m <= 1024 {
            1
        } else if m <= 2048 {
            2
        } else {
            4
        };
        let wal_ckpt_default = m.clamp(512, 2048);

        let allocated_pool_mb = global_query_memory_mb
            .saturating_add(dict_cache_max_mb)
            .saturating_add(dict_forward_cache_max_mb)
            .saturating_add(cold_cache_max_mb)
            .saturating_add(aux_cache_max_mb)
            .saturating_add(dict_str_index_cache_max_mb)
            .saturating_add(page_cache_max_mb)
            .saturating_add(ifa_cache_max_mb)
            .saturating_add(rdf12_cache_max_mb);
        let over_budget = reserve_mb.saturating_add(allocated_pool_mb) > m;
        if over_budget {
            tracing::warn!(
                budget_mb = m,
                reserve_mb,
                allocated_pool_mb,
                global_query_memory_mb,
                dict_cache_max_mb,
                dict_forward_cache_max_mb,
                cold_cache_max_mb,
                aux_cache_max_mb,
                dict_str_index_cache_max_mb,
                page_cache_max_mb,
                ifa_cache_max_mb,
                rdf12_cache_max_mb,
                "显式内存覆盖项导致保留区 + 子系统缓存配额超出总预算上限"
            );
        }

        Ok(Self {
            budget_mb: m,
            reserve_mb,
            pool_mb,
            global_query_memory_mb,
            dict_cache_max_mb,
            dict_forward_cache_max_mb,
            cold_cache_max_mb,
            aux_cache_max_mb,
            dict_str_index_cache_max_mb,
            page_cache_max_mb,
            ifa_cache_max_mb,
            rdf12_cache_max_mb,
            cold_freeze_threshold: ov.cold_freeze_threshold.unwrap_or(freeze_default),
            dict_freeze_threshold: ov.dict_freeze_threshold.unwrap_or(freeze_default),
            rdf12_freeze_threshold: ov.rdf12_freeze_threshold.unwrap_or(freeze_default),
            dict_logged_max_entries: ov.dict_logged_max_entries.unwrap_or(logged_default),
            wal_checkpoint_mb: ov.wal_checkpoint_mb.unwrap_or(wal_ckpt_default),
            checkpoint_max_parallel_writers: ov
                .checkpoint_max_parallel_writers
                .unwrap_or(parallel_default),
            allocated_pool_mb,
            over_budget,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_budget_below_64_and_preserve_0_defaults() {
        for bad in [1usize, 32, 63] {
            let err = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
                memory_budget_mb: Some(bad),
                ..Default::default()
            })
            .unwrap_err();
            assert!(matches!(err, StorageError::InvalidArgument(_)));
        }
        let legacy = MemoryBudgetPlan::resolve(MemoryBudgetOverrides::default()).unwrap();
        assert_eq!(legacy.budget_mb, 0);
        assert_eq!(
            legacy.global_query_memory_mb,
            DEFAULT_GLOBAL_QUERY_MEMORY_MB
        );
        assert_eq!(legacy.wal_checkpoint_mb, DEFAULT_WAL_CHECKPOINT_MB);
        assert_eq!(legacy.checkpoint_max_parallel_writers, 0);
    }

    #[test]
    fn floor_m64_and_arbitrary_budgets_never_exceed_budget() {
        for m in [64usize, 128, 512, 640, 1280, 2048, 4096] {
            let p = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
                memory_budget_mb: Some(m),
                ..Default::default()
            })
            .unwrap();
            assert!(!p.over_budget, "budget m={m} overflowed: {p:?}");
            assert!(p.reserve_mb + p.allocated_pool_mb <= m);
        }
        let p64 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(64),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(p64.reserve_mb, 32);
        assert_eq!(p64.allocated_pool_mb, 27);
        assert_eq!(p64.wal_checkpoint_mb, 512);

        let ov = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(128),
            dict_cache_max_mb: Some(256),
            ..Default::default()
        })
        .unwrap();
        assert!(ov.over_budget);
        assert_eq!(ov.dict_cache_max_mb, 256);

        let p1024 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(1_024),
            ..Default::default()
        })
        .unwrap();
        assert!(!p1024.over_budget);
        assert_eq!(p1024.cold_cache_max_mb, p1024.pool_mb * 10 / 100);
        assert!(p1024.cold_cache_max_mb < DEFAULT_DERIVED_COLD_CACHE_CAP_MB);

        // 精确边界：<= 1611 相对旧 128 MiB 零变化；3199 首达 256；3212 首次发生 257 -> 256 截断
        for (m, expected_cold) in [
            (1_611usize, 128usize),
            (1_612, 129),
            (3_198, 255),
            (3_199, 256),
            (3_200, 256),
            (3_211, 256),
            (3_212, 256),
        ] {
            let p = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
                memory_budget_mb: Some(m),
                ..Default::default()
            })
            .unwrap();
            assert!(!p.over_budget, "budget m={m} overflowed");
            assert_eq!(p.cold_cache_max_mb, expected_cold, "budget m={m}");
        }

        let p15360 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(15_360),
            ..Default::default()
        })
        .unwrap();
        assert!(!p15360.over_budget);
        assert_eq!(p15360.cold_cache_max_mb, 256);
        assert_eq!(p15360.cold_cache_max_mb, DEFAULT_DERIVED_COLD_CACHE_CAP_MB);

        let p15360_zero = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(15_360),
            cold_cache_max_mb: Some(0),
            ..Default::default()
        })
        .unwrap();
        assert!(!p15360_zero.over_budget);
        assert_eq!(p15360_zero.cold_cache_max_mb, 0);
        let p15360_ov = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
            memory_budget_mb: Some(15_360),
            cold_cache_max_mb: Some(512),
            ..Default::default()
        })
        .unwrap();
        assert!(!p15360_ov.over_budget);
        assert_eq!(p15360_ov.cold_cache_max_mb, 512);
    }
}
