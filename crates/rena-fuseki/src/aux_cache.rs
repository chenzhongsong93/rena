//! 跨数据集五辅助缓存统一预算协调器（`#148` M1 + `#152` T-09/T-13）
//!
//! 将 `ec_cache`、`stats_cache`、`srl_rulesets_cache`、`shacl_incremental_cache`、
//! `hot_reasoner_cache` 纳入同一全局字节上界（`--aux-cache-max-mb`，默认 `128 MiB` 合计）
//! 与每表独立软条目上限（默认 `256` 条），实现跨表全局 LRU 驱逐、超大单项旁路、
//! 替换与删库原子核销。
//!
//! 锁纪律：本模块内部锁为纯叶锁，永不嵌套上层缓存或 `DatasetRegistry` 锁，
//! 也绝不在锁内执行存储 I/O 或统计重算；`lru_seq`（访问刷新序）与 `budget_seq`
//! （准入单调不可变序号）彻底分离。

use std::collections::HashMap;
use std::sync::Mutex;

/// 默认辅助缓存合计预算：128 MiB
pub const DEFAULT_AUX_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// 默认单表软条目上限（防止极小条目堆满哈希桶）
pub const DEFAULT_AUX_CACHE_MAX_ENTRIES_PER_TABLE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableKind {
    Ec = 0,
    Stats = 1,
    Srl = 2,
    Shacl = 3,
    HotReasoner = 4,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AuxCacheKey {
    Ec(String, String),
    Stats(String),
    Srl(String, String),
    Shacl(String, String),
    HotReasoner(String),
}

impl AuxCacheKey {
    #[inline]
    fn kind(&self) -> TableKind {
        match self {
            AuxCacheKey::Ec(_, _) => TableKind::Ec,
            AuxCacheKey::Stats(_) => TableKind::Stats,
            AuxCacheKey::Srl(_, _) => TableKind::Srl,
            AuxCacheKey::Shacl(_, _) => TableKind::Shacl,
            AuxCacheKey::HotReasoner(_) => TableKind::HotReasoner,
        }
    }

    #[inline]
    fn dataset(&self) -> &str {
        match self {
            AuxCacheKey::Ec(ds, _) => ds.as_str(),
            AuxCacheKey::Stats(ds) => ds.as_str(),
            AuxCacheKey::Srl(ds, _) => ds.as_str(),
            AuxCacheKey::Shacl(ds, _) => ds.as_str(),
            AuxCacheKey::HotReasoner(ds) => ds.as_str(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuxCacheBudgetStats {
    pub total_bytes: usize,
    pub max_total_bytes: usize,
    pub ec_entries: usize,
    pub stats_entries: usize,
    pub srl_entries: usize,
    pub evictions: u64,
    pub oversized_bypasses: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmitOutcome {
    Admitted {
        seq: u64,
        victims: Vec<(AuxCacheKey, u64)>,
    },
    OversizedBypass {
        stale_victim: Option<(AuxCacheKey, u64)>,
    },
}

#[derive(Clone, Copy, Debug)]
struct AuxBudgetEntry {
    bytes: usize,
    lru_seq: u64,
    budget_seq: u64,
}

struct AuxBudgetInner {
    max_total_bytes: usize,
    max_entries_per_table: usize,
    total_bytes: usize,
    counts: [usize; 5],
    seq: u64,
    entries: HashMap<AuxCacheKey, AuxBudgetEntry>,
    evictions: u64,
    oversized_bypasses: u64,
}

pub(crate) struct AuxCacheBudget {
    inner: Mutex<AuxBudgetInner>,
}

impl AuxCacheBudget {
    pub(crate) fn new(max_total_bytes: usize, max_entries_per_table: usize) -> Self {
        Self {
            inner: Mutex::new(AuxBudgetInner {
                max_total_bytes,
                max_entries_per_table,
                total_bytes: 0,
                counts: [0; 5],
                seq: 0,
                entries: HashMap::new(),
                evictions: 0,
                oversized_bypasses: 0,
            }),
        }
    }

    pub(crate) fn set_limits(&self, max_total_bytes: usize, max_entries_per_table: usize) {
        if let Ok(mut g) = self.inner.lock() {
            g.max_total_bytes = max_total_bytes;
            g.max_entries_per_table = max_entries_per_table;
        }
    }

    /// 命中刷新 LRU 访问序（叶锁 O(1)，争用时非阻塞跳过近似 LRU；绝不改写 `budget_seq`）
    pub(crate) fn touch(&self, key: &AuxCacheKey) {
        if let Ok(mut g) = self.inner.try_lock() {
            let inner = &mut *g;
            if let Some(entry) = inner.entries.get_mut(key) {
                let next = inner.seq.wrapping_add(1).max(1);
                inner.seq = next;
                entry.lru_seq = next;
            }
        }
    }

    /// 命中 Stats 缓存时无阻塞刷新 LRU 序；争用时直接跳过并避免堆 `String` 分配。
    pub(crate) fn touch_stats(&self, ds: &str) {
        let Ok(mut g) = self.inner.try_lock() else {
            return;
        };
        let inner = &mut *g;
        if inner.entries.is_empty() {
            return;
        }
        let key = AuxCacheKey::Stats(ds.to_string());
        if let Some(entry) = inner.entries.get_mut(&key) {
            let next = inner.seq.wrapping_add(1).max(1);
            inner.seq = next;
            entry.lru_seq = next;
        }
    }

    /// 准入新条目或替换已有条目并绑定不可变 `budget_seq`：
    /// - 禁用（`max_total_bytes == 0` / `max_entries_per_table == 0`）或单条 `bytes > max_total_bytes`
    ///   走 `OversizedBypass { stale_victim }`，若存在同名旧小项同时摘除并带出 `(key, old_budget_seq)`；
    /// - 否则分配新 `budget_seq` 并返回需要物理摘除的 `(AuxCacheKey, victim_budget_seq)`。
    pub(crate) fn admit_with_seq(&self, key: AuxCacheKey, bytes: usize) -> AdmitOutcome {
        let Ok(mut g) = self.inner.lock() else {
            return AdmitOutcome::OversizedBypass { stale_victim: None };
        };
        let cost = bytes.max(64);
        if g.max_total_bytes == 0 || g.max_entries_per_table == 0 {
            let stale_victim = g.entries.remove(&key).map(|old| {
                g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
                let kind_idx = key.kind() as usize;
                g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
                (key, old.budget_seq)
            });
            return AdmitOutcome::OversizedBypass { stale_victim };
        }
        if cost > g.max_total_bytes {
            g.oversized_bypasses += 1;
            let stale_victim = g.entries.remove(&key).map(|old| {
                g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
                let kind_idx = key.kind() as usize;
                g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
                (key, old.budget_seq)
            });
            return AdmitOutcome::OversizedBypass { stale_victim };
        }

        let kind_idx = key.kind() as usize;
        if let Some(old) = g.entries.remove(&key) {
            g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
            g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
        }

        let mut victims: Vec<(AuxCacheKey, u64)> = Vec::new();

        // 1) 单表软条目上限驱逐（同表最冷 lru_seq 项）
        while g.counts[kind_idx] >= g.max_entries_per_table {
            let victim = g
                .entries
                .iter()
                .filter(|(k, _)| k.kind() as usize == kind_idx)
                .min_by_key(|(_, e)| e.lru_seq)
                .map(|(k, _)| k.clone());
            let Some(vk) = victim else { break };
            if let Some(ve) = g.entries.remove(&vk) {
                g.total_bytes = g.total_bytes.saturating_sub(ve.bytes);
                g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
                g.evictions += 1;
                victims.push((vk, ve.budget_seq));
            }
        }

        // 2) 跨五表全局字节预算 LRU 驱逐
        while !g.entries.is_empty() && g.total_bytes.saturating_add(cost) > g.max_total_bytes {
            let victim = g
                .entries
                .iter()
                .min_by_key(|(_, e)| e.lru_seq)
                .map(|(k, _)| k.clone());
            let Some(vk) = victim else { break };
            if let Some(ve) = g.entries.remove(&vk) {
                let vk_kind = vk.kind() as usize;
                g.total_bytes = g.total_bytes.saturating_sub(ve.bytes);
                g.counts[vk_kind] = g.counts[vk_kind].saturating_sub(1);
                g.evictions += 1;
                victims.push((vk, ve.budget_seq));
            }
        }

        let next = g.seq.wrapping_add(1).max(1);
        g.seq = next;
        g.entries.insert(
            key,
            AuxBudgetEntry {
                bytes: cost,
                lru_seq: next,
                budget_seq: next,
            },
        );
        g.total_bytes = g.total_bytes.saturating_add(cost);
        g.counts[kind_idx] += 1;
        AdmitOutcome::Admitted { seq: next, victims }
    }

    /// 精确按序号摘除（Step 3 单调拒收退款 / 默认图全条摘除：仅当 `entry.budget_seq == expected_seq` 才核销）
    pub(crate) fn remove_if_seq(&self, key: &AuxCacheKey, expected_seq: u64) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        if g.entries
            .get(key)
            .is_none_or(|e| e.budget_seq != expected_seq)
        {
            return false;
        }
        if let Some(old) = g.entries.remove(key) {
            let kind_idx = key.kind() as usize;
            g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
            g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
            return true;
        }
        false
    }

    /// 核对当前 `key` 在预算账本内是否仍存活且绑定指定 `expected_seq`（仅测试断言用）
    #[cfg(test)]
    pub(crate) fn is_seq_live(&self, key: &AuxCacheKey, expected_seq: u64) -> bool {
        let Ok(g) = self.inner.lock() else {
            return false;
        };
        g.entries
            .get(key)
            .is_some_and(|e| e.budget_seq == expected_seq)
    }

    /// 删库清理：移除目标 dataset 全部五表记账并原子核销字节
    pub(crate) fn remove_dataset(&self, ds: &str) {
        if let Ok(mut g) = self.inner.lock() {
            let keys: Vec<AuxCacheKey> = g
                .entries
                .keys()
                .filter(|k| k.dataset() == ds)
                .cloned()
                .collect();
            for k in keys {
                if let Some(old) = g.entries.remove(&k) {
                    let kind_idx = k.kind() as usize;
                    g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
                    g.counts[kind_idx] = g.counts[kind_idx].saturating_sub(1);
                }
            }
        }
    }

    pub(crate) fn stats(&self) -> AuxCacheBudgetStats {
        let Ok(g) = self.inner.lock() else {
            return AuxCacheBudgetStats::default();
        };
        AuxCacheBudgetStats {
            total_bytes: g.total_bytes,
            max_total_bytes: g.max_total_bytes,
            ec_entries: g.counts[TableKind::Ec as usize],
            stats_entries: g.counts[TableKind::Stats as usize],
            srl_entries: g.counts[TableKind::Srl as usize],
            evictions: g.evictions,
            oversized_bypasses: g.oversized_bypasses,
        }
    }

    /// 扩展二表条目计数诊断视图：`(shacl_entries, hot_reasoner_entries)`
    pub(crate) fn extra_table_counts(&self) -> (usize, usize) {
        let Ok(g) = self.inner.lock() else {
            return (0, 0);
        };
        (
            g.counts[TableKind::Shacl as usize],
            g.counts[TableKind::HotReasoner as usize],
        )
    }
}

/// 估算单条 `Term` 的堆字节占用（含结构固定开销）
#[inline]
pub(crate) fn estimate_term_bytes(t: &rena_rdf::term::Term) -> usize {
    use rena_rdf::term::Term;
    match t {
        Term::NamedNode(nn) => 32 + nn.0.len(),
        Term::BlankNode(b) => 32 + b.len(),
        Term::Literal(lit) => {
            64 + lit.lexical.len()
                + lit.datatype.as_ref().map_or(0, |d| 32 + d.0.len())
                + lit.lang.as_ref().map_or(0, |l| l.len())
        }
        Term::Triple(tt) => {
            48 + estimate_term_bytes(tt.s()) + 32 + tt.p.0.len() + estimate_term_bytes(tt.o())
        }
    }
}

/// 估算单条 `Quad` 的堆字节占用
#[inline]
pub(crate) fn estimate_quad_bytes(q: &rena_rdf::term::Quad) -> usize {
    48 + q.g.as_ref().map_or(0, |g| 32 + g.0.len())
        + estimate_term_bytes(&q.s)
        + 32
        + q.p.0.len()
        + estimate_term_bytes(&q.o)
}

#[cfg(test)]
mod i152_tests {
    use super::*;

    #[test]
    fn five_table_budget_separates_lru_from_budget_seq_and_supports_oversized_stale_victim() {
        let budget = AuxCacheBudget::new(4096, 8);
        let k_shacl = AuxCacheKey::Shacl("ds1".into(), "http://ex/shapes".into());
        let k_hot = AuxCacheKey::HotReasoner("ds1".into());
        let k_srl = AuxCacheKey::Srl("ds1".into(), "r1".into());

        let seq_sh = match budget.admit_with_seq(k_shacl.clone(), 1500) {
            AdmitOutcome::Admitted { seq, victims } => {
                assert!(victims.is_empty());
                seq
            }
            AdmitOutcome::OversizedBypass { .. } => panic!("must admit"),
        };
        assert_eq!(budget.extra_table_counts(), (1, 0));

        // touch updates lru_seq ONLY; budget_seq stays immutable so is_seq_live remains true
        budget.touch(&k_shacl);
        assert!(budget.is_seq_live(&k_shacl, seq_sh));

        let seq_hot = match budget.admit_with_seq(k_hot.clone(), 1500) {
            AdmitOutcome::Admitted { seq, .. } => seq,
            AdmitOutcome::OversizedBypass { .. } => panic!("must admit"),
        };
        assert_eq!(budget.extra_table_counts(), (1, 1));

        // Admitting k_srl forces eviction; k_shacl was touched AFTER k_hot? No, k_hot was inserted
        // after touch(k_shacl), so k_shacl is oldest -> victim must carry exact seq_sh!
        let seq_srl = match budget.admit_with_seq(k_srl.clone(), 1500) {
            AdmitOutcome::Admitted { seq, victims } => {
                assert!(victims.contains(&(k_shacl.clone(), seq_sh)));
                seq
            }
            AdmitOutcome::OversizedBypass { .. } => panic!("must admit"),
        };
        assert!(!budget.is_seq_live(&k_shacl, seq_sh));
        assert!(budget.is_seq_live(&k_srl, seq_srl));

        // Oversized replacement of k_hot must emit OversizedBypass { stale_victim: Some((k_hot, seq_hot)) }
        match budget.admit_with_seq(k_hot.clone(), 8192) {
            AdmitOutcome::OversizedBypass { stale_victim } => {
                assert_eq!(stale_victim, Some((k_hot.clone(), seq_hot)));
            }
            AdmitOutcome::Admitted { .. } => panic!("must bypass oversized"),
        }
        assert!(!budget.is_seq_live(&k_hot, seq_hot));

        // remove_if_seq with stale seq must be a no-op; matching seq removes it
        assert!(!budget.remove_if_seq(&k_srl, seq_srl + 99));
        assert!(budget.is_seq_live(&k_srl, seq_srl));
        assert!(budget.remove_if_seq(&k_srl, seq_srl));
        assert_eq!(budget.stats().total_bytes, 0);
        assert_eq!(budget.extra_table_counts(), (0, 0));

        // remove_dataset clears all 5 table kinds
        let _ = budget.admit_with_seq(AuxCacheKey::Ec("ds2".into(), "d".into()), 512);
        let _ = budget.admit_with_seq(AuxCacheKey::Stats("ds2".into()), 512);
        let _ = budget.admit_with_seq(AuxCacheKey::Shacl("ds2".into(), "s".into()), 512);
        let _ = budget.admit_with_seq(AuxCacheKey::HotReasoner("ds2".into()), 512);
        budget.remove_dataset("ds2");
        assert_eq!(budget.stats().total_bytes, 0);
        assert_eq!(budget.extra_table_counts(), (0, 0));
    }
}
