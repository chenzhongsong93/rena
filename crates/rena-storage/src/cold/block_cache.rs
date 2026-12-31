//! `#211` 256 分片 64B 对齐有界 `ColdBlockCache` 与 64 槽分片统计计数器 `ShardedAtomicU64`
//!
//! 并发契约（遵循 `docs/rules/并发规范.md`）：
//! - 每个分片 `RwLock<BlockClockShard>` 为严格叶锁：持锁期间零磁盘 I/O、零解包、零嵌套锁；
//! - 读命中仅持读锁且仅在 `ref_cnt < MAX_REF_CNT` 时做单调饱和 CAS，稳态热读零 cache-line 写脏行；
//! - 缓存不持有 `ColdSegmentHandle`，依靠单调 `segment_uid` 防 ABA，旧段退休立即可卸盘删文件；
//! - 仅在磁盘块 CRC32 校验通过并成功解码后方可写入，损坏块严禁污染缓存。

use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

const BLOCK_CACHE_SHARDS: usize = 256;
const SHARDED_CTR_SLOTS: usize = 64;
const BUDGET_BYTES_PER_BLOCK: usize = COLD_BLOCK_CAP * std::mem::size_of::<Rec32>();
pub(crate) const DIRECT_INIT_REF: u8 = 2;
pub(crate) const TWO_HIT_INIT_REF: u8 = 1;
const MAX_REF_CNT: u8 = 3;

#[repr(align(64))]
#[derive(Debug)]
struct PaddedAtomicU64(AtomicU64);

impl Default for PaddedAtomicU64 {
    fn default() -> Self {
        Self(AtomicU64::new(0))
    }
}

/// 64 槽 64B 缓存行对齐分片原子计数器（消除多核高并发 `fetch_add` MESI 乒乓）。
#[derive(Debug)]
pub struct ShardedAtomicU64 {
    slots: Box<[PaddedAtomicU64; SHARDED_CTR_SLOTS]>,
}

impl Default for ShardedAtomicU64 {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedAtomicU64 {
    pub fn new() -> Self {
        let vec: Vec<PaddedAtomicU64> = (0..SHARDED_CTR_SLOTS)
            .map(|_| PaddedAtomicU64::default())
            .collect();
        let slots: Box<[PaddedAtomicU64; SHARDED_CTR_SLOTS]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact counter slot count"));
        Self { slots }
    }

    #[inline]
    pub fn add_current_thread(&self, delta: u64) {
        static NEXT_TID: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static TLS_SLOT: usize =
                NEXT_TID.fetch_add(1, Ordering::Relaxed) & (SHARDED_CTR_SLOTS - 1);
        }
        let slot = TLS_SLOT.with(|&s| s);
        self.slots[slot].0.fetch_add(delta, Ordering::Relaxed);
    }

    #[inline]
    pub fn sum(&self) -> u64 {
        let mut total = 0u64;
        for s in self.slots.iter() {
            total = total.saturating_add(s.0.load(Ordering::Relaxed));
        }
        total
    }
}

/// 全局唯一冷块缓存键（`segment_uid` 进程内单调递增，杜绝句柄地址复用 ABA）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockCacheKey {
    pub segment_uid: u64,
    pub section_kind: u8,
    pub blk_idx: u64,
}

#[derive(Clone)]
pub enum DecodedColdBlock {
    Rec24(Arc<[Rec24]>),
    Rec32(Arc<[Rec32]>),
}

impl DecodedColdBlock {
    #[inline]
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Rec24(s) => std::mem::size_of_val(s.as_ref()),
            Self::Rec32(s) => std::mem::size_of_val(s.as_ref()),
        }
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn shard_index(key: BlockCacheKey) -> usize {
    let h = splitmix64(key.segment_uid)
        ^ splitmix64(key.blk_idx.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(key.section_kind));
    (h as usize) & (BLOCK_CACHE_SHARDS - 1)
}

struct ClockBlockEntry {
    key: BlockCacheKey,
    block: DecodedColdBlock,
    ref_cnt: AtomicU8,
}

#[inline]
fn ghost_fingerprint(key: BlockCacheKey) -> u64 {
    let raw = splitmix64(
        key.segment_uid ^ key.blk_idx.rotate_left(19) ^ (u64::from(key.section_kind) << 56),
    );
    raw.max(1)
}

struct BlockClockShard {
    entries: Vec<ClockBlockEntry>,
    index: HashMap<BlockCacheKey, usize>,
    hand: usize,
    max_blocks: usize,
    ghost: Vec<u64>,
    ghost_set_mask: usize,
    ghost_toggle: u64,
}

impl BlockClockShard {
    fn new(max_blocks: usize) -> Self {
        let (ghost, ghost_set_mask) = if max_blocks == 0 {
            (Vec::new(), 0)
        } else {
            let sets = (max_blocks / 2).clamp(8, 32).next_power_of_two().min(32);
            (vec![0u64; sets * 2], sets - 1)
        };
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            max_blocks,
            ghost,
            ghost_set_mask,
            ghost_toggle: 0,
        }
    }

    #[inline]
    fn touch_ghost(&mut self, fp: u64) -> bool {
        if self.max_blocks == 0 || self.ghost.is_empty() {
            return false;
        }
        let set = ((fp >> 8) as usize) & self.ghost_set_mask;
        let base = set * 2;
        if self.ghost[base] == fp {
            self.ghost[base] = 0;
            return true;
        }
        if self.ghost[base + 1] == fp {
            self.ghost[base + 1] = 0;
            return true;
        }
        let way = ((self.ghost_toggle >> set) & 1) as usize;
        self.ghost_toggle ^= 1u64 << set;
        self.ghost[base + way] = fp;
        false
    }

    #[inline]
    fn get(&self, key: &BlockCacheKey) -> Option<DecodedColdBlock> {
        let &slot = self.index.get(key)?;
        let e = &self.entries[slot];
        // 读锁下仅单调饱和递增至 MAX_REF_CNT：稳态热读零写脏行，CAS 防并发覆盖降级
        let cur = e.ref_cnt.load(Ordering::Relaxed);
        if cur < MAX_REF_CNT {
            let _ = e
                .ref_cnt
                .compare_exchange(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed);
        }
        Some(e.block.clone())
    }

    fn insert(
        &mut self,
        key: BlockCacheKey,
        block: DecodedColdBlock,
        init_ref: u8,
        resident: &AtomicUsize,
    ) {
        if self.max_blocks == 0 {
            return;
        }
        let clamped = init_ref.clamp(1, MAX_REF_CNT);
        if let Some(&slot) = self.index.get(&key) {
            let cur = self.entries[slot].ref_cnt.load(Ordering::Relaxed);
            self.entries[slot]
                .ref_cnt
                .store(cur.max(clamped), Ordering::Relaxed);
            return;
        }
        while self.entries.len() >= self.max_blocks {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            let cur = self.entries[self.hand].ref_cnt.load(Ordering::Relaxed);
            if cur > 0 {
                self.entries[self.hand]
                    .ref_cnt
                    .store(cur - 1, Ordering::Relaxed);
                self.hand += 1;
                continue;
            }
            let victim = self.hand;
            let removed_len = self.entries[victim].block.byte_len();
            let removed_key = self.entries[victim].key;
            self.index.remove(&removed_key);
            self.entries.swap_remove(victim);
            if victim < self.entries.len() {
                let moved_key = self.entries[victim].key;
                self.index.insert(moved_key, victim);
            }
            resident.fetch_sub(removed_len, Ordering::Relaxed);
        }
        let add_len = block.byte_len();
        let idx = self.entries.len();
        self.entries.push(ClockBlockEntry {
            key,
            block,
            ref_cnt: AtomicU8::new(clamped),
        });
        self.index.insert(key, idx);
        resident.fetch_add(add_len, Ordering::Relaxed);
    }
}

#[repr(align(64))]
struct AlignedBlockShard(RwLock<BlockClockShard>);

/// 256 分片 64B 对齐有界解码冷块缓存（严格守恒 `resident_bytes <= max_bytes`）。
pub struct ColdBlockCache {
    enabled: bool,
    max_bytes: usize,
    shards: Option<Box<[AlignedBlockShard; BLOCK_CACHE_SHARDS]>>,
    resident_bytes: AtomicUsize,
    decode_misses: ShardedAtomicU64,
}

impl ColdBlockCache {
    pub fn new(max_bytes: usize) -> Self {
        let total_blocks = max_bytes / BUDGET_BYTES_PER_BLOCK;
        if total_blocks == 0 {
            return Self {
                enabled: false,
                max_bytes,
                shards: None,
                resident_bytes: AtomicUsize::new(0),
                decode_misses: ShardedAtomicU64::new(),
            };
        }
        let base = total_blocks / BLOCK_CACHE_SHARDS;
        let rem = total_blocks % BLOCK_CACHE_SHARDS;
        let vec: Vec<AlignedBlockShard> = (0..BLOCK_CACHE_SHARDS)
            .map(|i| {
                let cap = base + usize::from(i < rem);
                AlignedBlockShard(RwLock::new(BlockClockShard::new(cap)))
            })
            .collect();
        let shards: Box<[AlignedBlockShard; BLOCK_CACHE_SHARDS]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact shard count"));
        Self {
            enabled: true,
            max_bytes,
            shards: Some(shards),
            resident_bytes: AtomicUsize::new(0),
            decode_misses: ShardedAtomicU64::new(),
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[inline]
    pub fn total_blocks(&self) -> u64 {
        if self.enabled {
            (self.max_bytes / BUDGET_BYTES_PER_BLOCK) as u64
        } else {
            0
        }
    }

    /// 固定大小 2-way 幽灵门卫（严格叶锁：零 I/O、零解码、零堆分配）。
    /// 首触记录指纹返回 `false`；二触消费指纹返回 `true` 指示锁外晋升入缓存。
    #[inline]
    pub fn touch_ghost_for_admit(&self, key: BlockCacheKey) -> Result<bool, StorageError> {
        let Some(shards) = &self.shards else {
            return Ok(false);
        };
        let sidx = shard_index(key);
        let fp = ghost_fingerprint(key);
        let mut guard = shards[sidx]
            .0
            .write()
            .map_err(|_| StorageError::Corruption("cold block cache lock poisoned".into()))?;
        Ok(guard.touch_ghost(fp))
    }

    #[inline]
    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn record_decode_miss(&self, _key: BlockCacheKey) {
        self.decode_misses.add_current_thread(1);
    }

    #[inline]
    pub fn decode_miss_count(&self) -> u64 {
        self.decode_misses.sum()
    }

    #[inline]
    pub fn get(&self, key: &BlockCacheKey) -> Result<Option<DecodedColdBlock>, StorageError> {
        let Some(shards) = &self.shards else {
            return Ok(None);
        };
        let sidx = shard_index(*key);
        let guard = shards[sidx]
            .0
            .read()
            .map_err(|_| StorageError::Corruption("cold block cache lock poisoned".into()))?;
        Ok(guard.get(key))
    }

    #[inline]
    pub fn insert(&self, key: BlockCacheKey, block: DecodedColdBlock) -> Result<(), StorageError> {
        self.insert_with_priority(key, block, DIRECT_INIT_REF)
    }

    #[inline]
    pub(crate) fn insert_with_priority(
        &self,
        key: BlockCacheKey,
        block: DecodedColdBlock,
        init_ref: u8,
    ) -> Result<(), StorageError> {
        let Some(shards) = &self.shards else {
            return Ok(());
        };
        let sidx = shard_index(key);
        let mut guard = shards[sidx]
            .0
            .write()
            .map_err(|_| StorageError::Corruption("cold block cache lock poisoned".into()))?;
        if guard.max_blocks == 0 {
            return Ok(());
        }
        guard.insert(key, block, init_ref, &self.resident_bytes);
        Ok(())
    }
}

impl std::fmt::Debug for ColdBlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColdBlockCache")
            .field("enabled", &self.enabled)
            .field("max_bytes", &self.max_bytes)
            .field("resident_bytes", &self.resident_bytes())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghost_gate_two_hit_and_two_way_eviction_and_bounds() {
        let disabled = ColdBlockCache::new(0);
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.total_blocks(), 0);
        let k0 = BlockCacheKey {
            segment_uid: 1,
            section_kind: 0,
            blk_idx: 10,
        };
        assert!(!disabled.touch_ghost_for_admit(k0).unwrap());

        let small_cache = ColdBlockCache::new(BUDGET_BYTES_PER_BLOCK * 4);
        assert!(small_cache.is_enabled());
        assert_eq!(small_cache.total_blocks(), 4);

        let cache = ColdBlockCache::new(BUDGET_BYTES_PER_BLOCK * BLOCK_CACHE_SHARDS);
        assert!(cache.is_enabled());
        assert_eq!(cache.total_blocks(), BLOCK_CACHE_SHARDS as u64);
        assert!(!cache.touch_ghost_for_admit(k0).unwrap());
        assert!(cache.touch_ghost_for_admit(k0).unwrap());
        // 消费后三触重新视为首次触达
        assert!(!cache.touch_ghost_for_admit(k0).unwrap());

        // 同分片同组（set 0，mask=7 -> 高位差 0x800）2 路交替淘汰：第 3 个不同指纹挤掉第 1 个，保留第 2 个
        let mut shard = BlockClockShard::new(16);
        assert!(!shard.touch_ghost(0x0001));
        assert!(!shard.touch_ghost(0x0801));
        assert!(!shard.touch_ghost(0x1001));
        assert!(shard.touch_ghost(0x0801));
        assert!(!shard.touch_ghost(0x0001));

        // 零容量分片永不准入
        let mut zero_shard = BlockClockShard::new(0);
        assert!(!zero_shard.touch_ghost(0x101));
        assert!(!zero_shard.touch_ghost(0x101));

        // resident_bytes 严格守恒 <= max_bytes（同时覆盖极小 4 块预算）
        for i in 0..300u64 {
            let k = BlockCacheKey {
                segment_uid: 7,
                section_kind: 1,
                blk_idx: i,
            };
            let arc: Arc<[Rec32]> = Arc::from(vec![Rec32::default(); COLD_BLOCK_CAP]);
            small_cache
                .insert(k, DecodedColdBlock::Rec32(Arc::clone(&arc)))
                .unwrap();
            assert!(small_cache.resident_bytes() <= small_cache.max_bytes());
            cache.insert(k, DecodedColdBlock::Rec32(arc)).unwrap();
            assert!(cache.resident_bytes() <= cache.max_bytes());
        }
    }

    #[test]
    fn priority_clock_protects_direct_blocks_over_two_hit_pressure() {
        let mk_key = |blk_idx: u64| BlockCacheKey {
            segment_uid: 9,
            section_kind: 0,
            blk_idx,
        };
        let mk_blk = || DecodedColdBlock::Rec32(Arc::from(vec![Rec32::default(); COLD_BLOCK_CAP]));
        let blk_bytes = COLD_BLOCK_CAP * std::mem::size_of::<Rec32>();
        let resident = AtomicUsize::new(0);
        let mut shard = BlockClockShard::new(4);

        shard.insert(mk_key(1), mk_blk(), DIRECT_INIT_REF, &resident);
        shard.insert(mk_key(2), mk_blk(), DIRECT_INIT_REF, &resident);
        shard.insert(mk_key(10), mk_blk(), TWO_HIT_INIT_REF, &resident);
        shard.insert(mk_key(11), mk_blk(), TWO_HIT_INIT_REF, &resident);
        assert_eq!(resident.load(Ordering::Relaxed), 4 * blk_bytes);

        // 同键以较低优先级重插不得降级既有 Direct 权重
        shard.insert(mk_key(1), mk_blk(), TWO_HIT_INIT_REF, &resident);
        let slot1 = shard.index[&mk_key(1)];
        assert_eq!(
            shard.entries[slot1].ref_cnt.load(Ordering::Relaxed),
            DIRECT_INIT_REF
        );

        // 插入 2 个新 TwoHit：原 2 个 TwoHit 须优先被驱逐，2 个 Direct 完整存活（经一轮递减后 ref_cnt 归 0）
        shard.insert(mk_key(20), mk_blk(), TWO_HIT_INIT_REF, &resident);
        shard.insert(mk_key(21), mk_blk(), TWO_HIT_INIT_REF, &resident);
        assert!(shard.index.contains_key(&mk_key(1)));
        assert!(shard.index.contains_key(&mk_key(2)));
        assert!(!shard.index.contains_key(&mk_key(10)));
        assert!(!shard.index.contains_key(&mk_key(11)));
        assert_eq!(resident.load(Ordering::Relaxed), 4 * blk_bytes);

        // 验证 get() 单调递增 0 -> 1 -> 2 -> 3 并严格饱和停留在 MAX_REF_CNT (3)
        let ref_of = |s: &BlockClockShard, k: BlockCacheKey| {
            s.entries[s.index[&k]].ref_cnt.load(Ordering::Relaxed)
        };
        assert_eq!(ref_of(&shard, mk_key(1)), 0);
        for expected in [1u8, 2, MAX_REF_CNT, MAX_REF_CNT] {
            assert!(shard.get(&mk_key(1)).is_some());
            assert_eq!(ref_of(&shard, mk_key(1)), expected);
        }

        // 全槽饱和至 MAX_REF_CNT 后继续插入新块：验证三圈有界淘汰正常终止且容量/字节守恒
        for k in [mk_key(2), mk_key(20), mk_key(21)] {
            for _ in 0..MAX_REF_CNT {
                assert!(shard.get(&k).is_some());
            }
            assert_eq!(ref_of(&shard, k), MAX_REF_CNT);
        }
        shard.insert(mk_key(30), mk_blk(), TWO_HIT_INIT_REF, &resident);
        assert_eq!(shard.entries.len(), 4);
        assert!(shard.index.contains_key(&mk_key(30)));
        assert_eq!(resident.load(Ordering::Relaxed), 4 * blk_bytes);
    }
}
