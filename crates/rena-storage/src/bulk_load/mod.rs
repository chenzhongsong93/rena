//! Issue `#195`（`RENA-STORAGE-I195-01`）离线极速外部归并 `v8` 冷段装载器。
//!
//! 四阶段有界内存外部排序流水线，直出完全符合 `SUPER_FMT_VERSION_V8`、
//! `NODE v2` / `RST8` / `RDIC v2` / `RCIC v1` / `RTT v1` / `RRX v1` / `RDS v1` / `RMNF v1`
//! 的自检通过冷库目录，支持亿级数据在严格有界物理内存下零 OOM 构建：
//! 1. **Stage 1 (`ingest` + `worker`)**：流式/并发分块解析、32B 无损 `slot_refs[b]` 与 `TripleTerm` 叶子；
//! 2. **Stage 2a/2b (`dict_emit` + `dict_files`)**：ADR-A3 去重、前缀表、`NODE v2` / `RST8` / `RDIC v2` / `.rtt` 与零倾斜回填；
//! 3. **Stage 3 (`index_emit` + `ext_sort`)**：外部块排序去重、`RCIC v1`、`.rrx`、`.rds`、`graphs_c1.dat`、`RMNF v1` 与双槽超块。

pub(crate) mod dict_bg;
pub(crate) mod dict_bucket;
pub(crate) mod dict_emit;
pub(crate) mod dict_files;
pub(crate) mod dict_lookup;
pub(crate) mod ext_sort;
pub(crate) mod index_collect;
pub(crate) mod index_emit;
pub(crate) mod ingest;
pub(crate) mod par_sort;
pub(crate) mod pred_table;
pub(crate) mod prefix_sketch;
pub(crate) mod slot_codec;
pub(crate) mod worker;
pub(crate) mod worker_cache;
pub(crate) mod worker_tt;

use crate::disk::{DiskDataset, DiskOptions};
use crate::error::StorageError;
use crate::v8::manifest::manifest_file_name;
use crate::v8::VerifyOnOpenMode;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

/// 最小合法外部排序内存预算（`64 MiB`，Fail-Fast 红线）。
pub const MIN_BULK_LOAD_MEMORY_MB: usize = 64;

/// 离线批量装载输入格式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BulkLoadFormat {
    #[default]
    Auto,
    NTriples,
    NQuads,
    Turtle,
    TriG,
}

impl BulkLoadFormat {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "nt" | "ntriples" => Some(Self::NTriples),
            "nq" | "nquads" => Some(Self::NQuads),
            "ttl" | "turtle" => Some(Self::Turtle),
            "trig" => Some(Self::TriG),
            _ => None,
        }
    }
}

/// 装载完成后开库校验强度。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BulkLoadVerify {
    None,
    #[default]
    Fast,
    Full,
}

impl BulkLoadVerify {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "fast" => Some(Self::Fast),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// `bulk_load_v8` 离线批量构建配置。
#[derive(Clone, Debug)]
pub struct BulkLoadConfig {
    pub dir: PathBuf,
    pub inputs: Vec<PathBuf>,
    pub format: BulkLoadFormat,
    pub tenant: u32,
    pub memory_budget_mb: usize,
    pub threads: usize,
    pub inline_scalars: bool,
    pub enable_ifa: bool,
    pub verify: BulkLoadVerify,
    pub temp_dir: Option<PathBuf>,
}

impl Default for BulkLoadConfig {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(1, 16);
        Self {
            dir: PathBuf::new(),
            inputs: Vec::new(),
            format: BulkLoadFormat::Auto,
            tenant: 1,
            memory_budget_mb: 1024,
            threads,
            inline_scalars: true,
            enable_ifa: true,
            verify: BulkLoadVerify::Fast,
            temp_dir: None,
        }
    }
}

/// `bulk_load_v8` 分阶段精确耗时统计（毫秒）。
///
/// 注：开启并行阶段重叠与 Stage 2 融合后：
/// - `dict_dedup_ms` 含 Phase 2.1（流式哈希去重 + `str_store`/`nodes` 完整页直写 + 非倾斜桶融合回填）；
/// - `dict_str_ms` 含预写 `RST8` 头/`PREFIX_DEF` 与 Phase 2.1 后串行追加 TT 叶子；
/// - `dict_nodes_ms` / `dict_rdic_ms` / `dict_lookup_ms` 在 Phase 2.2 独立线程内测量，其和可能大于 `dict_emit_ms`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BulkLoadPhaseTimings {
    pub ingest_ms: u64,
    pub dict_emit_ms: u64,
    pub dict_dedup_ms: u64,
    pub dict_str_ms: u64,
    pub dict_nodes_ms: u64,
    pub dict_rdic_ms: u64,
    pub dict_lookup_ms: u64,
    pub index_emit_ms: u64,
    pub index_reassemble_ms: u64,
    pub index_merge_sort_ms: u64,
    pub index_rcic_ms: u64,
    pub index_finalize_ms: u64,
    pub verify_ms: u64,
}

/// `bulk_load_v8` 执行完成后返回的诚实统计报告。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BulkLoadReport {
    pub input_quads: u64,
    pub unique_default_triples: u64,
    pub unique_named_quads: u64,
    pub unique_dict_terms: u64,
    pub named_graphs: u64,
    pub triple_terms: u64,
    pub elapsed_ms: u64,
    pub dir_bytes: u64,
    pub phase_timings: BulkLoadPhaseTimings,
}

struct BulkTmpDirGuard(Option<PathBuf>);

impl BulkTmpDirGuard {
    fn create(root: &Path) -> Result<(Self, PathBuf), StorageError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::fs::create_dir_all(root)?;
        let path = root.join(format!(".bulk_load_tmp_{}_{seq}", std::process::id()));
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        std::fs::create_dir_all(&path)?;
        Ok((Self(Some(path.clone())), path))
    }

    fn cleanup(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

impl Drop for BulkTmpDirGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn check_target_dir_fail_closed(dir: &Path) -> Result<(), StorageError> {
    if !dir.exists() {
        return Ok(());
    }
    if !dir.is_dir() {
        return Err(StorageError::Corruption(format!(
            "bulk-load 目标路径不是目录：{}",
            dir.display()
        )));
    }
    if std::fs::read_dir(dir)?.next().is_some() {
        return Err(StorageError::Corruption(format!(
            "bulk-load 拒绝非空目标目录（要求不存在或为空目录）：{}",
            dir.display()
        )));
    }
    Ok(())
}

#[inline]
pub(crate) fn lock_or_corrupt<'a, T>(
    m: &'a Mutex<T>,
    ctx: &str,
) -> Result<MutexGuard<'a, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption(format!("bulk-load {ctx} lock poisoned")))
}

#[inline]
pub(crate) fn into_inner_or_corrupt<T>(m: Mutex<T>, ctx: &str) -> Result<T, StorageError> {
    m.into_inner()
        .map_err(|_| StorageError::Corruption(format!("bulk-load {ctx} lock poisoned")))
}

pub(crate) fn fnv1a_tag_key22(tag: u8, key22: &[u8; 22]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h ^= u64::from(tag);
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in key22 {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 唯一 SSOT 分桶函数：哈希标签 `{0, 1, 3, 4}` 按 SipHash 首字节高位范围分桶（供 `RDIC v2` 单路直拼）；
/// `TAG_LITERAL_INLINE (2)` 保留 FNV-1a 防原始 ASCII 偏斜。
#[inline]
pub(crate) fn bucket_for_tag_key22(tag: u8, key22: &[u8; 22], buckets: usize) -> usize {
    debug_assert!((1..=256).contains(&buckets) && buckets.is_power_of_two());
    if tag == rena_rdf::encoded::TAG_LITERAL_INLINE {
        (fnv1a_tag_key22(tag, key22) as usize) & (buckets - 1)
    } else {
        usize::from(key22[0]) >> (8 - buckets.trailing_zeros())
    }
}

/// `hot_term_cache` 快速哈希（哈希标签跳过 23B FNV 循环，并在低位混入 `tag` 防异类型撞槽）。
#[inline]
pub(crate) fn fast_hash_tag_key22(tag: u8, key22: &[u8; 22]) -> u64 {
    if tag == rena_rdf::encoded::TAG_LITERAL_INLINE {
        fnv1a_tag_key22(tag, key22)
    } else {
        let a = u64::from_le_bytes(key22[0..8].try_into().unwrap());
        let b = u64::from_le_bytes(key22[8..16].try_into().unwrap());
        a ^ b ^ u64::from(tag).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
}

pub(crate) fn open_buf_writer(path: &Path, cap: usize) -> Result<BufWriter<File>, StorageError> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    Ok(BufWriter::with_capacity(cap, f))
}

pub(crate) fn open_buf_reader(path: &Path, cap: usize) -> Result<BufReader<File>, StorageError> {
    let f = File::open(path)?;
    Ok(BufReader::with_capacity(cap, f))
}

pub(crate) fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<bool, StorageError> {
    let mut read = 0usize;
    while read < buf.len() {
        let n = r.read(&mut buf[read..])?;
        if n == 0 {
            if read == 0 {
                return Ok(false);
            }
            return Err(StorageError::Corruption(
                "bulk-load 临时流发生非预期截断".into(),
            ));
        }
        read += n;
    }
    Ok(true)
}

pub(crate) fn read_u32_le(r: &mut impl Read) -> Result<Option<u32>, StorageError> {
    let mut b = [0u8; 4];
    if !read_exact_or_eof(r, &mut b)? {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes(b)))
}

pub(crate) fn run_parallel_pool<T, F>(
    threads: usize,
    tasks: Vec<T>,
    worker_fn: F,
) -> Result<(), StorageError>
where
    T: Send,
    F: Fn(T) -> Result<(), StorageError> + Sync,
{
    let n_threads = threads.clamp(1, 32).min(tasks.len().max(1));
    if n_threads <= 1 {
        for t in tasks {
            worker_fn(t)?;
        }
        return Ok(());
    }
    let queue = std::sync::Mutex::new(tasks.into_iter());
    let first_err: std::sync::Mutex<Option<StorageError>> = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..n_threads {
            scope.spawn(|| loop {
                if first_err.lock().map_or(true, |g| g.is_some()) {
                    break;
                }
                let next = queue.lock().ok().and_then(|mut q| q.next());
                let Some(item) = next else { break };
                if let Err(e) = worker_fn(item) {
                    if let Ok(mut g) = first_err.lock() {
                        if g.is_none() {
                            *g = Some(e);
                        }
                    }
                    break;
                }
            });
        }
    });
    if let Ok(mut g) = first_err.lock() {
        if let Some(e) = g.take() {
            return Err(e);
        }
    }
    Ok(())
}

pub(crate) fn sum_dir_bytes(dir: &Path) -> Result<u64, StorageError> {
    let mut total = 0u64;
    for ent in std::fs::read_dir(dir)? {
        let ent = ent?;
        let meta = ent.metadata()?;
        if meta.is_file() {
            total += meta.len();
        }
    }
    Ok(total)
}

/// 在目标空/未初始化目录中以有界外部排序离线构建完整 `v8` 冷数据目录。
pub fn bulk_load_v8(mut config: BulkLoadConfig) -> Result<BulkLoadReport, StorageError> {
    let started = Instant::now();
    if config.memory_budget_mb < MIN_BULK_LOAD_MEMORY_MB {
        return Err(StorageError::Corruption(format!(
            "bulk-load --memory-budget-mb ({}) 低于最小下限 {} MiB",
            config.memory_budget_mb, MIN_BULK_LOAD_MEMORY_MB
        )));
    }
    if config.inputs.is_empty() {
        return Err(StorageError::Corruption(
            "bulk-load 至少需要一个 --input 文件".into(),
        ));
    }
    if config.threads == 0 {
        config.threads = 1;
    }
    let mut total_input_bytes = 0u64;
    for inp in &config.inputs {
        let meta = std::fs::metadata(inp).map_err(|e| {
            StorageError::Corruption(format!("bulk-load 输入文件不可读 {}: {e}", inp.display()))
        })?;
        if !meta.is_file() {
            return Err(StorageError::Corruption(format!(
                "bulk-load 输入路径不是普通文件：{}",
                inp.display()
            )));
        }
        total_input_bytes += meta.len();
    }
    check_target_dir_fail_closed(&config.dir)?;
    std::fs::create_dir_all(&config.dir)?;

    let temp_root = config.temp_dir.as_deref().unwrap_or(&config.dir);
    let (mut tmp_guard, tmp_dir) = BulkTmpDirGuard::create(temp_root)?;
    let num_buckets = if total_input_bytes > 8 * 1024 * 1024 * 1024 {
        128usize
    } else if total_input_bytes > 1024 * 1024 * 1024 {
        64usize
    } else if total_input_bytes > 512 * 1024 * 1024 {
        32usize
    } else if total_input_bytes > 32 * 1024 * 1024 {
        16usize
    } else {
        8usize
    };
    let num_join_shards = if total_input_bytes > 512 * 1024 * 1024 {
        32usize
    } else if total_input_bytes > 32 * 1024 * 1024 {
        16usize
    } else {
        8usize
    };

    let salt = rena_rdf::encoded::tenant_salt(config.tenant);
    let mut phase_timings = BulkLoadPhaseTimings::default();

    let t_ingest = Instant::now();
    let ingest_out = ingest::run_ingest(&config, &tmp_dir, &salt, num_buckets, num_join_shards)?;
    phase_timings.ingest_ms = t_ingest.elapsed().as_millis() as u64;
    let input_quads = ingest_out.input_quads;
    tracing::info!(
        phase = "ingest",
        ingest_ms = phase_timings.ingest_ms,
        input_quads,
        "bulk-load phase completed"
    );

    let (unique_dict_terms, triple_terms, named_graphs, index_out) =
        dict_bg::run_dict_and_index_pipelined(
            &config,
            &tmp_dir,
            &salt,
            ingest_out,
            num_join_shards,
            &mut phase_timings,
        )?;
    tracing::info!(
        phase = "dict_emit",
        dict_emit_ms = phase_timings.dict_emit_ms,
        dict_dedup_ms = phase_timings.dict_dedup_ms,
        dict_str_ms = phase_timings.dict_str_ms,
        dict_nodes_ms = phase_timings.dict_nodes_ms,
        dict_rdic_ms = phase_timings.dict_rdic_ms,
        dict_lookup_ms = phase_timings.dict_lookup_ms,
        unique_dict_terms,
        "bulk-load phase completed"
    );
    tracing::info!(
        phase = "index_emit",
        index_emit_ms = phase_timings.index_emit_ms,
        index_reassemble_ms = phase_timings.index_reassemble_ms,
        index_merge_sort_ms = phase_timings.index_merge_sort_ms,
        index_rcic_ms = phase_timings.index_rcic_ms,
        index_finalize_ms = phase_timings.index_finalize_ms,
        unique_default_triples = index_out.unique_default_triples,
        unique_named_quads = index_out.unique_named_quads,
        "bulk-load phase completed"
    );
    tmp_guard.cleanup();

    debug_assert!(config.dir.join(manifest_file_name(1, 1)).exists());

    let t_verify = Instant::now();
    match config.verify {
        BulkLoadVerify::None => {}
        BulkLoadVerify::Fast | BulkLoadVerify::Full => {
            let mode = match config.verify {
                BulkLoadVerify::Full => VerifyOnOpenMode::Full,
                _ => VerifyOnOpenMode::Fast,
            };
            let opts = DiskOptions {
                verify_on_open: mode,
                enable_ifa: config.enable_ifa,
                cold_tier_enabled: true,
                ..DiskOptions::default()
            };
            let ds = DiskDataset::open_with_options(&config.dir, config.tenant, opts)?;
            drop(ds);
        }
    }
    phase_timings.verify_ms = t_verify.elapsed().as_millis() as u64;
    tracing::info!(
        phase = "verify",
        verify_ms = phase_timings.verify_ms,
        "bulk-load phase completed"
    );

    Ok(BulkLoadReport {
        input_quads,
        unique_default_triples: index_out.unique_default_triples,
        unique_named_quads: index_out.unique_named_quads,
        unique_dict_terms,
        named_graphs,
        triple_terms,
        elapsed_ms: started.elapsed().as_millis() as u64,
        dir_bytes: sum_dir_bytes(&config.dir)?,
        phase_timings,
    })
}
