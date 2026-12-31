//! Node 表：EncodedTerm(40B) ↔ TermId 双向映射，落盘 + 内存缓存（存储分配表）
//!
//! 槽位记录 56B = term_id(8) + flags(8) + EncodedTerm(40)，72 条/页；
//! 页 0 为头：magic "RNOD" + version u16 + flags u16 + next_ordinal u32 + generation u32。
//! 页写延迟到 flush()（checkpoint 语义，ADR-A2）；崩溃窗口由 WAL DictEntry 覆盖。
//!
//! `#148` 改造（RENA-STORE-09）：
//! - `strings` 拆分为权威紧凑偏移索引 `str_index` + 64 分片有界 CLOCK `strings_cache`（默认 64 MiB）+ `StrReader` 锁外定位冷读（Unix `read_exact_at` / Windows 8 独立读句柄池）+ 只读 `v4/v5` 非驱逐 `readonly_wal_strings` 覆盖层（C2）；
//! - `page_cache` 升级为 64 分片整页配额有界 CLOCK（默认 16 MiB）+ `page_epoch` 防 ABA 旧页回填（H3/M2）；
//! - `flush()` 以 `dirty_seq` 读锁快照刷盘，待 `strs.sync()` 与 `pages.sync()` 全成功后按
//!   `page_epoch++ -> clear page_cache -> 按精确 seq 移除 dirty_slots` 收口，失败重试绝不丢槽（C1）。

mod clock_cache;
mod decode_memo_bounded;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[doc(hidden)]
pub mod dict_cold;
pub(crate) use clock_cache::shard_page_cap;
use clock_cache::{shard_byte_cap, ClockPageShard, ClockStringShard};
use decode_memo_bounded::ShardedDecodeMemo;
pub use dict_cold::{
    DictColdOptions, DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES, DEFAULT_DICT_FREEZE_THRESHOLD,
    DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES,
};
pub(crate) mod open_v8;
pub(crate) mod slot_codec;
pub(crate) mod str_prefix;
mod str_reader;
mod str_scan;
pub(crate) mod str_store;
pub(crate) mod str_verify;
pub(crate) use open_v8::V8NodeOpenSpec;
pub(crate) use slot_codec::{NodeSlotVersion, FLAG_TOMBSTONE, NODE_MAGIC, NODE_VERSION};
pub use slot_codec::{NODE_RECORD_SIZE, NODE_RECORD_SIZE_V2, SLOTS_PER_PAGE, SLOTS_PER_PAGE_V2};
use str_store::{StrLoc, StrReader};
// 批 CE Wave 2a（P3 #15）：56B 外置 triple_term 表 + reifier 倒排仓
pub mod rdf12_cold;
pub(crate) mod rix_store;
pub(crate) mod tt_store;
pub use tt_store::{
    RixOpV7, RixStore, TtRecord, TT_MEMBER_BN, TT_MEMBER_LIT, TT_MEMBER_NN, TT_MEMBER_TRIPLE,
};

use crate::error::StorageError;
use crate::page::{PageStore, PAGE_HEADER_SIZE, PAGE_SIZE};
use dict_cold::cache::{
    new_forward_cache_shards, new_str_index_cache_shards, ClockForwardShard, ClockStrIndexShard,
};
use dict_cold::{DictColdRuntimeCounters, DictColdState};
use rena_rdf::dict::{
    is_dict_term_id, is_inline_term_id, make_dict_term_id, term_id_generation, term_id_ordinal,
    term_id_type, TermId,
};
use rena_rdf::encoded::{
    parse_frame_text, EncodedTerm, TenantSalt, TAG_BLANK_NODE, TAG_LITERAL_HASH,
    TAG_LITERAL_INLINE, TAG_NAMED_NODE, TAG_TRIPLE_TERM,
};
use rena_rdf::inline_term::{
    decode_inline_term_id, encode_inline_term_id, is_canonical_inline_scalar,
};
use rena_rdf::term::Term;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 默认词典热缓存预算：64 MiB
pub const DEFAULT_DICT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 默认槽位页缓存预算：16 MiB（4,096 页）
pub const DEFAULT_PAGE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// `NodeStore` 有界缓存配置（`#148` RENA-STORE-09）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeCacheOptions {
    /// 词典字符串 CLOCK 热点缓存总字节上限（`0` = 禁用热缓存，纯直读 `str_store.dat`）
    pub dict_cache_max_bytes: usize,
    /// 槽位页 CLOCK 缓存总字节上限（按整页 `4 KiB` 均分 64 片；`0` = 禁用页缓存）
    pub page_cache_max_bytes: usize,
}

impl Default for NodeCacheOptions {
    fn default() -> Self {
        Self {
            dict_cache_max_bytes: DEFAULT_DICT_CACHE_MAX_BYTES,
            page_cache_max_bytes: DEFAULT_PAGE_CACHE_MAX_BYTES,
        }
    }
}

/// 诚实内存账本快照（M2 + #191）：严格分列缓存自持字节、热驻留/冷段词典与统计（与进程 VmRSS 分开报告）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeMemoryStats {
    pub strings_cache_entries: usize,
    pub strings_cache_bytes: usize,
    pub strings_cache_cap_bytes: usize,
    pub page_cache_entries: usize,
    pub page_cache_bytes: usize,
    pub page_cache_cap_bytes: usize,
    pub decode_memo_entries: usize,
    pub decode_memo_bytes: usize,
    pub decode_memo_cap_bytes: usize,
    /// 逻辑已知 `str_index` 词条（热驻留 + 冷基线，保持既有语义）
    pub str_index_entries: usize,
    /// 逻辑已知 `forward` 词条（热驻留 + 冷基线）
    pub forward_entries: usize,
    /// 实际仍驻留于 Rust 堆的热映射 `str_index_hot` / `forward_hot` 条目数
    pub str_index_hot_entries: usize,
    pub forward_hot_entries: usize,
    pub estimated_authoritative_index_bytes: usize,
    pub forward_cache_entries: usize,
    pub forward_cache_bytes: usize,
    pub forward_cache_cap_bytes: usize,
    pub str_index_cache_entries: usize,
    pub str_index_cache_bytes: usize,
    pub str_index_cache_cap_bytes: usize,
    pub cold_dict_mounted: bool,
    pub cold_dict_run_count: usize,
    pub cold_dict_file_bytes: u64,
    pub cold_dict_fwd_entries: usize,
    pub cold_dict_str_entries: usize,
    pub cold_dict_bloom_rejects: u64,
    pub cold_dict_block_reads: u64,
    pub cold_dict_freezes: u64,
    pub cold_dict_compactions: u64,
    pub tt_hot_entries: usize,
    pub tt_cache_entries: usize,
    pub tt_cache_bytes: usize,
    pub tt_cache_cap_bytes: usize,
    pub tt_cold_mounted: bool,
    pub tt_cold_run_count: usize,
    pub tt_cold_entries: usize,
    pub tt_cold_file_bytes: u64,
    pub readonly_wal_overlay_entries: usize,
    pub page_cache_misses: u64,
    pub str_cold_reads: u64,
}

/// 帧文本哈希（tt 字面量成员槽——rena-rdf str_hash 的 crate 内桥）
pub(crate) fn str_hash_of(text: &str, salt: &TenantSalt) -> u128 {
    rena_rdf::encoded::hash_frame_text(text, salt)
}

/// 锁中毒统一映射（P0 约定：库代码不 panic，poison → Corruption 走错误分层）
pub(crate) fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

pub(crate) fn read<T>(l: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>, StorageError> {
    l.read()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

pub(crate) fn write<T>(l: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>, StorageError> {
    l.write()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

/// 锁分片数：消除高并发下 forward / str_index / strings_cache / dirty_slots / page_cache 全局锁争用。
pub(crate) const NODE_LOCK_SHARDS: usize = 64;

/// 64 字节缓存行对齐包装器，避免多核并发读/写邻近分片 RwLock 引发伪共享。
#[repr(align(64))]
pub(super) struct CachePadded<T>(pub(super) T);

pub(crate) struct ForwardHotShard {
    pub(crate) map: HashMap<EncodedTerm, (Option<TermId>, u64)>,
    pub(crate) seq: u64,
}

pub(crate) struct StrHotShard {
    pub(crate) map: HashMap<u128, (StrLoc, u64, bool)>,
    pub(crate) seq: u64,
}

#[derive(Clone)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct PendingCkptFwdEntry {
    pub(crate) val: Option<TermId>,
    pub(crate) dirty_seq: u64,
    pub(crate) hot_seq: u64,
}

type ShardedMap<K, V> = Box<[CachePadded<RwLock<HashMap<K, V>>>; NODE_LOCK_SHARDS]>;
type ShardedForwardHot = Box<[RwLock<ForwardHotShard>; NODE_LOCK_SHARDS]>;
type ShardedStrHot = Box<[RwLock<StrHotShard>; NODE_LOCK_SHARDS]>;
type ShardedForwardCache = Box<[RwLock<ClockForwardShard>; NODE_LOCK_SHARDS]>;
type ShardedStrIndexCache = Box<[RwLock<ClockStrIndexShard>; NODE_LOCK_SHARDS]>;
type ShardedStringCache = Box<[CachePadded<RwLock<ClockStringShard>>; NODE_LOCK_SHARDS]>;
type ShardedPageCache = Box<[CachePadded<RwLock<ClockPageShard>>; NODE_LOCK_SHARDS]>;
/// 待落盘脏槽记录：(term_id, flags, encoded, dirty_seq, hot_seq, str_off)
pub(crate) type DirtySlotRecord = (TermId, u64, EncodedTerm, u64, u64, u64);

fn new_sharded_maps<K, V>() -> ShardedMap<K, V> {
    Box::new(std::array::from_fn(|_| {
        CachePadded(RwLock::new(HashMap::new()))
    }))
}

fn new_sharded_forward_hot() -> ShardedForwardHot {
    Box::new(std::array::from_fn(|_| {
        RwLock::new(ForwardHotShard {
            map: HashMap::new(),
            seq: 0,
        })
    }))
}

fn new_sharded_str_hot() -> ShardedStrHot {
    Box::new(std::array::from_fn(|_| {
        RwLock::new(StrHotShard {
            map: HashMap::new(),
            seq: 0,
        })
    }))
}

fn new_sharded_forward_cache(total_bytes: usize) -> ShardedForwardCache {
    let vec = new_forward_cache_shards::<NODE_LOCK_SHARDS>(total_bytes);
    vec.into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!())
}

fn new_sharded_str_index_cache(total_bytes: usize) -> ShardedStrIndexCache {
    let vec = new_str_index_cache_shards::<NODE_LOCK_SHARDS>(total_bytes);
    vec.into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!())
}

fn new_sharded_string_cache(total_bytes: usize) -> ShardedStringCache {
    Box::new(std::array::from_fn(|idx| {
        CachePadded(RwLock::new(ClockStringShard::new(shard_byte_cap(
            total_bytes,
            idx,
            NODE_LOCK_SHARDS,
        ))))
    }))
}

fn new_sharded_page_cache(total_bytes: usize) -> ShardedPageCache {
    Box::new(std::array::from_fn(|idx| {
        CachePadded(RwLock::new(ClockPageShard::new(shard_page_cap(
            total_bytes,
            idx,
            NODE_LOCK_SHARDS,
        ))))
    }))
}

#[inline]
pub(crate) fn enc_shard(enc: &EncodedTerm) -> usize {
    let b = enc.to_bytes();
    let w0 = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let w1 = u64::from_le_bytes(b[8..16].try_into().unwrap());
    let w2 = u64::from_le_bytes(b[16..24].try_into().unwrap());
    let w3 = u64::from_le_bytes(b[24..32].try_into().unwrap());
    let w4 = u64::from_le_bytes(b[32..40].try_into().unwrap());
    let mix = (w0 ^ w1 ^ w2 ^ w3 ^ w4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    ((mix >> 58) as usize) & (NODE_LOCK_SHARDS - 1)
}

#[inline]
pub(crate) fn hash_shard(h: u128) -> usize {
    let lo = h as u64;
    let hi = (h >> 64) as u64;
    let mix = (lo ^ hi).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    ((mix >> 58) as usize) & (NODE_LOCK_SHARDS - 1)
}

#[inline]
pub(crate) fn ordinal_shard(ordinal: u32) -> usize {
    (ordinal as usize) & (NODE_LOCK_SHARDS - 1)
}

#[inline]
fn page_shard(pid: u64) -> usize {
    (pid as usize) & (NODE_LOCK_SHARDS - 1)
}

type PageReadHook = Arc<dyn Fn(u64) + Send + Sync>;

pub struct NodeStore {
    pub(crate) pages: PageStore,
    pub(crate) strs: Mutex<str_store::StrStore>,
    str_reader: StrReader,
    pub(crate) salt: TenantSalt,
    /// 热前向词典增量表（64 分片）：`EncodedTerm -> (Option<TermId>, hot_seq)`（含热墓碑与每分片 `shard_seq`）
    pub(crate) forward_hot: ShardedForwardHot,
    /// 热字符串物理偏移增量表（64 分片）：`hash -> (StrLoc, hot_seq)`
    pub(crate) str_index_hot: ShardedStrHot,
    pub(crate) forward_hot_count: AtomicUsize,
    pub(crate) str_index_hot_count: AtomicUsize,
    /// 有界热词典前向 CLOCK 缓存（64 分片，严格叶锁）
    pub(crate) forward_cache: ShardedForwardCache,
    /// 有界热字符串偏移 CLOCK 缓存（64 分片，严格叶锁）
    pub(crate) str_index_cache: ShardedStrIndexCache,
    /// 并发 ABA 防删复活屏障与切段重试 epoch（`SeqCst`）
    pub(crate) forward_cache_epoch: AtomicU64,
    pub(crate) str_index_cache_epoch: AtomicU64,
    /// 伴生 `RDIC v1` 不可变冷词典视图与重试屏障
    pub(crate) cold_dict: RwLock<Arc<DictColdState>>,
    pub(crate) cold_dict_epoch: AtomicU64,
    /// 词典运行期微冻结/压缩与 checkpoint Cut 互斥控制锁（严禁持锁后反取 dataset 三锁）
    pub(crate) dict_freeze_lock: Mutex<()>,
    /// 非 checkpoint `NodeStore::flush()` 已落盘槽位（按 `EncodedTerm` 取最大 `dirty_seq`），仅 `checkpoint` 成功后清空
    pub(crate) pending_ckpt_fwd_delta: Mutex<HashMap<EncodedTerm, PendingCkptFwdEntry>>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) dict_cold_opts: DictColdOptions,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) dict_dir: PathBuf,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) dict_cold_seq: AtomicU64,
    pub(crate) dict_cold_counters: Arc<DictColdRuntimeCounters>,
    /// 有界热词典 CLOCK 缓存（64 分片，严格叶锁）
    strings_cache: ShardedStringCache,
    /// 只读 v4/v5 模式 WAL `DictEntry` 重放非驱逐原文覆盖层（读写模式为 `None` 零开销，C2）
    readonly_wal_strings: Option<RwLock<HashMap<u128, Arc<str>>>>,
    pub(crate) next_ordinal: Mutex<u32>,
    pub(crate) generation: Mutex<u32>,
    /// 待落盘槽位（64 分片）：ordinal → (term_id, flags, enc, dirty_seq, hot_seq)；
    pub(crate) dirty_slots: ShardedMap<u32, DirtySlotRecord>,
    /// 脏槽单调写入序号（C1：防 flush 成功清理时误删同期并发新写）
    dirty_seq: AtomicU64,
    /// 脏槽精准计数（全分片总数）；0 时跳过 dirty_slots 读锁（但绝不跳过 dirty_cold_runs）。
    pub(crate) dirty_count: AtomicUsize,
    /// `#192` Phase 4.5 运行期 `dirty_spill` 伴生冷段（`CDLT v1` `cold_dirty_e<seq>.rdl`，由旧到新排列）
    pub(crate) dirty_cold_runs: RwLock<Arc<[Arc<dict_cold::dirty_spill::FrozenDirtyRun>]>>,
    pub(crate) dirty_cold_count: AtomicUsize,
    pub(crate) dirty_cold_bytes: AtomicU64,
    pub(crate) dirty_cold_epoch: AtomicU64,
    /// 有界槽位页 CLOCK 缓存（64 分片整页配额，严格叶锁，M2）
    pub(crate) page_cache: ShardedPageCache,
    /// 页缓存代际（H3：锁外读页前采样，回填前复核，彻底阻断 flush 清缓存后的旧页 ABA 回填）
    pub(crate) page_epoch: AtomicU64,
    /// decode 记忆化（64 路有界 `8192 / 16 MiB`，严格叶锁）
    decode_memo: ShardedDecodeMemo,
    /// 56B 外置 triple_term 表（v5 起权威；`#192` 改为分片热表 + 有界缓存 + `RTT v1` 冷段）
    pub(crate) tt: Mutex<tt_store::TtStore>,
    pub(crate) tt_hot: rdf12_cold::ShardedTtHot,
    pub(crate) tt_cache: Vec<RwLock<rdf12_cold::ClockTtShard>>,
    pub(crate) tt_cold: RwLock<Arc<rdf12_cold::TtColdState>>,
    pub(crate) tt_cold_epoch: AtomicU64,
    pub(crate) tt_freeze_lock: Mutex<()>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) rdf12_cold_seq: AtomicU64,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) rdf12_counters: Arc<rdf12_cold::Rdf12ColdCounters>,
    /// reifier 反查索引（rix.dat）
    rix: Mutex<tt_store::RixStore>,
    reifier_ix: RwLock<HashMap<u128, Vec<u128>>>,
    mounted_base_rrx: Mutex<Option<Arc<rdf12_cold::reader::FrozenRixRun>>>,
    /// `v7` 启动时从 `rix.dat` 解出的 37B 增量操作序列（Phase 2B 供 `Snapshot::reifier_ix` 重建）
    initial_rix_v7: Mutex<Vec<tt_store::RixOpV7>>,
    /// 是否启用 `v7` 64-bit 内联保序标量编码（`0xA..=0xE`）+ `99B` TT + `TAG_LITERAL_INLINE` 禁 `\u0000`
    pub(crate) inline_scalars: bool,
    /// v4 legacy 只读臂（migrate 专用）
    legacy_v4: bool,
    pub(crate) readonly: bool,
    pub(crate) slot_version: NodeSlotVersion,
    pub(crate) is_v8_dict: bool,
    /// 观测计数：页缓存未命中次数与词典冷盘读取次数
    page_cache_misses: AtomicU64,
    str_cold_reads: AtomicU64,
    /// 测试钩子：下一次 `flush()` 写槽位页前注入 I/O 失败（C1）
    pub(crate) fail_next_page_write: AtomicBool,
    /// 测试钩子：锁外读页完成、回填 `page_cache` 前触发的同步屏障（H3）
    page_read_hook: RwLock<Option<PageReadHook>>,
}

/// `#150` 写门外预编码词项：在持写门前并行完成 `EncodedTerm` 哈希编码与分片只读前向查表。
#[derive(Clone)]
pub struct PreencodedTerm {
    pub enc: EncodedTerm,
    pub id: Option<TermId>,
}

impl NodeStore {
    /// 当前词典实例是否启用 `v7` 64-bit 内联保序标量（`0xA..=0xE`）与严格编码边界
    #[inline]
    pub fn inline_scalars(&self) -> bool {
        self.inline_scalars
    }

    /// 校验单条词典入槽记录（`V6-B04`）：
    /// - 规则 A：强制 `is_dict_term_id(id)`（`top_nibble <= 9 && ordinal != 0`）、`tag <= 4`、`term_id_type(id) == tag`，
    ///   且在 `v7`（`inline_scalars == true`）下严禁任何规范内联标量（`0xA..=0xE`）写入词典；
    /// - 规则 B：`v7` `TAG_LITERAL_INLINE` 严禁 `\u0000` 与非零尾填充并要求严格 UTF-8（含 `\u0000` 字面量允许且必须走 `TAG_LITERAL_HASH` + `frame_text`）。
    pub(crate) fn validate_dict_entry(
        &self,
        id: TermId,
        enc: &EncodedTerm,
        text: Option<&str>,
    ) -> Result<(), StorageError> {
        Self::validate_dict_entry_with_flags(id, enc, text, self.inline_scalars, None)
    }

    pub(crate) fn validate_dict_entry_with_flags(
        id: TermId,
        enc: &EncodedTerm,
        text: Option<&str>,
        inline_scalars: bool,
        forbidden_v7_hashes: Option<&HashSet<u128>>,
    ) -> Result<(), StorageError> {
        if !is_dict_term_id(id) {
            return Err(StorageError::Corruption(format!(
                "非法词典 TermId（top_nibble > 9 或 ordinal == 0）：{id:#018x}"
            )));
        }
        let tag = enc.tag();
        if tag > 4 || term_id_type(id) != tag {
            return Err(StorageError::Corruption(format!(
                "词典 TermId 类型位非法或与 EncodedTerm 失配：id={id:#018x}, enc_tag={tag}"
            )));
        }
        if inline_scalars {
            match tag {
                TAG_LITERAL_INLINE => {
                    let term = enc
                        .try_to_term_for_format(true, |_| Ok::<Option<String>, StorageError>(None))
                        .map_err(|e| StorageError::Corruption(format!("v7 内联字面量非法：{e}")))?;
                    if is_canonical_inline_scalar(&term) {
                        return Err(StorageError::Corruption(
                            "v7 词典严禁写入可内联规范标量（0xA..=0xE）".into(),
                        ));
                    }
                }
                TAG_LITERAL_HASH => {
                    if let Some(bad) = forbidden_v7_hashes {
                        if bad.contains(&enc.payload_hash()) {
                            return Err(StorageError::Corruption(
                                "v7 nodes.dat 包含禁止入典的可内联规范标量".into(),
                            ));
                        }
                    }
                    if let Some(frame) = text {
                        let term = parse_frame_text(frame).ok_or_else(|| {
                            StorageError::Corruption("v7 DictEntry 字面量帧非法".into())
                        })?;
                        if !matches!(term, Term::Literal(_)) {
                            return Err(StorageError::Corruption(
                                "v7 DictEntry TAG_LITERAL_HASH 解出非字面量".into(),
                            ));
                        }
                        if is_canonical_inline_scalar(&term) {
                            return Err(StorageError::Corruption(
                                "v7 词典严禁写入可内联规范标量（0xA..=0xE）".into(),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 写门外无写锁预编码 + 分片只读查表（通用 `Term`）
    pub fn preencode_term(&self, t: &Term) -> Result<PreencodedTerm, StorageError> {
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        if self.inline_scalars {
            if let Some(id) = encode_inline_term_id(t) {
                return Ok(PreencodedTerm { enc, id: Some(id) });
            }
        }
        let id = self.try_get(&enc)?;
        Ok(PreencodedTerm { enc, id })
    }

    /// 写门外无写锁预编码 + 分片只读查表（`NamedNode` 免构造临时 `Term`）
    pub fn preencode_named_node(&self, iri: &str) -> Result<PreencodedTerm, StorageError> {
        let enc = EncodedTerm::encode_named_node(iri, &self.salt);
        let id = self.try_get(&enc)?;
        Ok(PreencodedTerm { enc, id })
    }

    /// H2：热缓存命中时的零 I/O 碰撞快检（`TAG_TRIPLE_TERM` 强制执行非环结构判等；其余仅在热缓存命中时核对原文）
    #[inline]
    fn verify_hot_term_collision(&self, enc: &EncodedTerm, t: &Term) -> Result<(), StorageError> {
        let Some(hash) = enc.str_key() else {
            return Ok(());
        };
        if enc.tag() == TAG_TRIPLE_TERM {
            if !self.legacy_v4 {
                if let Term::Triple(_) = t {
                    let decoded = self.decode_tt(hash)?;
                    if &decoded != t {
                        return Err(StorageError::HashCollision);
                    }
                }
                return Ok(());
            } else if let Some(existing) = self.resolve_string(hash)? {
                if existing.as_ref() != term_text(t).as_str() {
                    return Err(StorageError::HashCollision);
                }
                return Ok(());
            }
        }
        let guard = read(&self.strings_cache[hash_shard(hash)].0)?;
        if let Some(existing) = guard.peek_str(&hash) {
            let matches = match t {
                Term::NamedNode(nn) => existing == nn.0.as_str(),
                Term::BlankNode(b) => existing == b.as_str(),
                _ => existing == term_text(t).as_str(),
            };
            if !matches {
                return Err(StorageError::HashCollision);
            }
        }
        Ok(())
    }

    /// H2：NamedNode 热缓存零分配碰撞快检
    #[inline]
    fn verify_hot_iri_collision(&self, enc: &EncodedTerm, iri: &str) -> Result<(), StorageError> {
        let Some(hash) = enc.str_key() else {
            return Ok(());
        };
        let guard = read(&self.strings_cache[hash_shard(hash)].0)?;
        if let Some(existing) = guard.peek_str(&hash) {
            if existing != iri {
                return Err(StorageError::HashCollision);
            }
        }
        Ok(())
    }

    /// Step-0 采样 + `hot -> cache -> cold` 唯一只读探测核心（消灭删复活 ABA）：
    /// - Step 1 遇热墓碑 `(None, _)` 立即截断返回 `Ok(None)`；
    /// - Step 2 命中 `forward_cache` 置位引用位直接返回；
    /// - Step 3 持叶锁克隆 `Arc<DictColdState>` 后全锁外从新到旧查冷段，遇 `0` 墓碑立即返 `Ok(None)` 且不回填，
    ///   仅当 `forward_cache_epoch == cache_epoch0` 时回填有界缓存。
    fn probe_forward_step1_to_3(
        &self,
        enc: &EncodedTerm,
        cache_epoch0: u64,
    ) -> Result<Option<TermId>, StorageError> {
        let shard = enc_shard(enc);
        {
            let guard = read(&self.forward_hot[shard])?;
            if let Some(&(opt_id, _)) = guard.map.get(enc) {
                return Ok(opt_id);
            }
        }
        let enc_bytes = enc.to_bytes();
        {
            let fc = read(&self.forward_cache[shard])?;
            if let Some(id) = fc.get(&enc_bytes) {
                return Ok(Some(id));
            }
        }
        let state = Arc::clone(&*read(&self.cold_dict)?);
        if !state.has_mounted_runs() {
            return Ok(None);
        }
        match state.lookup_forward(&enc_bytes)? {
            Some(Some(id)) => {
                if let Ok(mut fc) = self.forward_cache[shard].try_write() {
                    if self.forward_cache_epoch.load(Ordering::SeqCst) == cache_epoch0 {
                        fc.insert(enc_bytes, id);
                    }
                }
                Ok(Some(id))
            }
            Some(None) | None => Ok(None),
        }
    }

    /// 3 态只读 `EncodedTerm` 前向查询（严格向上传播冷段 CRC / I/O 损坏）
    pub fn try_get(&self, enc: &EncodedTerm) -> Result<Option<TermId>, StorageError> {
        let cache_epoch0 = self.forward_cache_epoch.load(Ordering::SeqCst);
        let _cold_epoch0 = self.cold_dict_epoch.load(Ordering::SeqCst);
        self.probe_forward_step1_to_3(enc, cache_epoch0)
    }

    /// `hot -> cache -> cold` 统一字符串物理偏移定位
    fn try_str_index_get(&self, hash: u128) -> Result<Option<StrLoc>, StorageError> {
        let sc_epoch0 = self.str_index_cache_epoch.load(Ordering::SeqCst);
        let _cold_epoch0 = self.cold_dict_epoch.load(Ordering::SeqCst);
        let shard = hash_shard(hash);
        {
            let guard = read(&self.str_index_hot[shard])?;
            if let Some(&(loc, _, _)) = guard.map.get(&hash) {
                return Ok(Some(loc));
            }
        }
        {
            let sc = read(&self.str_index_cache[shard])?;
            if let Some(loc) = sc.get(&hash) {
                return Ok(Some(loc));
            }
        }
        let state = Arc::clone(&*read(&self.cold_dict)?);
        if !state.has_mounted_runs() {
            return Ok(None);
        }
        if let Some(loc) = state.lookup_str_index(hash)? {
            if let Ok(mut sc) = self.str_index_cache[shard].try_write() {
                if self.str_index_cache_epoch.load(Ordering::SeqCst) == sc_epoch0 {
                    sc.insert(hash, loc);
                }
            }
            return Ok(Some(loc));
        }
        if self.is_v8_dict && state.has_omitted_str_index_runs() {
            let mut enc_bytes = [0u8; 40];
            enc_bytes[8..24].copy_from_slice(&hash.to_le_bytes());
            for tag in [TAG_NAMED_NODE, TAG_BLANK_NODE, TAG_LITERAL_HASH] {
                enc_bytes[0] = tag;
                if let Some(Some(id)) = state.lookup_forward(&enc_bytes)? {
                    if let Some((stored_id, flags, _, str_off)) =
                        self.read_slot_record(term_id_ordinal(id))?
                    {
                        if stored_id == id
                            && (flags & FLAG_TOMBSTONE) == 0
                            && str_off >= slot_codec::MIN_VALID_STR_OFF_V8
                        {
                            let loc = StrLoc {
                                offset: str_off,
                                len: 0,
                            };
                            if let Ok(mut sc) = self.str_index_cache[shard].try_write() {
                                if self.str_index_cache_epoch.load(Ordering::SeqCst) == sc_epoch0 {
                                    sc.insert(hash, loc);
                                }
                            }
                            return Ok(Some(loc));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// 写路径共享双检 + `cold_dict_epoch` 重试原子登记（消除并发冻结双分配 `ordinal` 与热表写锁外失步）
    fn intern_encoded_or_lookup<V, P>(
        &self,
        enc: &EncodedTerm,
        on_hit_verify: V,
        register_payload: P,
    ) -> Result<(TermId, bool), StorageError>
    where
        V: Fn() -> Result<(), StorageError>,
        P: Fn() -> Result<u64, StorageError>,
    {
        let shard = enc_shard(enc);
        loop {
            let cache_epoch0 = self.forward_cache_epoch.load(Ordering::SeqCst);
            let cold_epoch0 = self.cold_dict_epoch.load(Ordering::SeqCst);
            if let Some(id) = self.probe_forward_step1_to_3(enc, cache_epoch0)? {
                on_hit_verify()?;
                return Ok((id, false));
            }
            let mut fshard = write(&self.forward_hot[shard])?;
            if let Some(&(opt_id, _)) = fshard.map.get(enc) {
                if let Some(id) = opt_id {
                    drop(fshard);
                    on_hit_verify()?;
                    return Ok((id, false));
                }
                // 命中热墓碑 (None) 可就地分配新 ordinal 覆盖
            } else if self.cold_dict_epoch.load(Ordering::SeqCst) != cold_epoch0 {
                drop(fshard);
                continue;
            }
            let str_off = register_payload()?;
            let mut next = lock(&self.next_ordinal)?;
            let ordinal = *next;
            if ordinal == u32::MAX {
                return Err(StorageError::Corruption("ordinal 空间耗尽".into()));
            }
            *next = ordinal + 1;
            let generation = *lock(&self.generation)?;
            let id = make_dict_term_id(enc.tag(), generation, ordinal)
                .map_err(|e| StorageError::Corruption(e.to_string()))?;
            fshard.seq += 1;
            let hot_seq = fshard.seq;
            if fshard
                .map
                .insert(enc.clone(), (Some(id), hot_seq))
                .is_none()
            {
                self.forward_hot_count.fetch_add(1, Ordering::Relaxed);
            }
            self.record_dirty_slot(ordinal, id, 0, enc.clone(), hot_seq, str_off)?;
            return Ok((id, true));
        }
    }

    /// 写门内复用已预编码 `Term`：命中预查表 `id` 直接零哈希返回（热缓存命中执行零 I/O ADR-A3 快检）
    pub fn intern_preencoded_term_with_flag(
        &self,
        pre: &PreencodedTerm,
        t: &Term,
    ) -> Result<(TermId, EncodedTerm, bool), StorageError> {
        if self.inline_scalars {
            if let Some(inline_id) = encode_inline_term_id(t) {
                if let Some(pid) = pre.id {
                    if pid != inline_id {
                        return Err(StorageError::Corruption(format!(
                            "preencoded inline TermId 失配：expected={inline_id:#018x}, got={pid:#018x}"
                        )));
                    }
                }
                return Ok((inline_id, pre.enc.clone(), false));
            }
            if pre.id.is_some_and(is_inline_term_id) {
                return Err(StorageError::Corruption(
                    "非规范标量 Term 携带了内联 TermId".into(),
                ));
            }
        }
        if let Some(id) = pre.id {
            self.verify_hot_term_collision(&pre.enc, t)?;
            return Ok((id, pre.enc.clone(), false));
        }
        let (id, is_new) = self.intern_encoded_or_lookup(
            &pre.enc,
            || self.verify_hot_term_collision(&pre.enc, t),
            || {
                if let Some(hash) = pre.enc.str_key() {
                    if pre.enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4 {
                        if let Term::Triple(tt) = t {
                            self.register_triple(tt)?;
                        }
                        return Ok(0);
                    }
                    return self.register_string(hash, &term_text(t));
                }
                Ok(0)
            },
        )?;
        Ok((id, pre.enc.clone(), is_new))
    }

    /// 写门内复用已预编码 `NamedNode`：命中预查表 `id` 直接零哈希返回（热缓存命中执行零 I/O ADR-A3 快检）
    pub fn intern_preencoded_named_node_with_flag(
        &self,
        pre: &PreencodedTerm,
        iri: &str,
    ) -> Result<(TermId, EncodedTerm, bool), StorageError> {
        if let Some(id) = pre.id {
            self.verify_hot_iri_collision(&pre.enc, iri)?;
            return Ok((id, pre.enc.clone(), false));
        }
        let (id, is_new) = self.intern_encoded_or_lookup(
            &pre.enc,
            || self.verify_hot_iri_collision(&pre.enc, iri),
            || {
                if let Some(hash) = pre.enc.str_key() {
                    return self.register_string(hash, iri);
                }
                Ok(0)
            },
        )?;
        Ok((id, pre.enc.clone(), is_new))
    }
}

/// 取需要落原文的变体的存储文本（仅 str_key 为 Some 时调用）
fn term_text(t: &Term) -> String {
    match t {
        Term::NamedNode(nn) => nn.0.clone(),
        Term::BlankNode(b) => b.clone(),
        _ => rena_rdf::encoded::frame_text(t),
    }
}

impl NodeStore {
    /// 打开 `v8` 压缩词典（`NODE v2` 27B 槽位 + `RST8` 前缀压缩；默认 `V8NodeOpenSpec`）
    pub fn open_v8(dir: &Path, salt: TenantSalt) -> Result<Self, StorageError> {
        Self::open_v8_with_cache_options(dir, salt, NodeCacheOptions::default())
    }

    /// 带显式缓存预算打开 `v8` 压缩词典
    pub fn open_v8_with_cache_options(
        dir: &Path,
        salt: TenantSalt,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_v8_with_cold_dict(
            dir,
            salt,
            false,
            false,
            cache_opts,
            DictColdOptions::default(),
            V8NodeOpenSpec::default(),
        )
    }

    #[allow(dead_code)]
    pub(crate) fn open_readonly_v8(
        dir: &Path,
        salt: TenantSalt,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_v8_with_cold_dict(
            dir,
            salt,
            true,
            require_nodes_file,
            cache_opts,
            DictColdOptions::default(),
            V8NodeOpenSpec::default(),
        )
    }

    #[doc(hidden)]
    pub fn open_v8_with_options(
        dir: &Path,
        salt: TenantSalt,
        readonly: bool,
        cache_opts: NodeCacheOptions,
        cold_opts: DictColdOptions,
    ) -> Result<Self, StorageError> {
        Self::open_v8_with_cold_dict(
            dir,
            salt,
            readonly,
            false,
            cache_opts,
            cold_opts,
            V8NodeOpenSpec::default(),
        )
    }

    #[doc(hidden)]
    pub fn open_v8_with_manifest_tail(
        dir: &Path,
        salt: TenantSalt,
        covered_str_len: u64,
        manifest_prefixes: Vec<String>,
    ) -> Result<Self, StorageError> {
        Self::open_v8_with_cold_dict(
            dir,
            salt,
            false,
            false,
            NodeCacheOptions::default(),
            DictColdOptions::default(),
            V8NodeOpenSpec {
                covered_str_len,
                manifest_prefixes,
                ..Default::default()
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_v8_with_cold_dict(
        dir: &Path,
        salt: TenantSalt,
        readonly: bool,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
        cold_opts: DictColdOptions,
        spec: V8NodeOpenSpec,
    ) -> Result<Self, StorageError> {
        open_v8::open_v8_with_cold_dict_impl(
            dir,
            salt,
            readonly,
            require_nodes_file,
            cache_opts,
            cold_opts,
            spec,
        )
    }

    /// 带显式缓存与 `#191` 冷词典开关打开 `v7`（供 `DiskDataset::open_internal` 控制挂载与回退）
    pub(crate) fn open_v7_with_cold_dict(
        dir: &Path,
        salt: TenantSalt,
        readonly: bool,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
        cold_opts: DictColdOptions,
        expected_super_gen: Option<u64>,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            readonly,
            true,
            require_nodes_file,
            cache_opts,
            cold_opts,
            expected_super_gen,
        )
    }

    /// 打开（默认缓存配置）：页 0 头校验 → 顺序扫槽位重建 forward → 字符串仓重建 str_index
    pub fn open(dir: &Path, salt: TenantSalt) -> Result<Self, StorageError> {
        Self::open_with_cache_options(dir, salt, NodeCacheOptions::default())
    }

    /// 带显式缓存预算打开（`#148`；`v7` 默认开启内联标量）
    pub fn open_with_cache_options(
        dir: &Path,
        salt: TenantSalt,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            false,
            true,
            false,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    /// 打开 `v7` 格式词典（开启 `0xA..=0xE` 内联保序标量 + `99B` TT + `TAG_LITERAL_INLINE` 禁 `\u0000`）
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn open_v7(dir: &Path, salt: TenantSalt) -> Result<Self, StorageError> {
        Self::open_v7_with_cache_options(dir, salt, NodeCacheOptions::default())
    }

    /// 带显式缓存预算打开 `v7` 格式词典
    pub fn open_v7_with_cache_options(
        dir: &Path,
        salt: TenantSalt,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            false,
            true,
            false,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    /// v4 legacy 只读臂（仅供 `rena migrate` 消费）
    pub fn open_legacy_v4(dir: &Path, salt: TenantSalt) -> Result<Self, StorageError> {
        Self::open_mode(dir, salt, true)
    }

    pub(crate) fn open_readonly_legacy_v4(
        dir: &Path,
        salt: TenantSalt,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            true,
            true,
            false,
            require_nodes_file,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    pub(crate) fn open_readonly_v5(
        dir: &Path,
        salt: TenantSalt,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            true,
            false,
            require_nodes_file,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn open_readonly_v6(
        dir: &Path,
        salt: TenantSalt,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            true,
            false,
            require_nodes_file,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn open_readonly_v7(
        dir: &Path,
        salt: TenantSalt,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            false,
            true,
            true,
            require_nodes_file,
            cache_opts,
            DictColdOptions::default(),
            None,
        )
    }

    pub(crate) fn open_mode(
        dir: &Path,
        salt: TenantSalt,
        legacy_v4: bool,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            legacy_v4,
            false,
            false,
            false,
            NodeCacheOptions::default(),
            DictColdOptions::default(),
            None,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn open_legacy_rw_for_tests(
        dir: &Path,
        salt: TenantSalt,
        legacy_v4: bool,
        inline_scalars: bool,
    ) -> Result<Self, StorageError> {
        Self::open_read_mode(
            dir,
            salt,
            legacy_v4,
            false,
            inline_scalars,
            false,
            NodeCacheOptions::default(),
            DictColdOptions {
                cold_tier_enabled: false,
                ..Default::default()
            },
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_read_mode(
        dir: &Path,
        salt: TenantSalt,
        legacy_v4: bool,
        readonly: bool,
        inline_scalars: bool,
        require_nodes_file: bool,
        cache_opts: NodeCacheOptions,
        cold_opts: DictColdOptions,
        allow_cold_super_gen: Option<u64>,
    ) -> Result<Self, StorageError> {
        let pages = if readonly {
            PageStore::open_readonly_optional(
                &dir.join("nodes.dat"),
                u32::from(require_nodes_file),
            )?
        } else {
            PageStore::create_or_open(&dir.join("nodes.dat"))?
        };
        let rdf12_counters = Arc::new(rdf12_cold::Rdf12ColdCounters::default());
        let (tt, tt_hot, mounted_base_rtt) = Self::open_tt_with_cold(
            dir,
            &salt,
            readonly,
            inline_scalars,
            legacy_v4,
            &cold_opts,
            allow_cold_super_gen,
            None,
            false,
            &rdf12_counters,
        )?;
        let (rix, rix_opened, mounted_base_rrx) = Self::open_rix_with_cold(
            dir,
            &salt,
            readonly,
            inline_scalars,
            legacy_v4,
            &cold_opts,
            allow_cold_super_gen,
            None,
            None,
            false,
            &rdf12_counters,
        )?;
        let mut rix_map: HashMap<u128, Vec<u128>> = HashMap::new();
        let initial_rix_v7 = match rix_opened {
            tt_store::RixOpenRecords::Legacy36(rix_records) => {
                for (r, t) in rix_records {
                    rix_map.entry(t).or_default().push(r);
                }
                Vec::new()
            }
            tt_store::RixOpenRecords::V7(ops) => ops,
        };

        let dict_cold_counters = Arc::new(DictColdRuntimeCounters::default());
        let nodes_page_count = pages.page_count()?;
        let mut header: Option<(u32, u32)> = None;
        if nodes_page_count > 0 {
            if let Ok(head) = pages.read_page(0) {
                let body = &head[PAGE_HEADER_SIZE..];
                if &body[..4] != NODE_MAGIC {
                    return Err(StorageError::Corruption(
                        "nodes.dat 头页 magic 不匹配".into(),
                    ));
                }
                let version = u16::from_le_bytes(body[4..6].try_into().unwrap());
                if version != NODE_VERSION {
                    return Err(StorageError::Corruption(format!(
                        "nodes.dat 格式版本不支持：{version}"
                    )));
                }
                header = Some((
                    u32::from_le_bytes(body[8..12].try_into().unwrap()),
                    u32::from_le_bytes(body[12..16].try_into().unwrap()),
                ));
            }
        }

        let str_path = dir.join("str_store.dat");
        #[cfg(not(target_arch = "wasm32"))]
        let mut mounted_base = if let (Some(super_gen), Some((hdr_no, hdr_gen))) =
            (allow_cold_super_gen, header)
        {
            if cold_opts.cold_tier_enabled && inline_scalars && !legacy_v4 && nodes_page_count > 0 {
                let actual_str_len = std::fs::metadata(&str_path).map(|m| m.len()).unwrap_or(0);
                dict_cold::lifecycle::try_mount_checkpoint_dict(
                    dir,
                    &salt,
                    super_gen,
                    inline_scalars,
                    &pages,
                    hdr_no,
                    hdr_gen,
                    &str_path,
                    actual_str_len,
                    cold_opts.cold_read_mode,
                    cold_opts.cold_cache_max_bytes,
                    &dict_cold_counters.bloom_rejects,
                    &dict_cold_counters.block_reads,
                )?
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let mut mounted_base: Option<Arc<dict_cold::reader::FrozenDictRun>> = {
            let _ = allow_cold_super_gen;
            None
        };

        let mut strs_opened = None;
        if let Some(ref base_run) = mounted_base {
            match str_store::StrStore::open_mode_from_offset_checked(
                &str_path,
                base_run.header.covered_str_len,
                readonly,
                inline_scalars,
                |h| base_run.lookup_str_index(h),
            ) {
                Ok(ok) => {
                    strs_opened = Some(ok);
                }
                Err(err) if dict_cold::is_rdi_cold_corruption(&err) => {
                    tracing::warn!(
                        dir = %dir.display(),
                        reason = %err,
                        "冷词典尾段比对命中损坏 .rdi，回退全量权威扫描"
                    );
                    mounted_base = None;
                }
                Err(err) => return Err(err),
            }
        }

        let (strs, str_reader, records, forbidden_v7_hashes) = match strs_opened {
            Some(ok) => ok,
            None => str_store::StrStore::open_mode_checked(&str_path, readonly, inline_scalars)?,
        };

        // 全量或尾段增量装载 str_index_hot（不载入原文！）；同 hash 出现时冷读校验防撞库
        let mut str_index_hot = new_sharded_str_hot();
        let mut str_hot_cnt = 0usize;
        for (hash, loc) in records {
            let shard = str_index_hot[hash_shard(hash)].get_mut().unwrap();
            if let Some(&(existing_loc, _, _)) = shard.map.get(&hash) {
                let existing_text = str_reader.read_at(existing_loc, hash)?;
                let new_text = str_reader.read_at(loc, hash)?;
                if existing_text != new_text {
                    return Err(StorageError::Corruption(format!(
                        "字符串仓撞库：hash {hash:#x} 对应两份不同原文"
                    )));
                }
            } else {
                shard.map.insert(hash, (loc, 0, true));
                str_hot_cnt += 1;
            }
        }

        let mut next_ordinal = 1u32;
        let mut generation = 0u32;
        let mut forward_hot = new_sharded_forward_hot();
        let mut fwd_hot_cnt = 0usize;

        if nodes_page_count == 0 {
            if !readonly {
                Self::write_header(&pages, next_ordinal, generation)?;
                pages.sync()?;
            }
        } else if let Some(ref base_run) = mounted_base {
            // 双摘要与页 0 已通过校验：0 堆挂载 cold_dict_c，跳过 nodes.dat[1..] 全扫！
            next_ordinal = base_run.header.covered_next_ordinal.max(1);
            generation = base_run.header.covered_generation;
        } else {
            let mut max_ordinal = 0u32;
            let mut max_gen = 0u32;
            for pid in 1..nodes_page_count {
                let page = pages.read_page(pid)?;
                for chunk in page[PAGE_HEADER_SIZE..].chunks_exact(NODE_RECORD_SIZE) {
                    let id = u64::from_le_bytes(chunk[..8].try_into().unwrap());
                    if id == 0 {
                        continue;
                    }
                    let flags = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
                    if flags & FLAG_TOMBSTONE != 0 {
                        continue;
                    }
                    let enc = EncodedTerm::from_bytes(chunk[16..56].try_into().unwrap());
                    Self::validate_dict_entry_with_flags(
                        id,
                        &enc,
                        None,
                        inline_scalars,
                        (!forbidden_v7_hashes.is_empty()).then_some(&forbidden_v7_hashes),
                    )?;
                    max_ordinal = max_ordinal.max(term_id_ordinal(id));
                    max_gen = max_gen.max(term_id_generation(id));
                    if forward_hot[enc_shard(&enc)]
                        .get_mut()
                        .unwrap()
                        .map
                        .insert(enc, (Some(id), 0))
                        .is_none()
                    {
                        fwd_hot_cnt += 1;
                    }
                }
            }
            match header {
                Some((no, gen)) => {
                    next_ordinal = no;
                    generation = gen;
                }
                None => {
                    generation = max_gen;
                }
            }
            next_ordinal = next_ordinal.max(max_ordinal.saturating_add(1)).max(1);
            if header.is_none() && !readonly {
                Self::write_header(&pages, next_ordinal, generation)?;
                pages.sync()?;
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        let init_dict_seq = dict_cold::lifecycle::max_dict_cold_seq_in_dir(dir);
        #[cfg(target_arch = "wasm32")]
        let init_dict_seq = 0u64;
        #[cfg(not(target_arch = "wasm32"))]
        let init_rdf12_seq = rdf12_cold::lifecycle::max_rdf12_seq_in_dir(dir);
        #[cfg(target_arch = "wasm32")]
        let init_rdf12_seq = 0u64;

        Ok(Self {
            pages,
            strs: Mutex::new(strs),
            str_reader,
            salt,
            forward_hot,
            str_index_hot,
            forward_hot_count: AtomicUsize::new(fwd_hot_cnt),
            str_index_hot_count: AtomicUsize::new(str_hot_cnt),
            forward_cache: new_sharded_forward_cache(cold_opts.forward_cache_max_bytes),
            str_index_cache: new_sharded_str_index_cache(cold_opts.str_index_cache_max_bytes),
            forward_cache_epoch: AtomicU64::new(0),
            str_index_cache_epoch: AtomicU64::new(0),
            cold_dict: RwLock::new(Arc::new(DictColdState {
                base_run: mounted_base,
                ckpt_extra_runs: Vec::new(),
                runtime_runs: Vec::new(),
            })),
            cold_dict_epoch: AtomicU64::new(0),
            dict_freeze_lock: Mutex::new(()),
            pending_ckpt_fwd_delta: Mutex::new(HashMap::new()),
            dict_cold_opts: cold_opts,
            dict_dir: dir.to_path_buf(),
            dict_cold_seq: AtomicU64::new(init_dict_seq),
            dict_cold_counters,
            strings_cache: new_sharded_string_cache(cache_opts.dict_cache_max_bytes),
            readonly_wal_strings: readonly.then(|| RwLock::new(HashMap::new())),
            next_ordinal: Mutex::new(next_ordinal),
            generation: Mutex::new(generation),
            dirty_slots: new_sharded_maps(),
            dirty_seq: AtomicU64::new(1),
            dirty_count: AtomicUsize::new(0),
            dirty_cold_runs: RwLock::new(Arc::from([])),
            dirty_cold_count: AtomicUsize::new(0),
            dirty_cold_bytes: AtomicU64::new(0),
            dirty_cold_epoch: AtomicU64::new(0),
            page_cache: new_sharded_page_cache(cache_opts.page_cache_max_bytes),
            page_epoch: AtomicU64::new(0),
            decode_memo: ShardedDecodeMemo::default(),
            tt: Mutex::new(tt),
            tt_hot,
            tt_cache: rdf12_cold::new_sharded_tt_cache(cold_opts.rdf12_cache_max_bytes),
            tt_cold: RwLock::new(Arc::new(rdf12_cold::TtColdState {
                base_run: mounted_base_rtt,
                runtime_runs: Vec::new(),
            })),
            tt_cold_epoch: AtomicU64::new(0),
            tt_freeze_lock: Mutex::new(()),
            rdf12_cold_seq: AtomicU64::new(init_rdf12_seq),
            rdf12_counters,
            rix: Mutex::new(rix),
            reifier_ix: RwLock::new(rix_map),
            mounted_base_rrx: Mutex::new(mounted_base_rrx),
            initial_rix_v7: Mutex::new(initial_rix_v7),
            inline_scalars,
            legacy_v4,
            readonly,
            slot_version: NodeSlotVersion::V1,
            is_v8_dict: false,
            page_cache_misses: AtomicU64::new(0),
            str_cold_reads: AtomicU64::new(0),
            fail_next_page_write: AtomicBool::new(false),
            page_read_hook: RwLock::new(None),
        })
    }

    pub(crate) fn dict_cold_run_count(&self) -> usize {
        read(&self.cold_dict)
            .map(|s| s.ckpt_runs_vec().len() + s.runtime_runs.len())
            .unwrap_or(0)
    }

    pub(crate) fn slot_version_info(&self) -> (u16, usize) {
        (self.slot_version as u16, self.slot_version.record_size())
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn cold_dict_mounted(&self) -> bool {
        read(&self.cold_dict)
            .map(|s| s.base_run.is_some())
            .unwrap_or(false)
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn mounted_cold_dict_path(&self) -> Option<PathBuf> {
        read(&self.cold_dict)
            .ok()
            .and_then(|s| s.base_run.as_ref().map(|r| r.handle.path.clone()))
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn mounted_cold_rtt_path(&self) -> Option<PathBuf> {
        read(&self.tt_cold)
            .ok()
            .and_then(|s| s.base_run.as_ref().map(|r| r.handle.path.clone()))
    }

    pub fn dirty_cold_run_count(&self) -> usize {
        self.dirty_cold_count.load(Ordering::Acquire)
    }

    pub fn dirty_cold_total_bytes(&self) -> u64 {
        self.dirty_cold_bytes.load(Ordering::Acquire)
    }

    /// 测试辅助：当前内存未落盘 `dirty_slots` 槽位数
    #[doc(hidden)]
    pub fn debug_dirty_count(&self) -> usize {
        self.dirty_count.load(Ordering::Acquire)
    }

    pub(crate) fn take_mounted_base_rrx(
        &self,
    ) -> Result<Option<Arc<rdf12_cold::reader::FrozenRixRun>>, StorageError> {
        Ok(lock(&self.mounted_base_rrx)?.take())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_tt_with_cold(
        dir: &Path,
        salt: &TenantSalt,
        readonly: bool,
        inline_scalars: bool,
        legacy_v4: bool,
        cold_opts: &DictColdOptions,
        allow_cold_super_gen: Option<u64>,
        premounted: Option<Arc<rdf12_cold::reader::FrozenTtRun>>,
        strict_v8: bool,
        counters: &Arc<rdf12_cold::Rdf12ColdCounters>,
    ) -> Result<
        (
            tt_store::TtStore,
            rdf12_cold::ShardedTtHot,
            Option<Arc<rdf12_cold::reader::FrozenTtRun>>,
        ),
        StorageError,
    > {
        let tt_path = dir.join("tt.dat");
        #[cfg(target_arch = "wasm32")]
        let _ = inline_scalars;
        #[cfg(not(target_arch = "wasm32"))]
        let mut mounted = if premounted.is_some() {
            premounted
        } else if let Some(sg) = allow_cold_super_gen {
            if cold_opts.cold_tier_enabled && inline_scalars && !legacy_v4 {
                let actual_len = std::fs::metadata(&tt_path).map(|m| m.len()).unwrap_or(0);
                rdf12_cold::lifecycle::try_mount_checkpoint_rtt(
                    dir,
                    salt,
                    sg,
                    &tt_path,
                    actual_len,
                    cold_opts.cold_read_mode,
                    cold_opts.rdf12_cache_max_bytes,
                    &counters.block_reads,
                    &counters.bloom_rejects,
                )
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let mut mounted: Option<Arc<rdf12_cold::reader::FrozenTtRun>> = {
            let _ = (salt, legacy_v4, cold_opts, allow_cold_super_gen, counters);
            premounted
        };
        let populate = |recs: Vec<(u128, tt_store::TtRecord, u64)>,
                        base: Option<&Arc<rdf12_cold::reader::FrozenTtRun>>|
         -> Result<rdf12_cold::ShardedTtHot, StorageError> {
            let mut hot = rdf12_cold::ShardedTtHot::new();
            for (h, rec, end_off) in recs {
                let idx = rdf12_cold::tt_shard_idx(h);
                let shard = hot.shards[idx].get_mut().unwrap();
                if let Some(&(existing, _, _)) = shard.map.get(&h) {
                    if existing != rec {
                        return Err(StorageError::HashCollision);
                    }
                    continue;
                }
                if let Some(cold) = base {
                    if let Some(existing) = cold.lookup(h)? {
                        if existing != rec {
                            return Err(StorageError::HashCollision);
                        }
                        continue;
                    }
                }
                if shard.map.insert(h, (rec, 0, end_off)).is_none() {
                    hot.count.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(hot)
        };
        if let Some(ref base) = mounted {
            match tt_store::TtStore::open_mode_from_offset_with_end(
                &tt_path,
                readonly,
                base.header.covered_len,
            ) {
                Ok((tt, tail)) => match populate(tail, Some(base)) {
                    Ok(hot) => return Ok((tt, hot, mounted)),
                    Err(e @ StorageError::HashCollision) => return Err(e),
                    Err(e) if !strict_v8 && rdf12_cold::is_rdf12_cold_corruption(&e) => {
                        tracing::warn!(error = %e, "冷 .rtt 尾段核验失败，回退全量扫描 tt.dat");
                        mounted = None;
                    }
                    Err(e) => return Err(e),
                },
                Err(e) if !strict_v8 => {
                    tracing::warn!(error = %e, "冷 .rtt 尾段偏移读取失败，回退全量扫描 tt.dat");
                    mounted = None;
                }
                Err(e) => return Err(e),
            }
        }
        let _ = mounted;
        let (tt, recs) = tt_store::TtStore::open_mode_with_end(&tt_path, readonly)?;
        let hot = populate(recs, None)?;
        Ok((tt, hot, None))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_rix_with_cold(
        dir: &Path,
        salt: &TenantSalt,
        readonly: bool,
        inline_scalars: bool,
        legacy_v4: bool,
        cold_opts: &DictColdOptions,
        allow_cold_super_gen: Option<u64>,
        premounted: Option<Arc<rdf12_cold::reader::FrozenRixRun>>,
        v8_covered_rix_len: Option<u64>,
        strict_v8: bool,
        counters: &Arc<rdf12_cold::Rdf12ColdCounters>,
    ) -> Result<
        (
            tt_store::RixStore,
            tt_store::RixOpenRecords,
            Option<Arc<rdf12_cold::reader::FrozenRixRun>>,
        ),
        StorageError,
    > {
        let rix_path = dir.join("rix.dat");
        if let Some(base) = premounted {
            let (rix, recs) = tt_store::RixStore::open_mode_v7_from_offset(
                &rix_path,
                readonly,
                inline_scalars,
                base.header.covered_len,
            )?;
            return Ok((rix, recs, Some(base)));
        }
        if strict_v8 {
            let start_off = v8_covered_rix_len.unwrap_or(0);
            let (rix, recs) = tt_store::RixStore::open_mode_v7_from_offset(
                &rix_path,
                readonly,
                inline_scalars,
                start_off,
            )?;
            return Ok((rix, recs, None));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !strict_v8 {
            if let Some(sg) = allow_cold_super_gen {
                if cold_opts.cold_tier_enabled && inline_scalars && !legacy_v4 {
                    let actual_len = std::fs::metadata(&rix_path).map(|m| m.len()).unwrap_or(0);
                    if let Some(base) = rdf12_cold::lifecycle::try_mount_checkpoint_rrx(
                        dir,
                        salt,
                        sg,
                        &rix_path,
                        actual_len,
                        cold_opts.cold_read_mode,
                        cold_opts.rdf12_cache_max_bytes,
                        &counters.block_reads,
                        &counters.bloom_rejects,
                    ) {
                        match tt_store::RixStore::open_mode_v7_from_offset(
                            &rix_path,
                            readonly,
                            inline_scalars,
                            base.header.covered_len,
                        ) {
                            Ok((rix, recs)) => return Ok((rix, recs, Some(base))),
                            Err(e) => {
                                tracing::warn!(error = %e, "冷 .rrx 尾段偏移读取失败，回退全量扫描 rix.dat");
                            }
                        }
                    }
                }
            }
        }
        let _ = (
            salt,
            legacy_v4,
            cold_opts,
            allow_cold_super_gen,
            strict_v8,
            counters,
        );
        let (rix, recs) = tt_store::RixStore::open_mode_v7(&rix_path, readonly, inline_scalars)?;
        Ok((rix, recs, None))
    }

    pub(crate) fn lookup_tt_record(
        &self,
        hash: u128,
    ) -> Result<Option<tt_store::TtRecord>, StorageError> {
        let shard_idx = rdf12_cold::tt_shard_idx(hash);
        {
            let hot = read(&self.tt_hot.shards[shard_idx])?;
            if let Some(&(rec, _, _)) = hot.map.get(&hash) {
                return Ok(Some(rec));
            }
        }
        {
            let cache = read(&self.tt_cache[shard_idx])?;
            if let Some(rec) = cache.get(hash) {
                return Ok(Some(rec));
            }
        }
        let cold_epoch0 = self.tt_cold_epoch.load(Ordering::SeqCst);
        let cold_state = Arc::clone(&*read(&self.tt_cold)?);
        if let Some(rec) = cold_state.lookup(hash)? {
            if let Ok(mut cache) = self.tt_cache[shard_idx].try_write() {
                if self.tt_cold_epoch.load(Ordering::SeqCst) == cold_epoch0 {
                    cache.insert(hash, rec);
                }
            }
            return Ok(Some(rec));
        }
        Ok(None)
    }

    /// 写页 0 头：magic + version + flags(0) + next_ordinal + generation
    pub(crate) fn write_header(
        pages: &PageStore,
        next_ordinal: u32,
        generation: u32,
    ) -> Result<(), StorageError> {
        Self::write_header_versioned(pages, NODE_VERSION, next_ordinal, generation)
    }

    pub(crate) fn write_header_versioned(
        pages: &PageStore,
        version: u16,
        next_ordinal: u32,
        generation: u32,
    ) -> Result<(), StorageError> {
        let mut body = Vec::with_capacity(16);
        body.extend_from_slice(NODE_MAGIC);
        body.extend_from_slice(&version.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&next_ordinal.to_le_bytes());
        body.extend_from_slice(&generation.to_le_bytes());
        pages.write_page(0, &body)
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_prefixes(&self) -> Result<Vec<String>, StorageError> {
        self.str_reader.snapshot_prefixes()
    }

    fn read_cold_string_v8(&self, hash: u128, str_off: u64) -> Result<Arc<str>, StorageError> {
        let text = match self.str_reader.try_read_v8_at(str_off, hash)? {
            str_store::V8ReadAttempt::Hit(s) => s,
            str_store::V8ReadAttempt::NeedFlush => {
                lock(&self.strs)?.flush_buf()?;
                self.str_reader.read_at_v8(str_off, hash)?
            }
        };
        self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut cache) = self.strings_cache[hash_shard(hash)].0.try_write() {
            cache.insert(hash, Arc::clone(&text));
        }
        Ok(text)
    }

    /// 按已知 `StrLoc` 从冷盘读取并校验原文（若未过 `readable_len` 则先 `flush_buf()` 再读），
    /// 并以叶锁 `try_write` 尝试回填 `strings_cache`。调用方绝不能持有 `str_index` 或 `strs` 锁！
    fn read_cold_string_at(&self, hash: u128, loc: StrLoc) -> Result<Arc<str>, StorageError> {
        if self.is_v8_dict {
            return self.read_cold_string_v8(hash, loc.offset);
        }
        let end = loc.record_end()?;
        if end > self.str_reader.readable_len() {
            // H1：刚追加但尚在 BufWriter 用户态缓冲中的冷词，先刷缓冲推进 readable_len 再按偏移读
            lock(&self.strs)?.flush_buf()?;
        }
        let text = self.str_reader.read_at(loc, hash)?;
        self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut cache) = self.strings_cache[hash_shard(hash)].0.try_write() {
            cache.insert(hash, Arc::clone(&text));
        }
        Ok(text)
    }

    fn resolve_string_with_off(
        &self,
        hash: u128,
        str_off: u64,
    ) -> Result<Option<Arc<str>>, StorageError> {
        let shard_idx = hash_shard(hash);
        if let Some(hit) = read(&self.strings_cache[shard_idx].0)?.get(&hash) {
            return Ok(Some(hit));
        }
        if let Some(ref overlay) = self.readonly_wal_strings {
            if let Some(hit) = read(overlay)?.get(&hash) {
                return Ok(Some(Arc::clone(hit)));
            }
        }
        if self.is_v8_dict && str_off >= slot_codec::MIN_VALID_STR_OFF_V8 {
            return self.read_cold_string_v8(hash, str_off).map(Some);
        }
        let Some(loc) = self.try_str_index_get(hash)? else {
            return Ok(None);
        };
        self.read_cold_string_at(hash, loc).map(Some)
    }

    /// 统一解析字符串原文：
    /// 1. 查 `strings_cache`（共享读锁 + CLOCK 引用位，零 I/O）；
    /// 2. 只读模式查非驱逐 `readonly_wal_strings`（C2：WAL-only 冷词永不丢）；
    /// 3. 查 `hot -> cache -> cold` 取 `StrLoc`，再锁外按偏移冷读 `str_store.dat`。
    fn resolve_string(&self, hash: u128) -> Result<Option<Arc<str>>, StorageError> {
        let shard_idx = hash_shard(hash);
        if let Some(hit) = read(&self.strings_cache[shard_idx].0)?.get(&hash) {
            return Ok(Some(hit));
        }
        if let Some(ref overlay) = self.readonly_wal_strings {
            if let Some(hit) = read(overlay)?.get(&hash) {
                return Ok(Some(Arc::clone(hit)));
            }
        }
        let Some(loc) = self.try_str_index_get(hash)? else {
            return Ok(None);
        };
        self.read_cold_string_at(hash, loc).map(Some)
    }

    /// Issue `#151` (`V6-M04` Step 1): 无 `flush_buf()` 解析字符串原文（覆盖热缓存 + 只读覆盖层 +
    /// `StrStore` `BufWriter` 未刷盘内存尾切片 `readable_len..write_pos` + 已落 OS 页缓存切片）。
    #[allow(dead_code)]
    pub(crate) fn resolve_string_no_flush(
        &self,
        hash: u128,
    ) -> Result<Option<Arc<str>>, StorageError> {
        let shard_idx = hash_shard(hash);
        if let Some(hit) = read(&self.strings_cache[shard_idx].0)?.get(&hash) {
            return Ok(Some(hit));
        }
        if let Some(ref overlay) = self.readonly_wal_strings {
            if let Some(hit) = read(overlay)?.get(&hash) {
                return Ok(Some(Arc::clone(hit)));
            }
        }
        let Some(loc) = self.try_str_index_get(hash)? else {
            return Ok(None);
        };
        let text = if self.is_v8_dict {
            match self.str_reader.try_read_v8_at(loc.offset, hash)? {
                str_store::V8ReadAttempt::Hit(s) => {
                    self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
                    s
                }
                str_store::V8ReadAttempt::NeedFlush => {
                    let strs = lock(&self.strs)?;
                    match self.str_reader.try_read_v8_at(loc.offset, hash)? {
                        str_store::V8ReadAttempt::Hit(s) => {
                            drop(strs);
                            self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
                            s
                        }
                        str_store::V8ReadAttempt::NeedFlush => {
                            strs.read_unflushed_v8(loc.offset, hash)?.ok_or_else(|| {
                                StorageError::Corruption(format!(
                                    "str_store v8 unflushed record missing at offset {}",
                                    loc.offset
                                ))
                            })?
                        }
                    }
                }
            }
        } else {
            let end = loc.record_end()?;
            if end <= self.str_reader.readable_len() {
                let t = self.str_reader.read_at(loc, hash)?;
                self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
                t
            } else {
                let strs = lock(&self.strs)?;
                if end <= self.str_reader.readable_len() {
                    drop(strs);
                    let t = self.str_reader.read_at(loc, hash)?;
                    self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
                    t
                } else {
                    strs.read_unflushed(loc, hash)?.ok_or_else(|| {
                        StorageError::Corruption(format!(
                            "str_store unflushed record missing at offset {}",
                            loc.offset
                        ))
                    })?
                }
            }
        };
        if let Ok(mut cache) = self.strings_cache[shard_idx].0.try_write() {
            cache.insert(hash, Arc::clone(&text));
        }
        Ok(Some(text))
    }

    fn verify_str_text_at(&self, hash: u128, loc: StrLoc, text: &str) -> Result<(), StorageError> {
        let shard_idx = hash_shard(hash);
        let existing = if let Some(hit) = read(&self.strings_cache[shard_idx].0)?.get(&hash) {
            hit
        } else {
            self.read_cold_string_at(hash, loc)?
        };
        if existing.as_ref() != text {
            return Err(StorageError::HashCollision);
        }
        Ok(())
    }

    /// 碰撞二次校验登记（ADR-A3 + H4 无自锁 + `#191` `cold_dict_epoch` 重试协议）：
    /// 1. 先按 `hot -> cache -> cold` 查已有 `StrLoc`；命中则在 `strings_cache` miss 时经 `StrReader` 回源核对原文；
    /// 2. 未命中则获取 `str_index_hot[j]` 写锁二次确认（遇 `cold_dict_epoch` 变更则重试防重复追加）；
    /// 3. 仍未命中则按锁序 `str_index_hot[j] -> strs` 追加写盘并分配分片递增 `hot_seq`，释锁后回填 `strings_cache`。
    fn register_string(&self, hash: u128, text: &str) -> Result<u64, StorageError> {
        self.register_string_inner(hash, text, false)
    }

    fn pin_str_index_hot_for_tt(&self, hash: u128, loc: StrLoc) -> Result<(), StorageError> {
        let mut idx = write(&self.str_index_hot[hash_shard(hash)])?;
        let next_seq = idx.seq + 1;
        let mut bump = false;
        if let Some(ent) = idx.map.get_mut(&hash) {
            if !ent.2 {
                ent.1 = next_seq;
                ent.2 = true;
                bump = true;
            }
        } else {
            idx.map.insert(hash, (loc, next_seq, true));
            bump = true;
            self.str_index_hot_count.fetch_add(1, Ordering::Relaxed);
        }
        if bump {
            idx.seq = next_seq;
        }
        Ok(())
    }

    fn register_string_inner(
        &self,
        hash: u128,
        text: &str,
        pin_in_str_index: bool,
    ) -> Result<u64, StorageError> {
        let shard_idx = hash_shard(hash);
        let persist_cold = pin_in_str_index || !self.is_v8_dict;
        let new_offset = loop {
            let cold_epoch0 = self.cold_dict_epoch.load(Ordering::SeqCst);
            if let Some(loc) = self.try_str_index_get(hash)? {
                self.verify_str_text_at(hash, loc, text)?;
                if self.is_v8_dict && pin_in_str_index {
                    self.pin_str_index_hot_for_tt(hash, loc)?;
                }
                return Ok(loc.offset);
            }

            let res: Result<Result<StrLoc, StrLoc>, ()> = {
                let mut idx = write(&self.str_index_hot[shard_idx])?;
                if let Some(&(loc, _, cur_pin)) = idx.map.get(&hash) {
                    if self.is_v8_dict && pin_in_str_index && !cur_pin {
                        idx.seq += 1;
                        let hot_seq = idx.seq;
                        idx.map.insert(hash, (loc, hot_seq, true));
                    }
                    Ok(Err(loc))
                } else if self.cold_dict_epoch.load(Ordering::SeqCst) != cold_epoch0 {
                    Err(())
                } else {
                    let loc = if self.is_v8_dict {
                        lock(&self.strs)?.append_v8(text)?
                    } else {
                        lock(&self.strs)?.append(hash, text)?
                    };
                    idx.seq += 1;
                    let hot_seq = idx.seq;
                    if idx.map.insert(hash, (loc, hot_seq, persist_cold)).is_none() {
                        self.str_index_hot_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Ok(loc))
                }
            };

            match res {
                Err(()) => continue,
                Ok(Err(existing_loc)) => {
                    self.verify_str_text_at(hash, existing_loc, text)?;
                    return Ok(existing_loc.offset);
                }
                Ok(Ok(loc)) => break loc.offset,
            }
        };

        if let Ok(mut cache) = self.strings_cache[shard_idx].0.try_write() {
            cache.insert(hash, Arc::<str>::from(text));
        }
        Ok(new_offset)
    }

    fn record_dirty_slot(
        &self,
        ordinal: u32,
        id: TermId,
        flags: u64,
        enc: EncodedTerm,
        hot_seq: u64,
        str_off: u64,
    ) -> Result<(), StorageError> {
        let seq = self.dirty_seq.fetch_add(1, Ordering::Relaxed);
        let mut shard = write(&self.dirty_slots[ordinal_shard(ordinal)].0)?;
        if shard
            .insert(ordinal, (id, flags, enc, seq, hot_seq, str_off))
            .is_none()
        {
            self.dirty_count.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// 编码：命中缓存直接返回；未命中分配 ordinal 并登记脏槽位（页写延迟到 flush）
    pub fn encode_term(&self, t: &Term) -> Result<TermId, StorageError> {
        self.encode_term_with_flag(t).map(|(id, _, _)| id)
    }

    /// 带编码体与新分配标志的编码接口
    pub fn encode_term_with_flag(
        &self,
        t: &Term,
    ) -> Result<(TermId, EncodedTerm, bool), StorageError> {
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        if self.inline_scalars {
            if let Some(inline_id) = encode_inline_term_id(t) {
                return Ok((inline_id, enc, false));
            }
        }
        let (id, is_new) = self.intern_encoded_or_lookup(
            &enc,
            || self.verify_hot_term_collision(&enc, t),
            || {
                if let Some(hash) = enc.str_key() {
                    if enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4 {
                        if let Term::Triple(tt) = t {
                            self.register_triple(tt)?;
                        }
                        return Ok(0);
                    }
                    return self.register_string(hash, &term_text(t));
                }
                Ok(0)
            },
        )?;
        Ok((id, enc, is_new))
    }

    /// NamedNode 快速编码（免构造临时 Term::NamedNode(String) 堆分配）
    pub fn encode_named_node_with_flag(
        &self,
        iri: &str,
    ) -> Result<(TermId, EncodedTerm, bool), StorageError> {
        let enc = EncodedTerm::encode_named_node(iri, &self.salt);
        let (id, is_new) = self.intern_encoded_or_lookup(
            &enc,
            || self.verify_hot_iri_collision(&enc, iri),
            || {
                if let Some(hash) = enc.str_key() {
                    return self.register_string(hash, iri);
                }
                Ok(0)
            },
        )?;
        Ok((id, enc, is_new))
    }

    /// 3 态只读前向查询：区分未注册 `Ok(None)`、已登记/内联 `Ok(Some(id))` 与底层损坏/撞库 `Err(StorageError)`
    pub fn try_lookup(&self, t: &Term) -> Result<Option<TermId>, StorageError> {
        if self.inline_scalars {
            if let Some(inline_id) = encode_inline_term_id(t) {
                return Ok(Some(inline_id));
            }
        }
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        if let Some(id) = self.try_get(&enc)? {
            self.verify_hot_term_collision(&enc, t)?;
            return Ok(Some(id));
        }
        Ok(None)
    }

    /// 3 态只读 NamedNode 前向查询
    #[allow(dead_code)]
    pub fn try_lookup_named_node(&self, iri: &str) -> Result<Option<TermId>, StorageError> {
        let enc = EncodedTerm::encode_named_node(iri, &self.salt);
        if let Some(id) = self.try_get(&enc)? {
            self.verify_hot_iri_collision(&enc, iri)?;
            return Ok(Some(id));
        }
        Ok(None)
    }

    /// 只读前向查询兼容封装（仅供遗留测试；全部生产路径已迁移 `try_lookup` / `try_get`）
    #[doc(hidden)]
    pub fn lookup(&self, t: &Term) -> Option<TermId> {
        self.try_lookup(t).ok().flatten()
    }

    fn read_slot_record(
        &self,
        ordinal: u32,
    ) -> Result<Option<(u64, u64, EncodedTerm, u64)>, StorageError> {
        if ordinal == 0 {
            return Ok(None);
        }
        if self.dirty_count.load(Ordering::Acquire) != 0 {
            let dirty = read(&self.dirty_slots[ordinal_shard(ordinal)].0)?;
            if let Some(&(stored_id, flags, ref stored_enc, _seq, _hseq, str_off)) =
                dirty.get(&ordinal)
            {
                return Ok(Some((stored_id, flags, stored_enc.clone(), str_off)));
            }
        }
        if self.dirty_cold_count.load(Ordering::Acquire) != 0 {
            let dirty_epoch0 = self.dirty_cold_epoch.load(Ordering::SeqCst);
            let runs = Arc::clone(&*read(&self.dirty_cold_runs)?);
            for run in runs.iter().rev() {
                if let Some((id, flags, str_off, enc)) = run.lookup(ordinal)? {
                    return Ok(Some((id, flags, enc, str_off)));
                }
            }
            // 若并发 Phase 4.5 或 flush 刚刚清理旧 run：若 epoch 已前进先复检热槽或继续读已 sync 页
            if self.dirty_cold_epoch.load(Ordering::SeqCst) != dirty_epoch0
                && self.dirty_count.load(Ordering::Acquire) != 0
            {
                let dirty = read(&self.dirty_slots[ordinal_shard(ordinal)].0)?;
                if let Some(&(stored_id, flags, ref stored_enc, _seq, _hseq, str_off)) =
                    dirty.get(&ordinal)
                {
                    return Ok(Some((stored_id, flags, stored_enc.clone(), str_off)));
                }
            }
        }
        let (pid, slot) = self.slot_version.slot_location(ordinal)?;
        if pid >= self.pages.page_count()? {
            return Ok(None);
        }
        let page = self.read_page_cached(pid)?;
        self.slot_version.validate_page_trailer(&page[..])?;
        let rsz = self.slot_version.record_size();
        let off = PAGE_HEADER_SIZE + slot as usize * rsz;
        let Some(dec) = slot_codec::decode_slot(self.slot_version, ordinal, &page[off..off + rsz])?
        else {
            return Ok(None);
        };
        Ok(Some((dec.id, dec.flags, dec.enc, dec.str_off)))
    }

    /// `#194` 获取词典冻结锁以串行化 `nodes.dat` + 溢写层校验窗口
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn lock_dict_freeze(&self) -> Result<std::sync::MutexGuard<'_, ()>, StorageError> {
        lock(&self.dict_freeze_lock)
    }

    /// `#194` Full 校验阶段叠加尚未刷盘/仍在冷溢出段的权威槽位覆盖状态（由调用方持有 `dict_freeze_lock`）
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn overlay_dirty_live_ordinals_locked(
        &self,
        _freeze: &std::sync::MutexGuard<'_, ()>,
        apply: &mut impl FnMut(u32, Option<TermId>),
    ) -> Result<(), StorageError> {
        let runs = Arc::clone(&*read(&self.dirty_cold_runs)?);
        for run in runs.iter() {
            let mut cursor = run.cursor();
            while let Some((ord, id, flags, _str_off, _enc)) = cursor.next_entry()? {
                apply(ord, ((flags & FLAG_TOMBSTONE) == 0).then_some(id));
            }
        }
        for shard in self.dirty_slots.iter() {
            let guard = read(&shard.0)?;
            for (&ord, &(id, flags, _, _, _, _)) in guard.iter() {
                apply(ord, ((flags & FLAG_TOMBSTONE) == 0).then_some(id));
            }
        }
        Ok(())
    }

    /// 检验给定字典 `TermId` 是否仍与 live 非墓碑槽位及其 `EncodedTerm` 一致（拒绝跨实例/墓碑复用 `Dict(id)`）
    pub(crate) fn verify_dict_slot_matches(
        &self,
        id: TermId,
        enc: &EncodedTerm,
    ) -> Result<bool, StorageError> {
        if !is_dict_term_id(id) {
            return Ok(false);
        }
        let Some((stored_id, flags, stored_enc, _)) = self.read_slot_record(term_id_ordinal(id))?
        else {
            return Ok(false);
        };
        Ok(stored_id == id && (flags & FLAG_TOMBSTONE) == 0 && &stored_enc == enc)
    }

    /// Stage C / Stage E：核验给定 `TermId` 仍对应一个 live 非墓碑字典槽位
    pub(crate) fn is_live_dict_id(&self, id: TermId) -> Result<bool, StorageError> {
        if !is_dict_term_id(id) {
            return Ok(false);
        }
        let Some((stored_id, flags, _, _)) = self.read_slot_record(term_id_ordinal(id))? else {
            return Ok(false);
        };
        Ok(stored_id == id && (flags & FLAG_TOMBSTONE) == 0)
    }

    /// Stage C / Stage E：核验给定谓语 `ordinal` 仍对应一个 live 非墓碑字典槽位
    pub(crate) fn is_live_dict_ordinal(&self, ordinal: u32) -> Result<bool, StorageError> {
        Ok(self.live_id_by_ordinal(ordinal)?.is_some())
    }

    /// Issue `#147`: 读取给定 `ordinal` 的 live 非墓碑字典 `TermId`（保留真实非零 `generation`）
    pub(crate) fn live_id_by_ordinal(&self, ordinal: u32) -> Result<Option<TermId>, StorageError> {
        let Some((stored_id, flags, _, _)) = self.read_slot_record(ordinal)? else {
            return Ok(None);
        };
        if stored_id != 0
            && is_dict_term_id(stored_id)
            && term_id_ordinal(stored_id) == ordinal
            && (flags & FLAG_TOMBSTONE) == 0
        {
            Ok(Some(stored_id))
        } else {
            Ok(None)
        }
    }

    /// 返回当前即将分配的下一个单调 ordinal
    pub(crate) fn current_next_ordinal(&self) -> Result<u32, StorageError> {
        Ok(*lock(&self.next_ordinal)?)
    }

    /// 只读 NamedNode 前向查询
    pub fn lookup_named_node(&self, iri: &str) -> Option<TermId> {
        self.try_lookup_named_node(iri).ok().flatten()
    }

    // 删除遗留非 Result `get`：全仓消费端统一使用 `try_get` 传播错误

    /// EncodedTerm + strings → 逻辑 Term 的公共尾段（统一走 `try_to_term_for_format` 零 panic 严校）
    #[allow(dead_code)]
    fn decode_encoded(&self, enc: &EncodedTerm) -> Result<Option<Term>, StorageError> {
        self.decode_encoded_with_off(enc, 0)
    }

    fn decode_encoded_with_off(
        &self,
        enc: &EncodedTerm,
        str_off: u64,
    ) -> Result<Option<Term>, StorageError> {
        if enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4 {
            if self.is_v8_dict && str_off != 0 {
                return Err(StorageError::Corruption(format!(
                    "v8 TAG_TRIPLE_TERM 非法非零 str_off={str_off}"
                )));
            }
            return self.decode_tt(enc.payload_hash()).map(Some);
        }
        let mut storage_err: Option<StorageError> = None;
        let res = enc.try_to_term_for_format(self.inline_scalars, |h| {
            match self.resolve_string_with_off(h, str_off) {
                Ok(opt) => Ok(opt.map(|s| s.to_string())),
                Err(e) => {
                    storage_err = Some(e);
                    Err("storage error")
                }
            }
        });
        if let Some(e) = storage_err {
            return Err(e);
        }
        let term = res.map_err(|e| match e {
            rena_rdf::RdfError::DictMiss(h) => {
                StorageError::DictMiss(format!("hash {h:#x} 无原文"))
            }
            rena_rdf::RdfError::Decode(msg) | rena_rdf::RdfError::Encode(msg) => {
                StorageError::Corruption(msg)
            }
            other => StorageError::Rdf(other),
        })?;
        if self.inline_scalars && enc.tag() == TAG_LITERAL_HASH && is_canonical_inline_scalar(&term)
        {
            return Err(StorageError::Corruption(
                "v7 词典槽位包含禁止入典的可内联规范标量".into(),
            ));
        }
        Ok(Some(term))
    }

    /// 结构哈希 → 逻辑 Term（reifier 反查还原面）
    pub fn decode_by_hash(&self, hash: u128) -> Result<Term, StorageError> {
        if !self.legacy_v4 && self.lookup_tt_record(hash)?.is_some() {
            return self.decode_tt(hash);
        }
        let text = self
            .resolve_string(hash)?
            .ok_or_else(|| StorageError::DictMiss(format!("hash {hash:#x} 无原文")))?;
        if text.starts_with('N') || text.starts_with('L') || text.starts_with('T') {
            if let Some(t) = rena_rdf::encoded::parse_frame_text(&text) {
                return Ok(t);
            }
        }
        Ok(Term::NamedNode(rena_rdf::term::NamedNode::new(
            text.to_string(),
        )))
    }

    pub(crate) fn salt_copy(&self) -> TenantSalt {
        self.salt
    }

    pub fn sync_tt_rix(&self) -> Result<(), StorageError> {
        lock(&self.tt)?.sync()?;
        lock(&self.rix)?.sync()?;
        Ok(())
    }

    /// 56B 外置 triple_term 表登记（`#192` hot -> cache -> `.rtt` 冷分层无锁/分片读，写序严保无嵌套分片死锁）
    pub fn register_triple(
        &self,
        tt: &rena_rdf::triple_term::TripleTerm,
    ) -> Result<u128, StorageError> {
        let term = Term::Triple(std::sync::Arc::new(tt.clone()));
        let enc = EncodedTerm::encode_for_format(&term, &self.salt, self.inline_scalars)?;
        let hash = enc.payload_hash();
        if self.lookup_tt_record(hash)?.is_some() {
            return Ok(hash);
        }
        let (s_hash, s_kind) = self.register_tt_member(tt.s())?;
        let p_term = Term::NamedNode(tt.p.clone());
        let p_enc = EncodedTerm::encode_for_format(&p_term, &self.salt, self.inline_scalars)?;
        self.register_string_inner(p_enc.payload_hash(), &tt.p.0, true)?;
        let (o_hash, o_kind) = self.register_tt_member(tt.o())?;
        let rec = tt_store::TtRecord {
            s_hash,
            p_hash: p_enc.payload_hash(),
            o_hash,
            flags: (s_kind << 8) | (o_kind << 10),
        };
        let shard_idx = rdf12_cold::tt_shard_idx(hash);
        loop {
            let cold_epoch0 = self.tt_cold_epoch.load(Ordering::SeqCst);
            if let Some(existing) = self.lookup_tt_record(hash)? {
                if existing != rec {
                    return Err(StorageError::HashCollision);
                }
                return Ok(hash);
            }
            let mut shard = write(&self.tt_hot.shards[shard_idx])?;
            if let Some(&(existing, _, _)) = shard.map.get(&hash) {
                if existing != rec {
                    return Err(StorageError::HashCollision);
                }
                return Ok(hash);
            }
            if self.tt_cold_epoch.load(Ordering::SeqCst) != cold_epoch0 {
                drop(shard);
                continue;
            }
            let rec_end = lock(&self.tt)?.append_with_end(hash, &rec)?;
            shard.seq += 1;
            let seq = shard.seq;
            if shard.map.insert(hash, (rec, seq, rec_end)).is_none() {
                self.tt_hot.count.fetch_add(1, Ordering::Relaxed);
            }
            drop(shard);
            if let Ok(mut cache) = self.tt_cache[shard_idx].try_write() {
                if self.tt_cold_epoch.load(Ordering::SeqCst) == cold_epoch0 {
                    cache.insert(hash, rec);
                }
            }
            return Ok(hash);
        }
    }

    fn register_tt_member(&self, t: &Term) -> Result<(u128, u64), StorageError> {
        use rena_rdf::encoded::frame_text;
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        match t {
            Term::Triple(inner) => Ok((self.register_triple(inner)?, tt_store::TT_MEMBER_TRIPLE)),
            Term::NamedNode(nn) => {
                self.register_string_inner(enc.payload_hash(), &nn.0, true)?;
                Ok((enc.payload_hash(), tt_store::TT_MEMBER_NN))
            }
            Term::BlankNode(b) => {
                self.register_string_inner(enc.payload_hash(), b, true)?;
                Ok((enc.payload_hash(), tt_store::TT_MEMBER_BN))
            }
            Term::Literal(_) => {
                let fh = crate::node::str_hash_of(&frame_text(t), &self.salt);
                self.register_string_inner(fh, &frame_text(t), true)?;
                Ok((fh, tt_store::TT_MEMBER_LIT))
            }
        }
    }

    fn register_readonly_overlay_string(&self, hash: u128, text: &str) -> Result<(), StorageError> {
        if let Some(existing) = self.resolve_string(hash)? {
            if existing.as_ref() != text {
                return Err(StorageError::HashCollision);
            }
            return Ok(());
        }
        if let Some(ref overlay) = self.readonly_wal_strings {
            let mut ov = write(overlay)?;
            if let Some(existing) = ov.get(&hash) {
                if existing.as_ref() != text {
                    return Err(StorageError::HashCollision);
                }
            } else {
                ov.insert(hash, Arc::<str>::from(text));
            }
        }
        Ok(())
    }

    fn register_triple_readonly(
        &self,
        tt: &rena_rdf::triple_term::TripleTerm,
    ) -> Result<u128, StorageError> {
        let term = Term::Triple(std::sync::Arc::new(tt.clone()));
        let enc = EncodedTerm::encode_for_format(&term, &self.salt, self.inline_scalars)?;
        let hash = enc.payload_hash();
        let (s_hash, s_kind) = self.register_tt_member_readonly(tt.s())?;
        let p_term = Term::NamedNode(tt.p.clone());
        let p_enc = EncodedTerm::encode_for_format(&p_term, &self.salt, self.inline_scalars)?;
        self.register_readonly_overlay_string(p_enc.payload_hash(), &tt.p.0)?;
        let (o_hash, o_kind) = self.register_tt_member_readonly(tt.o())?;
        let rec = tt_store::TtRecord {
            s_hash,
            p_hash: p_enc.payload_hash(),
            o_hash,
            flags: (s_kind << 8) | (o_kind << 10),
        };
        let shard_idx = rdf12_cold::tt_shard_idx(hash);
        if let Some(existing) = self.lookup_tt_record(hash)? {
            if existing != rec {
                return Err(StorageError::HashCollision);
            }
            return Ok(hash);
        }
        let mut shard = write(&self.tt_hot.shards[shard_idx])?;
        if let Some(&(existing, _, _)) = shard.map.get(&hash) {
            if existing != rec {
                return Err(StorageError::HashCollision);
            }
            return Ok(hash);
        }
        shard.seq += 1;
        let seq = shard.seq;
        if shard.map.insert(hash, (rec, seq, 0)).is_none() {
            self.tt_hot.count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(hash)
    }

    fn register_tt_member_readonly(&self, t: &Term) -> Result<(u128, u64), StorageError> {
        use rena_rdf::encoded::frame_text;
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        match t {
            Term::Triple(inner) => Ok((
                self.register_triple_readonly(inner)?,
                tt_store::TT_MEMBER_TRIPLE,
            )),
            Term::NamedNode(nn) => {
                self.register_readonly_overlay_string(enc.payload_hash(), &nn.0)?;
                Ok((enc.payload_hash(), tt_store::TT_MEMBER_NN))
            }
            Term::BlankNode(b) => {
                self.register_readonly_overlay_string(enc.payload_hash(), b)?;
                Ok((enc.payload_hash(), tt_store::TT_MEMBER_BN))
            }
            Term::Literal(_) => {
                let fh = crate::node::str_hash_of(&frame_text(t), &self.salt);
                self.register_readonly_overlay_string(fh, &frame_text(t))?;
                Ok((fh, tt_store::TT_MEMBER_LIT))
            }
        }
    }

    /// 56B 表键 → 逻辑 Term（带循环检测与深度 <= 64 防护，`V6-B10`）
    pub fn decode_tt(&self, hash: u128) -> Result<Term, StorageError> {
        let mut visiting = HashSet::new();
        self.decode_tt_inner(hash, &mut visiting, 0)
    }

    fn decode_tt_inner(
        &self,
        hash: u128,
        visiting: &mut HashSet<u128>,
        depth: usize,
    ) -> Result<Term, StorageError> {
        if depth > 64 {
            return Err(StorageError::Corruption(
                "triple_term 嵌套深度超过上限 64".into(),
            ));
        }
        if !visiting.insert(hash) {
            return Err(StorageError::Corruption(format!(
                "triple_term 检测到循环引用：hash {hash:#x}"
            )));
        }
        let res = (|| -> Result<Term, StorageError> {
            let rec = self
                .lookup_tt_record(hash)?
                .ok_or_else(|| StorageError::DictMiss(format!("tt 记录缺失：hash {hash:#x}")))?;
            if !tt_store::TtRecord::is_valid_flags(rec.flags) {
                return Err(StorageError::Corruption(format!(
                    "tt flags 位非法：{:#x}",
                    rec.flags
                )));
            }
            let mut decode_member = |h: u128, kind: u64| -> Result<Term, StorageError> {
                match kind {
                    tt_store::TT_MEMBER_TRIPLE => self.decode_tt_inner(h, visiting, depth + 1),
                    _ => {
                        let text = self.resolve_string(h)?.ok_or_else(|| {
                            StorageError::DictMiss(format!("tt 成员原文缺失：hash {h:#x}"))
                        })?;
                        match kind {
                            tt_store::TT_MEMBER_NN => Ok(Term::NamedNode(
                                rena_rdf::term::NamedNode::new(text.to_string()),
                            )),
                            tt_store::TT_MEMBER_BN => Ok(Term::BlankNode(text.to_string())),
                            tt_store::TT_MEMBER_LIT => parse_frame_text(&text).ok_or_else(|| {
                                StorageError::Corruption(format!("tt 成员帧非法：hash {h:#x}"))
                            }),
                            _ => Err(StorageError::Corruption(format!(
                                "tt 成员类别位非法：{kind}"
                            ))),
                        }
                    }
                }
            };
            let s = decode_member(rec.s_hash, rec.s_kind())?;
            let p_text = self.resolve_string(rec.p_hash)?.ok_or_else(|| {
                StorageError::DictMiss(format!("tt 谓语原文缺失：hash {:#x}", rec.p_hash))
            })?;
            let o = decode_member(rec.o_hash, rec.o_kind())?;
            let term = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                s,
                rena_rdf::term::NamedNode::new(p_text.to_string()),
                o,
            )));
            let recomputed =
                EncodedTerm::encode_for_format(&term, &self.salt, self.inline_scalars)?;
            if recomputed.payload_hash() != hash {
                return Err(StorageError::Corruption(format!(
                    "tt 内容哈希自洽校验失败：expected {hash:#x}, actual {:#x}",
                    recomputed.payload_hash()
                )));
            }
            Ok(term)
        })();
        visiting.remove(&hash);
        res
    }

    pub fn rix_attach(&self, tt_hash: u128, reifier_hash: u128) -> Result<(), StorageError> {
        {
            let mut map = write(&self.reifier_ix)?;
            let v = map.entry(tt_hash).or_default();
            if v.contains(&reifier_hash) {
                return Ok(());
            }
            v.push(reifier_hash);
        }
        lock(&self.rix)?.append(reifier_hash, tt_hash)?;
        Ok(())
    }

    pub fn rix_detach(&self, tt_hash: u128, reifier_hash: u128) -> Result<(), StorageError> {
        let snapshot: Vec<(u128, u128)> = {
            let mut map = write(&self.reifier_ix)?;
            if let Some(v) = map.get_mut(&tt_hash) {
                v.retain(|r| *r != reifier_hash);
                if v.is_empty() {
                    map.remove(&tt_hash);
                }
            }
            map.iter()
                .flat_map(|(t, rs)| rs.iter().map(move |r| (*r, *t)))
                .collect()
        };
        lock(&self.rix)?.rewrite(&snapshot)?;
        Ok(())
    }

    pub fn rix_reifiers_of(&self, tt_hash: u128) -> Result<Vec<u128>, StorageError> {
        Ok(read(&self.reifier_ix)?
            .get(&tt_hash)
            .cloned()
            .unwrap_or_default())
    }

    /// 反向解码：内联保序标量（`v7` `0xA..=0xE`）直接无损还原；其余槽位直读 EncodedTerm → 还原逻辑 Term；tombstone/越界/陈旧 id → Ok(None)
    pub fn decode_to_term(&self, id: TermId) -> Result<Option<Term>, StorageError> {
        if is_inline_term_id(id) {
            if !self.inline_scalars {
                return Ok(None);
            }
            return decode_inline_term_id(id)
                .map(Some)
                .map_err(|e| StorageError::Corruption(format!("非法内联 TermId {id:#018x}：{e}")));
        }
        let ordinal = term_id_ordinal(id);
        if ordinal == 0 || !is_dict_term_id(id) {
            return Ok(None);
        }
        {
            let memo = read(self.decode_memo.shard_for_id(id))?;
            if let Some(hit) = memo.get_id(id) {
                return Ok(Some((**hit).clone()));
            }
        }
        let Some((stored_id, flags, enc, str_off)) = self.read_slot_record(ordinal)? else {
            return Ok(None);
        };
        if stored_id != id || flags & FLAG_TOMBSTONE != 0 {
            return Ok(None);
        }
        let term = self.decode_encoded_with_off(&enc, str_off)?;
        if let Some(t) = &term {
            self.memoize_id(id, t);
        }
        Ok(term)
    }

    /// 按 ordinal 直读槽位解码
    pub(crate) fn decode_slot_by_ordinal(
        &self,
        ordinal: u32,
    ) -> Result<Option<Term>, StorageError> {
        if ordinal == 0 {
            return Ok(None);
        }
        {
            let memo = read(self.decode_memo.shard_for_ordinal(ordinal))?;
            if let Some(hit) = memo.get_ordinal(ordinal) {
                return Ok(Some((**hit).clone()));
            }
        }
        let Some((stored_id, flags, enc, str_off)) = self.read_slot_record(ordinal)? else {
            return Ok(None);
        };
        if stored_id == 0 || flags & FLAG_TOMBSTONE != 0 {
            return Ok(None);
        }
        let term = self.decode_encoded_with_off(&enc, str_off)?;
        if let Some(t) = &term {
            self.memoize_ordinal(ordinal, t);
        }
        Ok(term)
    }

    fn memoize_id(&self, id: TermId, term: &Term) {
        if let Ok(mut memo) = self.decode_memo.shard_for_id(id).try_write() {
            memo.insert_id(id, term);
        }
    }

    fn memoize_ordinal(&self, ordinal: u32, term: &Term) {
        if let Ok(mut memo) = self.decode_memo.shard_for_ordinal(ordinal).try_write() {
            memo.insert_ordinal(ordinal, term);
        }
    }

    fn clear_decode_memo(&self) -> Result<(), StorageError> {
        for shard in self.decode_memo.shards() {
            write(&shard.0)?.clear();
        }
        Ok(())
    }

    /// `#148`（H3 + M2）：带 64 分片整页 CLOCK 与 `page_epoch` 防 ABA 的槽位页读。
    /// - 命中：共享读锁 + `AtomicBool` 引用位零写锁争用；
    /// - 未命中：采样 `page_epoch` → 锁外 `PageStore::read_page(pid)`（含页号与 CRC32 校验）→
    ///   写锁回填前复核 `page_epoch` 未变，彻底杜绝 `flush()` 清缓存后的旧页回填！
    fn read_page_cached(&self, pid: u64) -> Result<Arc<[u8; PAGE_SIZE]>, StorageError> {
        let pshard = &self.page_cache[page_shard(pid)].0;
        if let Some(hit) = read(pshard)?.get(&pid) {
            return Ok(hit);
        }
        let epoch_before = self.page_epoch.load(Ordering::Acquire);
        let page = Arc::new(self.pages.read_page(pid)?);
        self.page_cache_misses.fetch_add(1, Ordering::Relaxed);
        // 供 H3 同步屏障测试精确暂停在“锁外读完旧页、尚未回填 page_cache”窗口
        if let Some(hook) = read(&self.page_read_hook)?.clone() {
            hook(pid);
        }
        if let Ok(mut cache) = pshard.try_write() {
            if self.page_epoch.load(Ordering::Acquire) == epoch_before {
                cache.insert(pid, Arc::clone(&page));
            }
        }
        Ok(page)
    }

    /// WAL DictEntry 回放登记（崩溃恢复 + 只读 v4/v5 迁移路径）：
    /// - H2：即使 `forward` 命中且 `existing == id`（幂等重复回放），仍核对权威原文一致性，
    ///   同 hash 异原文 100% 返 `Corruption`；
    /// - C2：只读模式下 `str_index` 缺项时写入非驱逐 `readonly_wal_strings` 覆盖层，零 `DictMiss`。
    pub fn replay_dict_entry(
        &self,
        id: TermId,
        encoded: &[u8; 40],
        text: Option<&str>,
    ) -> Result<(), StorageError> {
        let enc = EncodedTerm::from_bytes(encoded);
        self.validate_dict_entry(id, &enc, text)?;
        let already_registered = if let Some(existing) = self.try_get(&enc)? {
            if existing != id {
                return Err(StorageError::Corruption(format!(
                    "DictEntry 回放 id 矛盾：已登记 {existing}，回放 {id}"
                )));
            }
            true
        } else {
            false
        };

        if already_registered {
            if let Some(hash) = enc.str_key() {
                if enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4 {
                    if let Some(frame) = text {
                        let parsed = parse_frame_text(frame).ok_or_else(|| {
                            StorageError::Corruption("DictEntry 回放：triple term 帧非法".into())
                        })?;
                        if !matches!(parsed, Term::Triple(_)) {
                            return Err(StorageError::Corruption(
                                "DictEntry 回放：非 triple 帧".into(),
                            ));
                        }
                        let existing_tt = self.decode_tt(hash)?;
                        if existing_tt != parsed {
                            return Err(StorageError::Corruption(format!(
                                "DictEntry 幂等回放 TripleTerm 撞库：hash {hash:#x}"
                            )));
                        }
                    }
                } else if let Some(text) = text {
                    if let Some(existing) = self.resolve_string(hash)? {
                        if existing.as_ref() != text {
                            return Err(StorageError::Corruption(format!(
                                "DictEntry 幂等回放撞库：hash {hash:#x} 对应两份不同原文"
                            )));
                        }
                    }
                }
            }
            return Ok(());
        }

        if enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4 {
            if let Some(frame) = text {
                if let Some(Term::Triple(tt)) = parse_frame_text(frame) {
                    let check_enc = EncodedTerm::encode_for_format(
                        &Term::Triple(Arc::clone(&tt)),
                        &self.salt,
                        self.inline_scalars,
                    )?;
                    if check_enc.payload_hash() != enc.payload_hash() {
                        return Err(StorageError::Corruption(
                            "DictEntry 回放：triple term 帧哈希与编码槽不匹配".into(),
                        ));
                    }
                    if !self.readonly {
                        self.register_triple(&tt)?;
                    } else {
                        self.register_triple_readonly(&tt)?;
                    }
                } else {
                    return Err(StorageError::Corruption(
                        "DictEntry 回放：triple term 帧非法".into(),
                    ));
                }
            } else if self.inline_scalars && self.lookup_tt_record(enc.payload_hash())?.is_none() {
                return Err(StorageError::Corruption(
                    "v7 DictEntry TripleTerm 缺少结构帧".into(),
                ));
            }
        }

        let mut replay_str_off = 0u64;
        if let Some(hash) = enc.str_key() {
            if enc.tag() != TAG_TRIPLE_TERM || self.legacy_v4 {
                let text = text.ok_or_else(|| {
                    StorageError::Corruption("DictEntry 缺原文（hash 变体）".into())
                })?;
                if let Some(existing) = self.resolve_string(hash)? {
                    if existing.as_ref() != text {
                        return Err(StorageError::Corruption(format!(
                            "DictEntry 回放撞库：hash {hash:#x} 对应两份不同原文"
                        )));
                    }
                    if self.is_v8_dict && !self.readonly {
                        if let Some(loc) = self.try_str_index_get(hash)? {
                            replay_str_off = loc.offset;
                        }
                    }
                } else if self.readonly {
                    if let Some(ref overlay) = self.readonly_wal_strings {
                        let mut ov = write(overlay)?;
                        if let Some(existing) = ov.get(&hash) {
                            if existing.as_ref() != text {
                                return Err(StorageError::Corruption(format!(
                                    "DictEntry 只读回放撞库：hash {hash:#x} 对应两份不同原文"
                                )));
                            }
                        } else {
                            ov.insert(hash, Arc::<str>::from(text));
                        }
                    }
                } else {
                    replay_str_off = self.register_string(hash, text).map_err(|e| match e {
                        StorageError::HashCollision => StorageError::Corruption(format!(
                            "DictEntry 回放撞库：hash {hash:#x} 对应两份不同原文"
                        )),
                        other => other,
                    })?;
                }
            }
        }

        let ordinal = term_id_ordinal(id);
        let shard = enc_shard(&enc);
        {
            let mut fshard = write(&self.forward_hot[shard])?;
            if let Some(&(Some(existing), _)) = fshard.map.get(&enc) {
                if existing != id {
                    return Err(StorageError::Corruption(format!(
                        "DictEntry 回放 id 矛盾：已登记 {existing}，回放 {id}"
                    )));
                }
                return Ok(());
            }
            {
                let mut next = lock(&self.next_ordinal)?;
                *next = (*next).max(ordinal.saturating_add(1)).max(1);
            }
            fshard.seq += 1;
            let hot_seq = fshard.seq;
            if fshard
                .map
                .insert(enc.clone(), (Some(id), hot_seq))
                .is_none()
            {
                self.forward_hot_count.fetch_add(1, Ordering::Relaxed);
            }
            self.record_dirty_slot(ordinal, id, 0, enc, hot_seq, replay_str_off)?;
        }
        self.clear_decode_memo()?;
        Ok(())
    }

    /// 删除：严格沿 `forward_hot[shard] -> generation -> dirty_slots -> 叶锁` 序在释锁前就地剔除热缓存与 decode_memo
    pub fn remove_term(&self, t: &Term) -> Result<bool, StorageError> {
        if self.inline_scalars && encode_inline_term_id(t).is_some() {
            return Ok(false);
        }
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)?;
        let shard = enc_shard(&enc);
        let enc_bytes = enc.to_bytes();
        loop {
            let cache_epoch0 = self.forward_cache_epoch.load(Ordering::SeqCst);
            let cold_epoch0 = self.cold_dict_epoch.load(Ordering::SeqCst);
            if self.probe_forward_step1_to_3(&enc, cache_epoch0)?.is_none() {
                return Ok(false);
            }
            let mut fshard = write(&self.forward_hot[shard])?;
            let id = match fshard.map.get(&enc).copied() {
                Some((None, _)) => return Ok(false),
                Some((Some(id), _)) => id,
                None => {
                    if self.cold_dict_epoch.load(Ordering::SeqCst) != cold_epoch0 {
                        drop(fshard);
                        continue;
                    }
                    let state = Arc::clone(&*read(&self.cold_dict)?);
                    match state.lookup_forward(&enc_bytes)? {
                        Some(Some(cid)) => cid,
                        Some(None) | None => return Ok(false),
                    }
                }
            };
            fshard.seq += 1;
            let hot_seq = fshard.seq;
            if fshard.map.insert(enc.clone(), (None, hot_seq)).is_none() {
                self.forward_hot_count.fetch_add(1, Ordering::Relaxed);
            }
            self.forward_cache_epoch.fetch_add(1, Ordering::SeqCst);
            *lock(&self.generation)? += 1;
            self.record_dirty_slot(term_id_ordinal(id), id, FLAG_TOMBSTONE, enc, hot_seq, 0)?;
            write(&self.forward_cache[shard])?.remove(&enc_bytes);
            self.clear_decode_memo()?;
            return Ok(true);
        }
    }

    pub fn flush(&self) -> Result<(), StorageError> {
        let retired_dirty = {
            let guard = lock(&self.dict_freeze_lock)?;
            let (_, _, retired) = dict_cold::freeze::flush_nodes_core(self, &guard)?;
            retired
        };
        drop(retired_dirty);
        Ok(())
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn maybe_dict_freeze(&self) -> Result<(), StorageError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            dict_cold::freeze::maybe_dict_freeze_impl(self)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(())
        }
    }

    /// 仅刷字符串仓用户态缓冲并推进 `readable_len`
    pub(crate) fn flush_str_store_buf(&self) -> Result<(), StorageError> {
        lock(&self.strs)?.flush_buf()
    }

    pub(crate) fn str_durable_len(&self) -> Result<u64, StorageError> {
        Ok(lock(&self.strs)?.durable_len())
    }

    /// Stage C 全引用验证通过后提交 `tt.dat` 与 `rix.dat` 的延迟尾截断（`V6-B10`）
    #[allow(dead_code)]
    pub(crate) fn commit_pending_tt_rix_tail_truncate(&self) -> Result<(), StorageError> {
        lock(&self.tt)?.commit_pending_tail_truncate()?;
        lock(&self.rix)?.commit_pending_tail_truncate()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn take_initial_rix_v7(&self) -> Result<Vec<tt_store::RixOpV7>, StorageError> {
        Ok(std::mem::take(&mut *lock(&self.initial_rix_v7)?))
    }

    #[allow(dead_code)]
    pub(crate) fn rix_append_v7(&self, op: tt_store::RixOpV7) -> Result<(), StorageError> {
        lock(&self.rix)?.append_v7(op)
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn maybe_tt_freeze(&self) -> Result<(), StorageError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            rdf12_cold::lifecycle::maybe_freeze_tt_hot(self)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(())
        }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn rix_path(&self) -> Result<PathBuf, StorageError> {
        Ok(lock(&self.rix)?.path().to_path_buf())
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn rix_sync_and_durable_len(&self) -> Result<u64, StorageError> {
        lock(&self.rix)?.sync_and_durable_len()
    }

    pub(crate) fn rix_compact_v7_iter<I>(&self, entries: I) -> Result<(u64, u64), StorageError>
    where
        I: Iterator<Item = Result<(u128, u64, u64), StorageError>>,
    {
        lock(&self.rix)?.compact_v7_shadow_iter(entries)
    }

    #[cfg_attr(not(feature = "raft"), allow(dead_code))]
    pub(crate) fn sync_str_store(&self) -> Result<(), StorageError> {
        lock(&self.strs)?.sync()
    }

    /// 诚实内存统计快照（M2 + `#191`）：严格分列热驻留、有界缓存与 `.rdi` 冷基线指标
    pub fn debug_memory_stats(&self) -> Result<NodeMemoryStats, StorageError> {
        let mut stats = NodeMemoryStats::default();
        for shard in self.strings_cache.iter() {
            let (e, b, c) = read(&shard.0)?.resources();
            stats.strings_cache_entries += e;
            stats.strings_cache_bytes += b;
            stats.strings_cache_cap_bytes += c;
        }
        for shard in self.page_cache.iter() {
            let (e, b, c) = read(&shard.0)?.resources();
            stats.page_cache_entries += e;
            stats.page_cache_bytes += b;
            stats.page_cache_cap_bytes += c;
        }
        for shard in self.decode_memo.shards() {
            let (e, b, _ec, bc) = read(&shard.0)?.resources();
            stats.decode_memo_entries += e;
            stats.decode_memo_bytes += b;
            stats.decode_memo_cap_bytes += bc;
        }
        for shard in self.forward_cache.iter() {
            let (e, b, c) = read(shard)?.resources();
            stats.forward_cache_entries += e;
            stats.forward_cache_bytes += b;
            stats.forward_cache_cap_bytes += c;
        }
        for shard in self.str_index_cache.iter() {
            let (e, b, c) = read(shard)?.resources();
            stats.str_index_cache_entries += e;
            stats.str_index_cache_bytes += b;
            stats.str_index_cache_cap_bytes += c;
        }
        for shard in self.str_index_hot.iter() {
            stats.str_index_hot_entries += read(shard)?.map.len();
        }
        for shard in self.forward_hot.iter() {
            stats.forward_hot_entries += read(shard)?.map.len();
        }
        let cold_state = Arc::clone(&*read(&self.cold_dict)?);
        stats.cold_dict_mounted = cold_state.has_mounted_runs();
        stats.cold_dict_run_count = cold_state.run_count();
        stats.cold_dict_file_bytes = cold_state.unique_file_bytes();
        stats.cold_dict_fwd_entries = cold_state.total_fwd_entries();
        stats.cold_dict_str_entries = cold_state.total_str_entries();
        stats.cold_dict_bloom_rejects = self
            .dict_cold_counters
            .bloom_rejects
            .load(Ordering::Relaxed);
        stats.cold_dict_block_reads = self.dict_cold_counters.block_reads.load(Ordering::Relaxed);
        stats.cold_dict_freezes = self.dict_cold_counters.freezes.load(Ordering::Relaxed);
        stats.cold_dict_compactions = self.dict_cold_counters.compactions.load(Ordering::Relaxed);
        stats.tt_hot_entries = self.tt_hot.count.load(Ordering::Relaxed);
        for c in &self.tt_cache {
            let (e, b, cap) = read(c)?.resources();
            stats.tt_cache_entries += e;
            stats.tt_cache_bytes += b;
            stats.tt_cache_cap_bytes += cap;
        }
        let tt_cold = Arc::clone(&*read(&self.tt_cold)?);
        stats.tt_cold_mounted = tt_cold.has_mounted_runs();
        stats.tt_cold_run_count = tt_cold.run_count();
        stats.tt_cold_entries = tt_cold.total_entries();
        stats.tt_cold_file_bytes = tt_cold.unique_file_bytes();

        stats.str_index_entries = stats
            .str_index_hot_entries
            .saturating_add(stats.cold_dict_str_entries);
        stats.forward_entries = stats
            .forward_hot_entries
            .saturating_add(stats.cold_dict_fwd_entries);
        // 诚实估算仍在堆内存中的热索引常驻占用（冷基线占 0 B 索引堆）
        stats.estimated_authoritative_index_bytes = stats
            .str_index_hot_entries
            .saturating_mul(40)
            .saturating_add(stats.forward_hot_entries.saturating_mul(64));
        if let Some(ref ov) = self.readonly_wal_strings {
            stats.readonly_wal_overlay_entries = read(ov)?.len();
        }
        stats.page_cache_misses = self.page_cache_misses.load(Ordering::Relaxed);
        stats.str_cold_reads = self.str_cold_reads.load(Ordering::Relaxed);
        Ok(stats)
    }

    /// Cache-only facts: entries, owned Term/String capacity bytes, entry cap, payload cap.
    #[doc(hidden)]
    pub fn debug_decode_memo_resources(
        &self,
    ) -> Result<(usize, usize, usize, usize), StorageError> {
        let mut entries = 0usize;
        let mut bytes = 0usize;
        let mut entry_cap = 0usize;
        let mut byte_cap = 0usize;
        for shard in self.decode_memo.shards() {
            let (e, b, ec, bc) = read(&shard.0)?.resources();
            entries += e;
            bytes += b;
            entry_cap += ec;
            byte_cap += bc;
        }
        Ok((entries, bytes, entry_cap, byte_cap))
    }

    /// 测试钩子：清空全部易失缓存（`strings_cache` + `page_cache` + `forward_cache` + `str_index_cache` + `decode_memo`）
    #[doc(hidden)]
    pub fn debug_clear_caches(&self) -> Result<(), StorageError> {
        self.forward_cache_epoch.fetch_add(1, Ordering::SeqCst);
        self.str_index_cache_epoch.fetch_add(1, Ordering::SeqCst);
        for shard in self.strings_cache.iter() {
            write(&shard.0)?.clear();
        }
        for shard in self.page_cache.iter() {
            write(&shard.0)?.clear();
        }
        for shard in self.forward_cache.iter() {
            write(shard)?.clear();
        }
        for shard in self.str_index_cache.iter() {
            write(shard)?.clear();
        }
        for c in &self.tt_cache {
            write(c)?.clear();
        }
        self.clear_decode_memo()?;
        Ok(())
    }

    /// 测试钩子：仅清空 `decode_memo`（用于绕开 decode_memo 实测 `page_cache` 与 ABA 屏障）
    #[doc(hidden)]
    pub fn debug_clear_decode_memo(&self) -> Result<(), StorageError> {
        self.clear_decode_memo()
    }

    /// 测试钩子：注入下一次 `str_store.sync()` 失败（C1）
    #[doc(hidden)]
    pub fn debug_inject_str_sync_fail(&self) -> Result<(), StorageError> {
        lock(&self.strs)?.inject_fail_next_sync();
        Ok(())
    }

    /// 测试钩子：注入下一次 `str_store.append()` 不确定写失败触发毒化（H1）
    #[doc(hidden)]
    pub fn debug_inject_str_write_fail(&self) -> Result<(), StorageError> {
        lock(&self.strs)?.inject_fail_next_write();
        Ok(())
    }

    /// 测试钩子：注入下一次 `flush()` 写槽位页前失败（C1）
    #[doc(hidden)]
    pub fn debug_inject_page_write_fail(&self) {
        self.fail_next_page_write.store(true, Ordering::SeqCst);
    }

    /// 测试钩子：注册锁外读页完成、回填 `page_cache` 前触发的同步屏障（H3）
    #[doc(hidden)]
    pub fn debug_set_page_read_hook(&self, hook: Option<PageReadHook>) -> Result<(), StorageError> {
        *write(&self.page_read_hook)? = hook;
        Ok(())
    }

    /// 测试钩子：取 term 编码的 StrHash（碰撞注入测试用）
    #[doc(hidden)]
    pub fn debug_hash_of(&self, t: &Term) -> Option<u128> {
        Some(
            EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)
                .ok()?
                .payload_hash(),
        )
    }

    /// 测试钩子：走同一碰撞二次校验路径注入字符串（ADR-A3 验证用）
    #[doc(hidden)]
    pub fn debug_inject_string(&self, hash: u128, text: &str) -> Result<(), StorageError> {
        self.register_string(hash, text).map(|_| ())
    }

    #[doc(hidden)]
    pub fn debug_maybe_dict_freeze(&self) -> Result<(), StorageError> {
        self.maybe_dict_freeze()
    }

    #[doc(hidden)]
    pub fn debug_resolve_string_no_flush(
        &self,
        hash: u128,
    ) -> Result<Option<String>, StorageError> {
        Ok(self.resolve_string_no_flush(hash)?.map(|s| s.to_string()))
    }

    #[doc(hidden)]
    pub fn debug_snapshot_prefixes(&self) -> Result<Vec<String>, StorageError> {
        self.snapshot_prefixes()
    }
}

pub(crate) mod batch_decode;

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::encoded::tenant_salt;
    use rena_rdf::inline_term::{XSD_DOUBLE, XSD_INTEGER};
    use rena_rdf::term::{Literal, NamedNode};
    use rena_rdf::triple_term::TripleTerm;

    fn lit_simple(s: &str) -> Term {
        Term::Literal(Literal {
            lexical: s.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        })
    }

    fn lit_dt(s: &str, dt: &str) -> Term {
        Term::Literal(Literal {
            lexical: s.to_string(),
            datatype: Some(NamedNode::new(dt)),
            lang: None,
            dir: None,
        })
    }

    #[test]
    fn v7_node_store_inlines_scalars_and_allows_nul_via_hash() {
        let dir = tempfile::tempdir().unwrap();
        let ns = NodeStore::open_v7(dir.path(), tenant_salt(1)).unwrap();
        assert!(ns.inline_scalars());

        // 1. Canonical inline scalar bypasses dictionary
        let int42 = lit_dt("42", XSD_INTEGER);
        let (id42, _, was_new) = ns.encode_term_with_flag(&int42).unwrap();
        assert!(!was_new);
        assert!(is_inline_term_id(id42));
        assert_eq!(ns.try_lookup(&int42).unwrap(), Some(id42));
        assert_eq!(ns.decode_to_term(id42).unwrap(), Some(int42.clone()));
        assert_eq!(ns.debug_memory_stats().unwrap().forward_entries, 0);

        // Non-canonical scalar still enters v7 dictionary
        let non_canon = lit_dt("042", XSD_INTEGER);
        let (id042, _, was_new_nc) = ns.encode_term_with_flag(&non_canon).unwrap();
        assert!(was_new_nc);
        assert!(is_dict_term_id(id042));
        assert_ne!(id042, id42);

        // 2. NUL literals ("a", "a\0", "a\0b") are distinct & lossless in v7
        let a = lit_simple("a");
        let a_nul = lit_simple("a\u{0000}");
        let a_nul_b = lit_simple("a\u{0000}b");
        let (ia, _, _) = ns.encode_term_with_flag(&a).unwrap();
        let (ian, enc_an, _) = ns.encode_term_with_flag(&a_nul).unwrap();
        let (ianb, enc_anb, _) = ns.encode_term_with_flag(&a_nul_b).unwrap();
        assert_eq!(enc_an.tag(), TAG_LITERAL_HASH);
        assert_eq!(enc_anb.tag(), TAG_LITERAL_HASH);
        assert_ne!(ia, ian);
        assert_ne!(ian, ianb);
        assert_eq!(ns.decode_to_term(ia).unwrap(), Some(a));
        assert_eq!(ns.decode_to_term(ian).unwrap(), Some(a_nul));
        assert_eq!(ns.decode_to_term(ianb).unwrap(), Some(a_nul_b));

        // 3. resolve_string_no_flush sees unflushed BufWriter slice immediately
        let hash_anb = enc_anb.payload_hash();
        assert!(ns.resolve_string_no_flush(hash_anb).unwrap().is_some());
    }

    #[test]
    fn validate_dict_entry_rejects_inline_id_ord0_bad_tag_and_v7_canonical_scalar() {
        let dir = tempfile::tempdir().unwrap();
        let ns = NodeStore::open_v7(dir.path(), tenant_salt(2)).unwrap();
        let nn = Term::NamedNode(NamedNode::new("urn:x"));
        let enc_nn = EncodedTerm::encode_for_format(&nn, &tenant_salt(2), true).unwrap();

        // Inline tag in dict slot -> Corruption
        let inline_id = encode_inline_term_id(&lit_dt("1.5E0", XSD_DOUBLE)).unwrap();
        assert!(matches!(
            ns.validate_dict_entry(inline_id, &enc_nn, Some("urn:x")),
            Err(StorageError::Corruption(_))
        ));
        // ordinal == 0 -> Corruption
        let ord0 = rena_rdf::dict::make_term_id(0, 1, 0);
        assert!(matches!(
            ns.validate_dict_entry(ord0, &enc_nn, Some("urn:x")),
            Err(StorageError::Corruption(_))
        ));
        // tag >= 5 -> Corruption
        let bad_tag_id = rena_rdf::dict::make_term_id(5, 0, 1);
        assert!(matches!(
            ns.validate_dict_entry(bad_tag_id, &enc_nn, Some("urn:x")),
            Err(StorageError::Corruption(_))
        ));
        // canonical scalar via TAG_LITERAL_HASH in v7 -> Corruption
        let int42 = lit_dt("42", XSD_INTEGER);
        let enc42 = EncodedTerm::encode_for_format(&int42, &tenant_salt(2), true).unwrap();
        let dict_lit_id = make_dict_term_id(TAG_LITERAL_HASH, 0, 7).unwrap();
        let frame42 = rena_rdf::encoded::frame_text(&int42);
        assert!(matches!(
            ns.validate_dict_entry(dict_lit_id, &enc42, Some(&frame42)),
            Err(StorageError::Corruption(_))
        ));
        // Invalid NUL inside TAG_LITERAL_INLINE payload -> Corruption
        let mut bad_inline = [0u8; 40];
        bad_inline[0] = TAG_LITERAL_INLINE;
        bad_inline[8] = b'a';
        bad_inline[9] = 0;
        bad_inline[10] = b'b';
        let dict_inline_id = make_dict_term_id(TAG_LITERAL_INLINE, 0, 8).unwrap();
        assert!(matches!(
            ns.replay_dict_entry(dict_inline_id, &bad_inline, None),
            Err(StorageError::Corruption(_))
        ));
    }

    #[test]
    fn decode_tt_rejects_cycle_and_depth_over_64() {
        let dir = tempfile::tempdir().unwrap();
        let ns = NodeStore::open_v7(dir.path(), tenant_salt(3)).unwrap();
        let cycle_h = 0xDEAD_BEEF_u128;
        let p_h = str_hash_of("urn:p", &tenant_salt(3));
        ns.register_string(p_h, "urn:p").unwrap();
        let shard_idx = rdf12_cold::tt_shard_idx(cycle_h);
        {
            let mut shard = write(&ns.tt_hot.shards[shard_idx]).unwrap();
            shard.seq += 1;
            let seq = shard.seq;
            shard.map.insert(
                cycle_h,
                (
                    tt_store::TtRecord {
                        s_hash: cycle_h,
                        p_hash: p_h,
                        o_hash: cycle_h,
                        flags: (TT_MEMBER_TRIPLE << 8) | (TT_MEMBER_TRIPLE << 10),
                    },
                    seq,
                    0,
                ),
            );
            ns.tt_hot.count.fetch_add(1, Ordering::Relaxed);
        }
        let err = ns.decode_tt(cycle_h).unwrap_err();
        assert!(matches!(err, StorageError::Corruption(_)), "err={err:?}");

        // Depth > 64 nested chain -> Corruption (no stack overflow)
        let leaf_h = str_hash_of("urn:leaf", &tenant_salt(3));
        ns.register_string(leaf_h, "urn:leaf").unwrap();
        let mut prev_h = leaf_h;
        let mut prev_kind = TT_MEMBER_NN;
        for lvl in 1u128..=66 {
            let cur_h = 0x1000_0000_u128 + lvl;
            let s_idx = rdf12_cold::tt_shard_idx(cur_h);
            let mut shard = write(&ns.tt_hot.shards[s_idx]).unwrap();
            shard.seq += 1;
            let seq = shard.seq;
            shard.map.insert(
                cur_h,
                (
                    tt_store::TtRecord {
                        s_hash: prev_h,
                        p_hash: p_h,
                        o_hash: leaf_h,
                        flags: (prev_kind << 8) | (TT_MEMBER_NN << 10),
                    },
                    seq,
                    0,
                ),
            );
            ns.tt_hot.count.fetch_add(1, Ordering::Relaxed);
            prev_h = cur_h;
            prev_kind = TT_MEMBER_TRIPLE;
        }
        let depth_err = ns.decode_tt(prev_h).unwrap_err();
        assert!(
            matches!(depth_err, StorageError::Corruption(_)),
            "err={depth_err:?}"
        );

        // Valid 1-level triple roundtrip
        let t = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new("urn:s")),
            NamedNode::new("urn:p"),
            lit_simple("a\u{0000}b"),
        )));
        let id = ns.encode_term(&t).unwrap();
        assert_eq!(ns.try_lookup(&t).unwrap(), Some(id));
        assert_eq!(ns.decode_to_term(id).unwrap(), Some(t.clone()));
        let enc_t = EncodedTerm::encode_for_format(&t, &tenant_salt(3), true).unwrap();
        assert!(ns.verify_dict_slot_matches(id, &enc_t).unwrap());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn v8_open_without_rdi_preserves_tt_member_pin_across_remove_and_freeze() {
        let dir = tempfile::tempdir().unwrap();
        let salt = tenant_salt(194);
        let member_iri = "http://tt-pin.example.org/member/node_with_long_name_for_str_store";
        let pred_iri = "http://tt-pin.example.org/predicate/link_long_name";
        let obj_iri = "http://tt-pin.example.org/object/target_long_name";
        let m_nn = NamedNode::new(member_iri);
        let p_nn = NamedNode::new(pred_iri);
        let o_nn = NamedNode::new(obj_iri);
        let tt_term = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(m_nn.clone()),
            p_nn.clone(),
            Term::NamedNode(o_nn.clone()),
        )));
        let no_cache = NodeCacheOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
        };
        let cold_freeze_opts = DictColdOptions {
            cold_tier_enabled: true,
            forward_cache_max_bytes: 0,
            str_index_cache_max_bytes: 0,
            dict_freeze_threshold: 1,
            ..DictColdOptions::default()
        };

        let tt_id = {
            let ns = NodeStore::open_v8_with_cold_dict(
                dir.path(),
                salt,
                false,
                false,
                no_cache,
                cold_freeze_opts,
                open_v8::V8NodeOpenSpec::default(),
            )
            .unwrap();
            let id = ns.encode_term(&tt_term).unwrap();
            ns.flush().unwrap();
            id
        };

        // Reopen with zero .rdi checkpoints while nodes.dat has >= 2 pages:
        // triggers scan_v8_slot_maxima AFTER tt_member_hashes pins member_iri.
        let ns2 = NodeStore::open_v8_with_cold_dict(
            dir.path(),
            salt,
            false,
            true,
            no_cache,
            cold_freeze_opts,
            open_v8::V8NodeOpenSpec::default(),
        )
        .unwrap();
        // Tombstone standalone member node and run minor_freeze (FLAG_V8_OMIT_STR_INDEX):
        // must keep member hash pinned in str_index_hot / STR_DATA so decode_tt succeeds!
        ns2.remove_term(&Term::NamedNode(m_nn)).unwrap();
        ns2.debug_maybe_dict_freeze().unwrap();
        assert_eq!(ns2.decode_to_term(tt_id).unwrap(), Some(tt_term));
    }
}
