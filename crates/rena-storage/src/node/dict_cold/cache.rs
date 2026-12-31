//! `#191` 独立 64 分片有界 CLOCK 词典索引缓存（不膨胀 `node/clock_cache.rs`）
//!
//! 严格叶锁契约：
//! - 共享读锁命中仅置 `AtomicBool` 引用位（零写锁争用）；
//! - 按字节配额驱逐（`shard_byte_cap` 对齐 `#148` 策略）：单项超单分片预算安全跳过；
//! - 支持 `remove(&key)`（供 `remove_term` 在 `forward_hot` 写锁内就地剔除防删复活）与 `clear()`。

use crate::node::clock_cache::shard_byte_cap;
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// `ClockForwardShard` 单项估算字节预算（`[u8; 40]` 键 + `TermId` + CLOCK/Map 索引负载）
const FORWARD_CACHE_ENTRY_BYTES: usize = 96;
/// `ClockStrIndexShard` 单项估算字节预算（`u128` 键 + `StrLoc` + CLOCK/Map 索引负载）
const STR_INDEX_CACHE_ENTRY_BYTES: usize = 64;

macro_rules! define_clock_dict_shard {
    ($shard_name:ident, $entry_name:ident, $key_ty:ty, $val_ty:ty, $entry_bytes:expr) => {
        struct $entry_name {
            key: $key_ty,
            val: $val_ty,
            ref_bit: AtomicBool,
        }

        pub(crate) struct $shard_name {
            entries: Vec<$entry_name>,
            index: HashMap<$key_ty, usize>,
            hand: usize,
            max_bytes: usize,
        }

        impl $shard_name {
            pub fn new(max_bytes: usize) -> Self {
                Self {
                    entries: Vec::new(),
                    index: HashMap::new(),
                    hand: 0,
                    max_bytes,
                }
            }

            #[inline]
            pub fn get(&self, key: &$key_ty) -> Option<$val_ty> {
                let &idx = self.index.get(key)?;
                let entry = &self.entries[idx];
                if !entry.ref_bit.load(Ordering::Relaxed) {
                    entry.ref_bit.store(true, Ordering::Relaxed);
                }
                Some(entry.val)
            }

            pub fn insert(&mut self, key: $key_ty, val: $val_ty) {
                if self.max_bytes < $entry_bytes {
                    return;
                }
                if let Some(&idx) = self.index.get(&key) {
                    self.entries[idx].val = val;
                    self.entries[idx].ref_bit.store(true, Ordering::Relaxed);
                    return;
                }
                let max_entries = self.max_bytes / $entry_bytes;
                while !self.entries.is_empty() && self.entries.len() >= max_entries {
                    if self.hand >= self.entries.len() {
                        self.hand = 0;
                    }
                    if self.entries[self.hand]
                        .ref_bit
                        .swap(false, Ordering::Relaxed)
                    {
                        self.hand += 1;
                        if self.hand >= self.entries.len() {
                            self.hand = 0;
                        }
                        continue;
                    }
                    let victim_idx = self.hand;
                    let victim_key = self.entries[victim_idx].key;
                    self.index.remove(&victim_key);
                    self.entries.swap_remove(victim_idx);
                    if victim_idx < self.entries.len() {
                        let moved_key = self.entries[victim_idx].key;
                        self.index.insert(moved_key, victim_idx);
                    } else {
                        self.hand = 0;
                    }
                }
                let new_idx = self.entries.len();
                self.entries.push($entry_name {
                    key,
                    val,
                    ref_bit: AtomicBool::new(true),
                });
                self.index.insert(key, new_idx);
            }

            pub fn clear(&mut self) {
                self.entries.clear();
                self.index.clear();
                self.hand = 0;
            }

            /// 返回 `(entries, used_bytes, max_bytes)`
            pub fn resources(&self) -> (usize, usize, usize) {
                (
                    self.entries.len(),
                    self.entries.len().saturating_mul($entry_bytes),
                    self.max_bytes,
                )
            }
        }
    };
}

define_clock_dict_shard!(
    ClockForwardShard,
    ClockForwardEntry,
    [u8; 40],
    TermId,
    FORWARD_CACHE_ENTRY_BYTES
);

impl ClockForwardShard {
    pub fn remove(&mut self, key: &[u8; 40]) -> bool {
        let Some(idx) = self.index.remove(key) else {
            return false;
        };
        self.entries.swap_remove(idx);
        if idx < self.entries.len() {
            let moved_key = self.entries[idx].key;
            self.index.insert(moved_key, idx);
        }
        if self.hand >= self.entries.len() {
            self.hand = 0;
        }
        true
    }
}

define_clock_dict_shard!(
    ClockStrIndexShard,
    ClockStrIndexEntry,
    u128,
    StrLoc,
    STR_INDEX_CACHE_ENTRY_BYTES
);

pub(crate) fn new_forward_cache_shards<const N: usize>(
    total_max_bytes: usize,
) -> Vec<std::sync::RwLock<ClockForwardShard>> {
    (0..N)
        .map(|idx| {
            std::sync::RwLock::new(ClockForwardShard::new(shard_byte_cap(
                total_max_bytes,
                idx,
                N,
            )))
        })
        .collect()
}

pub(crate) fn new_str_index_cache_shards<const N: usize>(
    total_max_bytes: usize,
) -> Vec<std::sync::RwLock<ClockStrIndexShard>> {
    (0..N)
        .map(|idx| {
            std::sync::RwLock::new(ClockStrIndexShard::new(shard_byte_cap(
                total_max_bytes,
                idx,
                N,
            )))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_forward_and_str_shards_evict_within_budget_and_remove() {
        // 预算仅容 2 条（192B）
        let mut fs = ClockForwardShard::new(FORWARD_CACHE_ENTRY_BYTES * 2);
        let k1 = [1u8; 40];
        let k2 = [2u8; 40];
        let k3 = [3u8; 40];
        fs.insert(k1, 101);
        fs.insert(k2, 102);
        // 命中 k1 刷新其引用位，使下次驱动淘汰先淘汰 k2
        assert_eq!(fs.get(&k1), Some(101));
        fs.insert(k3, 103);
        let (cnt, bytes, cap) = fs.resources();
        assert_eq!(cnt, 2);
        assert!(bytes <= cap);
        assert_eq!(fs.get(&k3), Some(103));
        assert!(fs.remove(&k3));
        assert_eq!(fs.get(&k3), None);

        // 预算不足单条（32B < 64B）时跳过缓存
        let mut ss = ClockStrIndexShard::new(32);
        ss.insert(42, StrLoc { offset: 0, len: 5 });
        assert_eq!(ss.resources().0, 0);

        // 验证 clear 置零
        fs.clear();
        assert_eq!(fs.resources(), (0, 0, FORWARD_CACHE_ENTRY_BYTES * 2));
    }
}
