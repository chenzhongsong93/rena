//! `#191` `NodeStore` 词典索引（`forward` / `str_index`）冷热退盘 SST 模块
//!
//! 保持 `SUPER_FMT_VERSION = 7`、`SNAPSHOT_FILES = 15` 与 `RNBK v2` 及 `Cargo.lock` 零改动；
//! 通过伴生 `RDIC v1` 不可变分段 + 文件内无堆 64B Blocked Bloom Filter + 64 分片有界 CLOCK 缓存 +
//! 5 阶段无锁 I/O 冻结压缩与双摘要零堆冷重开，解除 `forward` / `str_index` 线性堆内存膨胀。

#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

pub mod bloom;
pub mod builder;
mod builder_io;
#[doc(hidden)]
pub mod builder_v2;
pub mod cache;
mod cursor;
pub mod dirty_spill;
pub mod format;
#[doc(hidden)]
pub mod format_v2;
pub mod freeze;
#[cfg(not(target_arch = "wasm32"))]
pub mod lifecycle;
pub mod reader;
mod reader_v2;
#[cfg(not(target_arch = "wasm32"))]
mod runtime_freeze;

use crate::cold::region::ColdSegmentHandle;
use crate::cold::{ColdReadMode, DEFAULT_COLD_CACHE_MAX_BYTES};
use crate::error::StorageError;
use crate::node::str_store::StrLoc;
use reader::FrozenDictRun;
use rena_rdf::dict::TermId;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

/// 默认 `forward_cache` 热缓存配额：32 MiB
pub const DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 默认 `str_index_cache` 热缓存配额：16 MiB
pub const DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 默认词典运行期热项微冻结阈值：250,000 条（`forward_hot + str_index_hot`）
pub const DEFAULT_DICT_FREEZE_THRESHOLD: usize = 250_000;
/// `RDIC v1` `FWD_DATA` 墓碑哨兵：`TermId == 0` 仅允许出现于运行期 `!FLAG_CHECKPOINT_BOUND` 段 (`e*.rdi`)
pub const DICT_TOMBSTONE_SENTINEL: u64 = 0;
/// 运行期 `runtime_runs` (`e*.rdi`) 叠加上限，达到即触发仅合并 `runtime_runs + hot` 的 `major_compact`
pub const MAX_DICT_COLD_RUNS: usize = 4;

/// 内部错误可辨识前缀：明确标记源于 `.rdi` 伴生冷段自身的格式/CRC/越界损坏，
/// 供 `open_internal` 精确区分 `.rdi` 告警回退与权威 `nodes.dat`/`str_store.dat`/`HashCollision`/`WAL` 真损坏。
pub(crate) const RDI_COLD_CORRUPT_PREFIX: &str = "RDI_COLD_CORRUPT: ";

#[inline]
pub(crate) fn rdi_corrupt(msg: impl std::fmt::Display) -> StorageError {
    StorageError::Corruption(format!("{RDI_COLD_CORRUPT_PREFIX}{msg}"))
}

#[inline]
#[doc(hidden)]
pub fn is_rdi_cold_corruption(err: &StorageError) -> bool {
    matches!(err, StorageError::Corruption(s) if s.contains(RDI_COLD_CORRUPT_PREFIX))
}

/// 独立 `#191` 词典冷热分层与有界缓存配置（不改变 `NodeCacheOptions` 既有两字段公开签名）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictColdOptions {
    /// 64 分片 `forward_cache` 总字节上限（`0` = 禁用 `forward` 有界缓存在读盘直穿）
    pub forward_cache_max_bytes: usize,
    /// 64 分片 `str_index_cache` 总字节上限（`0` = 禁用 `str_index` 有界缓存在读盘直穿）
    pub str_index_cache_max_bytes: usize,
    /// `forward_hot + str_index_hot` 达到该阈值时触发运行期 `minor_freeze(e*.rdi)`（`0` = 仅 `checkpoint` 冻结）
    pub dict_freeze_threshold: usize,
    /// 是否启用冷存储分层与 `.rdi` 冷挂载/冻结
    pub cold_tier_enabled: bool,
    /// `ColdRegion` 读模式（`Auto` / `Mmap` / `Paged` / `InMemory`）
    pub cold_read_mode: ColdReadMode,
    /// `ColdRegion::Paged` 分页池容量
    pub cold_cache_max_bytes: usize,
    /// `#192` RDF 1.2 `tt_cache` + `.rtt/.rrx` 分页池预算
    pub rdf12_cache_max_bytes: usize,
    /// `#192` `tt_hot` 运行期微冻结阈值（`0` = 仅 checkpoint 冻结）
    pub tt_freeze_threshold: usize,
}

impl Default for DictColdOptions {
    fn default() -> Self {
        Self {
            forward_cache_max_bytes: DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES,
            str_index_cache_max_bytes: DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES,
            dict_freeze_threshold: DEFAULT_DICT_FREEZE_THRESHOLD,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Auto,
            cold_cache_max_bytes: DEFAULT_COLD_CACHE_MAX_BYTES,
            rdf12_cache_max_bytes: crate::node::rdf12_cold::DEFAULT_RDF12_CACHE_MAX_BYTES,
            tt_freeze_threshold: crate::node::rdf12_cold::DEFAULT_TT_FREEZE_THRESHOLD,
        }
    }
}

/// 词典冷层运行期统计计数（供 `NodeMemoryStats` 诚实披露）
#[derive(Debug, Default)]
pub struct DictColdRuntimeCounters {
    pub freezes: AtomicU64,
    pub compactions: AtomicU64,
    pub bloom_rejects: Arc<AtomicU64>,
    pub block_reads: Arc<AtomicU64>,
}

/// 受 `cold_dict: RwLock<Arc<DictColdState>>` 叶锁保护的不可变冷词典视图
#[derive(Clone, Default)]
pub struct DictColdState {
    /// 最近一次 `checkpoint_locked()` 生成的底层干净基线（无墓碑）
    pub base_run: Option<Arc<FrozenDictRun>>,
    /// `v8` 增量 checkpoint 叠加 run（由旧到新，`ckpt_runs[1..]`，允许 `FLAG_ALLOW_TOMBSTONES`）
    pub ckpt_extra_runs: Vec<Arc<FrozenDictRun>>,
    /// 运行期 `minor_freeze` / `major_compact` 生成的 `cold_dict_e<seq>.rdi` 增量段（由旧到新排列，上限 4）
    pub runtime_runs: Vec<Arc<FrozenDictRun>>,
}

impl DictColdState {
    #[inline]
    pub fn has_mounted_runs(&self) -> bool {
        self.base_run.is_some() || !self.ckpt_extra_runs.is_empty() || !self.runtime_runs.is_empty()
    }

    pub fn run_count(&self) -> usize {
        usize::from(self.base_run.is_some()) + self.ckpt_extra_runs.len() + self.runtime_runs.len()
    }

    pub fn ckpt_runs_vec(&self) -> Vec<Arc<FrozenDictRun>> {
        let mut out =
            Vec::with_capacity(usize::from(self.base_run.is_some()) + self.ckpt_extra_runs.len());
        if let Some(ref b) = self.base_run {
            out.push(Arc::clone(b));
        }
        for r in &self.ckpt_extra_runs {
            out.push(Arc::clone(r));
        }
        out
    }

    pub fn total_fwd_entries(&self) -> usize {
        let base = self
            .base_run
            .as_ref()
            .map_or(0, |r| r.header.fwd_count as usize);
        let extra: usize = self
            .ckpt_extra_runs
            .iter()
            .map(|r| r.header.fwd_count as usize)
            .sum();
        let rt: usize = self
            .runtime_runs
            .iter()
            .map(|r| r.header.fwd_count as usize)
            .sum();
        base.saturating_add(extra).saturating_add(rt)
    }

    pub fn total_str_entries(&self) -> usize {
        let run_str_entries = |r: &FrozenDictRun| -> usize {
            if r.omits_str_index() {
                r.header.fwd_count.max(r.header.str_count) as usize
            } else {
                r.header.str_count as usize
            }
        };
        let base = self.base_run.as_deref().map_or(0, run_str_entries);
        let extra: usize = self
            .ckpt_extra_runs
            .iter()
            .map(|r| run_str_entries(r))
            .sum();
        let rt: usize = self.runtime_runs.iter().map(|r| run_str_entries(r)).sum();
        base.saturating_add(extra).saturating_add(rt)
    }

    #[inline]
    pub fn has_omitted_str_index_runs(&self) -> bool {
        self.base_run.as_ref().is_some_and(|r| r.omits_str_index())
            || self.ckpt_extra_runs.iter().any(|r| r.omits_str_index())
            || self.runtime_runs.iter().any(|r| r.omits_str_index())
    }

    pub fn unique_file_bytes(&self) -> u64 {
        let mut total = 0u64;
        if let Some(ref b) = self.base_run {
            total = total.saturating_add(b.handle.file_bytes);
        }
        for r in &self.ckpt_extra_runs {
            total = total.saturating_add(r.handle.file_bytes);
        }
        for r in &self.runtime_runs {
            total = total.saturating_add(r.handle.file_bytes);
        }
        total
    }

    pub fn unique_handles(&self) -> Vec<Arc<ColdSegmentHandle>> {
        let mut out = Vec::with_capacity(self.run_count());
        if let Some(ref b) = self.base_run {
            out.push(Arc::clone(&b.handle));
        }
        for r in &self.ckpt_extra_runs {
            out.push(Arc::clone(&r.handle));
        }
        for r in &self.runtime_runs {
            out.push(Arc::clone(&r.handle));
        }
        out
    }

    /// 由新到旧探查冷词典前向映射：
    /// - `Ok(None)`：全部冷段均未命中（Bloom 拒否或块内未找到）；
    /// - `Ok(Some(None))`：命中运行期/增量段 `DICT_TOMBSTONE_SENTINEL (0)` 墓碑，立即截断不再穿透旧段！
    /// - `Ok(Some(Some(id)))`：命中最新有效 `TermId`。
    /// - `Err(StorageError)`：任何头/块 CRC 校验或越界损坏，100% Fail-Closed 上抛！
    pub fn lookup_forward(&self, enc: &[u8; 40]) -> Result<Option<Option<TermId>>, StorageError> {
        for run in self.runtime_runs.iter().rev() {
            if let Some(val) = run.lookup_forward(enc)? {
                return Ok(if val == DICT_TOMBSTONE_SENTINEL {
                    Some(None)
                } else {
                    Some(Some(val))
                });
            }
        }
        for run in self.ckpt_extra_runs.iter().rev() {
            if let Some(val) = run.lookup_forward(enc)? {
                return Ok(if val == DICT_TOMBSTONE_SENTINEL {
                    Some(None)
                } else {
                    Some(Some(val))
                });
            }
        }
        if let Some(ref base) = self.base_run {
            if let Some(val) = base.lookup_forward(enc)? {
                if val == DICT_TOMBSTONE_SENTINEL {
                    return Err(rdi_corrupt(
                        "checkpoint base_run unexpectedly holds sentinel 0",
                    ));
                }
                return Ok(Some(Some(val)));
            }
        }
        Ok(None)
    }

    /// 由新到旧探查冷词典 `str_index`：任一命中即返回 `StrLoc`，冷损坏 100% Fail-Closed 上抛。
    pub(crate) fn lookup_str_index(&self, hash: u128) -> Result<Option<StrLoc>, StorageError> {
        for run in self.runtime_runs.iter().rev() {
            if let Some(loc) = run.lookup_str_index(hash)? {
                return Ok(Some(loc));
            }
        }
        for run in self.ckpt_extra_runs.iter().rev() {
            if let Some(loc) = run.lookup_str_index(hash)? {
                return Ok(Some(loc));
            }
        }
        if let Some(ref base) = self.base_run {
            if let Some(loc) = base.lookup_str_index(hash)? {
                return Ok(Some(loc));
            }
        }
        Ok(None)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::node::dict_cold::builder::{
        build_rdic_file, FwdMergeInput, RdicBuildMeta, StrMergeInput,
    };
    use crate::node::dict_cold::format::FLAG_CHECKPOINT_BOUND;
    use crate::node::dict_cold::lifecycle::{
        checkpoint_rdi_paths, compute_str_prefix_digest, runtime_rdi_paths,
    };
    use crate::node::dict_cold::reader::FrozenDictRun;
    use rena_rdf::encoded::tenant_salt;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::Ordering;

    fn make_fwd_key(idx: u64) -> [u8; 40] {
        let mut k = [0u8; 40];
        k[0] = 1;
        k[8..16].copy_from_slice(&idx.to_be_bytes());
        k
    }

    #[test]
    fn builder_and_reader_multi_run_tombstone_bloom_and_crc_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let salt = tenant_salt(7);
        let counters = DictColdRuntimeCounters::default();

        // 边界块测试：65 fwd (64+1 两块) 与 129 str (128+1 两块)
        let (tmp1, fin1) = runtime_rdi_paths(dir.path(), 1);
        let mut fwd1 = Vec::new();
        for i in 1u64..=65 {
            fwd1.push((make_fwd_key(i), (i * 10) | 1));
        }
        fwd1.sort_unstable_by_key(|a| a.0);

        let mut str1 = Vec::new();
        for i in 1u128..=129 {
            str1.push((
                i,
                StrLoc {
                    offset: (i as u64) * 32,
                    len: 8,
                },
            ));
        }
        str1.sort_unstable_by_key(|a| a.0.to_be_bytes());

        let meta_e1 = RdicBuildMeta {
            checkpoint_bound: false,
            inline_scalars: true,
            sync_file: false,
            super_gen: 1,
            salt,
            covered_nodes_pages: 0,
            covered_next_ordinal: 0,
            covered_generation: 0,
            covered_str_len: 0,
            nodes_digest: 0,
            str_digest: 0,
        };
        build_rdic_file(
            &tmp1,
            &fin1,
            &meta_e1,
            vec![(1, FwdMergeInput::Slice(&fwd1))],
            vec![(1, StrMergeInput::Slice(&str1))],
        )
        .unwrap();
        let run1 = Arc::new(
            FrozenDictRun::open_file(
                &fin1,
                ColdReadMode::Auto,
                1024 * 1024,
                false,
                1,
                1,
                false,
                Arc::clone(&counters.bloom_rejects),
                Arc::clone(&counters.block_reads),
            )
            .unwrap(),
        );

        let reads_before = counters.block_reads.load(Ordering::Relaxed);
        let mut misses = 0u64;
        for miss_i in 10_000u64..10_100 {
            assert_eq!(run1.lookup_forward(&make_fwd_key(miss_i)).unwrap(), None);
            misses += 1;
        }
        let reads_after = counters.block_reads.load(Ordering::Relaxed);
        assert!(counters.bloom_rejects.load(Ordering::Relaxed) >= 95);
        assert!(reads_after - reads_before <= misses / 10);

        assert_eq!(run1.lookup_forward(&make_fwd_key(1)).unwrap(), Some(11));
        assert_eq!(run1.lookup_forward(&make_fwd_key(64)).unwrap(), Some(641));
        assert_eq!(run1.lookup_forward(&make_fwd_key(65)).unwrap(), Some(651));
        assert_eq!(
            run1.lookup_str_index(129).unwrap(),
            Some(StrLoc {
                offset: 129 * 32,
                len: 8
            })
        );

        // Run e2：key 64 写入 0 墓碑，key 65 覆盖为 999
        let (tmp2, fin2) = runtime_rdi_paths(dir.path(), 2);
        let fwd2 = vec![
            (make_fwd_key(64), DICT_TOMBSTONE_SENTINEL),
            (make_fwd_key(65), 999),
        ];
        build_rdic_file(
            &tmp2,
            &fin2,
            &meta_e1,
            vec![(1, FwdMergeInput::Slice(&fwd2))],
            vec![],
        )
        .unwrap();
        let run2 = Arc::new(
            FrozenDictRun::open_file(
                &fin2,
                ColdReadMode::Auto,
                1024 * 1024,
                false,
                1,
                2,
                false,
                Arc::clone(&counters.bloom_rejects),
                Arc::clone(&counters.block_reads),
            )
            .unwrap(),
        );

        let state = DictColdState {
            base_run: None,
            ckpt_extra_runs: Vec::new(),
            runtime_runs: vec![Arc::clone(&run1), Arc::clone(&run2)],
        };
        assert_eq!(state.lookup_forward(&make_fwd_key(64)).unwrap(), Some(None));
        assert_eq!(
            state.lookup_forward(&make_fwd_key(65)).unwrap(),
            Some(Some(999))
        );
        assert_eq!(
            state.lookup_forward(&make_fwd_key(1)).unwrap(),
            Some(Some(11))
        );

        // Checkpoint K-way 流式合并：剥离 key 64 墓碑，总数 64
        let (ctmp, cfin) = checkpoint_rdi_paths(dir.path(), 2, 3);
        let meta_c = RdicBuildMeta {
            checkpoint_bound: true,
            inline_scalars: true,
            sync_file: true,
            super_gen: 2,
            salt,
            covered_nodes_pages: 3,
            covered_next_ordinal: 66,
            covered_generation: 0,
            covered_str_len: 1024,
            nodes_digest: 0xABCD,
            str_digest: 0xEF01,
        };
        let (chdr, _) = build_rdic_file(
            &ctmp,
            &cfin,
            &meta_c,
            vec![
                (10, FwdMergeInput::Cold(run1.fwd_cursor().unwrap())),
                (20, FwdMergeInput::Cold(run2.fwd_cursor().unwrap())),
            ],
            vec![
                (10, StrMergeInput::Cold(run1.str_cursor().unwrap())),
                (20, StrMergeInput::Cold(run2.str_cursor().unwrap())),
            ],
        )
        .unwrap();
        assert_eq!(chdr.fwd_count, 64);
        assert_eq!(chdr.str_count, 129);
        assert_ne!(chdr.flags & FLAG_CHECKPOINT_BOUND, 0);

        let crun = FrozenDictRun::open_file(
            &cfin,
            ColdReadMode::Auto,
            1024 * 1024,
            true,
            2,
            3,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )
        .unwrap();
        assert_eq!(crun.lookup_forward(&make_fwd_key(64)).unwrap(), None);
        assert_eq!(crun.lookup_forward(&make_fwd_key(65)).unwrap(), Some(999));

        // 篡改 FwdBloom -> 打开期即被 dir_crc32 拦截
        let bad_bloom_path = dir.path().join("bad_bloom.rdi");
        std::fs::copy(&cfin, &bad_bloom_path).unwrap();
        let bloom_off = crun.sections[format::DictSectionKind::FwdBloom as usize].offset;
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&bad_bloom_path)
                .unwrap();
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(bloom_off)).unwrap();
            f.read_exact(&mut b).unwrap();
            f.seek(SeekFrom::Start(bloom_off)).unwrap();
            f.write_all(&[b[0] ^ 0xFF]).unwrap();
        }
        let err = FrozenDictRun::open_file(
            &bad_bloom_path,
            ColdReadMode::Auto,
            1024 * 1024,
            true,
            2,
            4,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )
        .err()
        .unwrap();
        assert!(is_rdi_cold_corruption(&err), "err={err:?}");

        // 篡改块数据字节 -> 查表 Fail-Closed 上抛 RDI_COLD_CORRUPT
        let bad_blk_path = dir.path().join("bad_blk.rdi");
        std::fs::copy(&cfin, &bad_blk_path).unwrap();
        let data_off = crun.sections[format::DictSectionKind::FwdData as usize].offset;
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&bad_blk_path)
                .unwrap();
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(data_off + 20)).unwrap();
            f.read_exact(&mut b).unwrap();
            f.seek(SeekFrom::Start(data_off + 20)).unwrap();
            f.write_all(&[b[0] ^ 0x01]).unwrap();
        }
        let bad_blk_run = FrozenDictRun::open_file(
            &bad_blk_path,
            ColdReadMode::InMemory,
            0,
            true,
            2,
            5,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )
        .unwrap();
        let blk_err = bad_blk_run.lookup_forward(&make_fwd_key(1)).unwrap_err();
        assert!(is_rdi_cold_corruption(&blk_err), "err={blk_err:?}");
    }

    #[test]
    fn str_prefix_digest_handles_non_aligned_prefix_len_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("str_store.dat");
        {
            let mut f = File::create(&p).unwrap();
            f.write_all(b"0123456789ABCDEF!").unwrap();
        }
        assert_eq!(compute_str_prefix_digest(&p, 0).unwrap(), 0);
        let d13 = compute_str_prefix_digest(&p, 13).unwrap();
        let d17 = compute_str_prefix_digest(&p, 17).unwrap();
        assert_ne!(d13, d17);
        assert!(compute_str_prefix_digest(&p, 18).is_err());
    }
}
