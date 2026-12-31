//! 64 分片有界 CLOCK 缓存原语（`#148` RENA-STORE-09）
//!
//! - 读命中路径仅需共享读锁（`&self`）+ `AtomicBool` 引用位（`Ordering::Relaxed`），
//!   彻底消除传统 LRU 在读热路径上的写锁争用；
//! - 写回填采用 `Vec` + `HashMap<K, usize>` 紧凑存储与 O(1) `swap_remove` 驱逐，零链表堆碎片；
//! - `ClockStringShard` 按字节配额约束，`entry_bytes > max_bytes` 走超大单项旁路不驱逐热集；
//! - `ClockPageShard` 按整页配额约束（`total_pages / 64 + rem`），彻底杜绝小配额均分导致全部旁路。

use crate::page::PAGE_SIZE;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 按 64 分片均匀拆分字节配额（保留余数至前 `rem` 片）
#[inline]
pub(crate) fn shard_byte_cap(total_bytes: usize, shard_idx: usize, num_shards: usize) -> usize {
    if total_bytes == 0 {
        return 0;
    }
    let base = total_bytes / num_shards;
    let rem = total_bytes % num_shards;
    base + usize::from(shard_idx < rem)
}

/// 按 64 分片均匀拆分整页配额（M2：按整页数分摊，避免 `64 KiB / 64 = 1 KiB < 4 KiB` 全部旁路）
#[inline]
pub(crate) fn shard_page_cap(total_bytes: usize, shard_idx: usize, num_shards: usize) -> usize {
    let total_pages = total_bytes / PAGE_SIZE;
    if total_pages == 0 {
        return 0;
    }
    let base = total_pages / num_shards;
    let rem = total_pages % num_shards;
    base + usize::from(shard_idx < rem)
}

struct ClockStringEntry {
    key: u128,
    val: Arc<str>,
    bytes: u32,
    ref_bit: AtomicBool,
}

/// 单分片有界字符串 CLOCK 缓存
pub(crate) struct ClockStringShard {
    entries: Vec<ClockStringEntry>,
    index: HashMap<u128, usize>,
    hand: usize,
    used_bytes: usize,
    max_bytes: usize,
}

impl ClockStringShard {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            used_bytes: 0,
            max_bytes,
        }
    }

    /// 共享读锁命中：按需置位引用位并克隆 `Arc<str>`（零写锁争用，避免无谓缓存行脏写）
    #[inline]
    pub(crate) fn get(&self, key: &u128) -> Option<Arc<str>> {
        let &idx = self.index.get(key)?;
        let entry = &self.entries[idx];
        if !entry.ref_bit.load(Ordering::Relaxed) {
            entry.ref_bit.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&entry.val))
    }

    /// 零分配只读探测（不克隆 `Arc<str>`、不写 `ref_bit`，用于高频写路径热碰撞快检）
    #[inline]
    pub(crate) fn peek_str(&self, key: &u128) -> Option<&str> {
        let &idx = self.index.get(key)?;
        Some(self.entries[idx].val.as_ref())
    }

    /// 估算单条缓存占用：字符串负载 + `Arc<str>` 与表槽固定元数据开销（64B）
    #[inline]
    fn entry_cost(val: &str) -> usize {
        val.len().saturating_add(64)
    }

    /// 插入或刷新；若禁用缓存（`max_bytes == 0`）或单条超分片容量则旁路不驱逐热集
    pub(crate) fn insert(&mut self, key: u128, val: Arc<str>) {
        if self.max_bytes == 0 {
            return;
        }
        let cost = Self::entry_cost(&val);
        if cost > self.max_bytes {
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            self.entries[idx].ref_bit.store(true, Ordering::Relaxed);
            return;
        }
        while !self.entries.is_empty() && self.used_bytes.saturating_add(cost) > self.max_bytes {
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
            let victim_bytes = self.entries[victim_idx].bytes as usize;
            self.index.remove(&victim_key);
            self.entries.swap_remove(victim_idx);
            self.used_bytes = self.used_bytes.saturating_sub(victim_bytes);
            if victim_idx < self.entries.len() {
                let moved_key = self.entries[victim_idx].key;
                self.index.insert(moved_key, victim_idx);
            } else {
                self.hand = 0;
            }
        }
        let new_idx = self.entries.len();
        self.entries.push(ClockStringEntry {
            key,
            val,
            bytes: cost.min(u32::MAX as usize) as u32,
            ref_bit: AtomicBool::new(true),
        });
        self.index.insert(key, new_idx);
        self.used_bytes = self.used_bytes.saturating_add(cost);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.hand = 0;
        self.used_bytes = 0;
    }

    /// 返回 `(entries, used_bytes, max_bytes)`
    pub(crate) fn resources(&self) -> (usize, usize, usize) {
        (self.entries.len(), self.used_bytes, self.max_bytes)
    }
}

struct ClockPageEntry {
    pid: u64,
    page: Arc<[u8; PAGE_SIZE]>,
    ref_bit: AtomicBool,
}

/// 单分片有界槽位页 CLOCK 缓存（按整页配额 `max_pages` 约束）
pub(crate) struct ClockPageShard {
    entries: Vec<ClockPageEntry>,
    index: HashMap<u64, usize>,
    hand: usize,
    max_pages: usize,
}

impl ClockPageShard {
    pub(crate) fn new(max_pages: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            max_pages,
        }
    }

    /// 共享读锁命中：置位引用位并克隆 `Arc<[u8; PAGE_SIZE]>`（零写锁争用）
    #[inline]
    pub(crate) fn get(&self, pid: &u64) -> Option<Arc<[u8; PAGE_SIZE]>> {
        let &idx = self.index.get(pid)?;
        let entry = &self.entries[idx];
        if !entry.ref_bit.load(Ordering::Relaxed) {
            entry.ref_bit.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&entry.page))
    }

    /// 插入或刷新；`max_pages == 0` 禁用时不缓存
    pub(crate) fn insert(&mut self, pid: u64, page: Arc<[u8; PAGE_SIZE]>) {
        if self.max_pages == 0 {
            return;
        }
        if let Some(&idx) = self.index.get(&pid) {
            self.entries[idx].ref_bit.store(true, Ordering::Relaxed);
            return;
        }
        while !self.entries.is_empty() && self.entries.len() >= self.max_pages {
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
            let victim_pid = self.entries[victim_idx].pid;
            self.index.remove(&victim_pid);
            self.entries.swap_remove(victim_idx);
            if victim_idx < self.entries.len() {
                let moved_pid = self.entries[victim_idx].pid;
                self.index.insert(moved_pid, victim_idx);
            } else {
                self.hand = 0;
            }
        }
        let new_idx = self.entries.len();
        self.entries.push(ClockPageEntry {
            pid,
            page,
            ref_bit: AtomicBool::new(true),
        });
        self.index.insert(pid, new_idx);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.hand = 0;
    }

    /// 返回 `(entries, used_bytes, max_bytes)`
    pub(crate) fn resources(&self) -> (usize, usize, usize) {
        (
            self.entries.len(),
            self.entries.len().saturating_mul(PAGE_SIZE),
            self.max_pages.saturating_mul(PAGE_SIZE),
        )
    }
}
