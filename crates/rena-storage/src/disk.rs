//! DiskDataset：open / 崩溃恢复 / checkpoint / MVCC 事务主接口（P1 批 A T5+T6）
//!
//! T6 起实现 Dataset/Graph/WriteTx trait（读已提交 + 快照隔离 + 单写者写门，
//! 索引经 im::OrdSet 持久集结构共享，Snapshot Arc 原子换版本，见 tx/mvcc.rs）。
//! 数据目录布局（批 A 定死；批 B T6 扩 IFA 四文件 + superblock v3）：
//!   superblock.dat  双槽（页0/页1）代际 body：magic"RENA"|fmt_ver u32|generation u64|
//!                   tenant u32|last_ckpt_txid u64|页数 u32×9（批 B T6：5→9，批 A T5 审查修复 C2）
//!   nodes.dat / str_store.dat        Node 表 + 字符串仓（T2）
//!   spo/pos/osp/gspo/gosp.dat        五索引页文件（T3/T4，checkpoint 影子写+原子改名整体替换，
//!                                    正式文件永不原地写，永远是某一代完整快照——修复 C1）
//!   ifa_out/ifa_in.dat               IFA 出/入边链表页文件（批 B T6，同影子写协议）
//!   edge_page.dat / vertex_offset.dat 超点 Edge Page + VertexOffset 表（批 B T6，同影子写协议；
//!                                    方案 b：纯落盘格式，checkpoint 从快照稠密子集整体重建）
//!   <name>.tmp                       checkpoint 影子文件（rename 前崩溃的残留无害，open 时清理）
//!   wal.log                          预写日志（崩溃窗口兜底）
//!   hnsw sidecar（批 AK ADR-AK2，可选，调用方命名如 hnsw-index.bin）：HNSW
//!          索引缓存可再生物——世代（rena:embedding 三元组计数）不匹配即重建，
//!          不参与 SUPER_FMT_VERSION 断代门控（裁决见 DiskDataset::hnsw_sidecar）
//!
//! 恢复次序（ADR-A2）：superblock 双槽取 generation 最大合法槽 → Node 表 →
//! ① 按索引文件实际页数载 checkpoint 页状态（counts 与文件长度不符 = checkpoint 崩溃窗口，
//!    正式文件是更新一代的完整快照，按文件长度加载即可，见 checkpoint 注释的窗口推演）→
//! ② WAL 回放已提交流（DictEntry → NodeStore，InsertBatch/RemoveBatch → 索引+IFA，全部幂等）
//! → next_txid = max(last_ckpt, all complete WAL frame txids) + 1; committed version still only Commit。

use crate::cold::{
    ColdMemoryStats, ColdReadMode, ColdRuntimeCounters, DEFAULT_COLD_CACHE_MAX_BYTES,
    DEFAULT_COLD_FREEZE_THRESHOLD,
};
use crate::dataset::{
    epoch_millis, Dataset, Graph, GraphTarget, NodeId, PredObjectRangeCursor, PredObjectTagMask,
    PreparedWriteBatch, RawIdCursor, RawPredObjCursor, RawTripleCursor, ReadPatternSet,
    ResolvedGraphPred, ResolvedTermId, SnapshotTicket, TermCursor, WriteTx,
};
use crate::error::StorageError;
use crate::ifa::{IfaSnapshot, IfaStore, EDGE_PAGE_DAT, VERTEX_OFFSET_DAT};
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::DEFAULT_GRAPH;
use crate::node::{
    DictColdOptions, NodeCacheOptions, NodeMemoryStats, NodeStore, PreencodedTerm, RixOpV7,
    DEFAULT_DICT_CACHE_MAX_BYTES, DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES,
    DEFAULT_DICT_FREEZE_THRESHOLD, DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES,
    DEFAULT_PAGE_CACHE_MAX_BYTES,
};
use crate::page::{PageStore, PAGE_HEADER_SIZE};
use crate::tx::mvcc::{MvccCore, Snapshot, WritePermit};
use crate::wal::{QuadRec, Wal, WalOp, WalPublicationGuard};
use rena_rdf::dict::{
    is_dict_term_id, is_inline_term_id, term_id_ordinal, term_id_type, INLINE_PAYLOAD_MASK,
    INLINE_TAG_BOOLEAN, INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE,
    INLINE_TAG_INTEGER,
};
use rena_rdf::encoded::{tenant_salt, EncodedTerm, TAG_NAMED_NODE, TAG_TRIPLE_TERM};
use rena_rdf::inline_term::{decode_inline_term_id, encode_inline_term_id};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};

/// `#148`（RENA-STORE-09）：`DiskDataset` 内存与索引运行选项。
/// 库级 `DiskDataset::open` 使用 `Default`（`64 MiB` 词典热缓存、`16 MiB` 页缓存、`enable_ifa = true`），
/// 保持既有库级语义与测试 100% 向后兼容；`rena serve` 默认可将 `enable_ifa` 设为 `false` 省去双份 IFA 内存。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskOptions {
    /// `NodeStore::strings_cache` 64 分片 CLOCK 总字节上限（`0` = 禁用热缓存直读冷盘）
    pub dict_cache_max_bytes: usize,
    /// `NodeStore::page_cache` 64 分片整页 CLOCK 总字节上限（`0` = 禁用页缓存）
    pub page_cache_max_bytes: usize,
    /// 是否维护内存双份 `IfaSnapshot`（`false` 跳过 2×`im::OrdSet<Rec48>`，以 `true` 重开时若边数不符自动由 SPO 自愈重建）
    pub enable_ifa: bool,
    /// `#154` 是否启用冷热分层压缩引擎（默认 `true`）
    pub cold_tier_enabled: bool,
    /// `#154` 冷段只读访问模式（默认 `Auto`：Unix=`Mmap` / Windows=`Paged` / `wasm32`=`InMemory`）
    pub cold_read_mode: ColdReadMode,
    /// `#154` 运行期自动增量微冻结热插入阈值（默认 `250_000`；`0` = 仅 `checkpoint` 冻结）
    pub cold_freeze_threshold: usize,
    /// `#154` `ColdRegion::Paged` 64 分片 4KB CLOCK 总缓存字节上限（默认 `32 MiB`）
    pub cold_cache_max_bytes: usize,
    /// `#191` `NodeStore::forward_cache` 64 分片 CLOCK 总缓存字节上限（默认 `32 MiB`）
    pub dict_forward_cache_max_bytes: usize,
    /// `#191` `NodeStore::str_index_cache` 64 分片 CLOCK 总缓存字节上限（默认 `16 MiB`）
    pub dict_str_index_cache_max_bytes: usize,
    /// `#191` 运行期词典微冻结阈值（`forward_hot + str_index_hot`，默认 `250_000`；`0` = 仅 checkpoint 冻结）
    pub dict_freeze_threshold: usize,
    /// `#192` `ColdDenseSubjects` (`.rds`) 64 分片页缓存上限（默认 `16 MiB`）
    pub ifa_cache_max_bytes: usize,
    /// `#192` `tt_cache` + `.rtt`/`.rrx` 页缓存上限（默认 `16 MiB`）
    pub rdf12_cache_max_bytes: usize,
    /// `#192` RDF 1.2 `tt_hot` 运行期微冻结阈值（默认 `250_000`；`0` = 仅 checkpoint 冻结）
    pub rdf12_freeze_threshold: usize,
    /// `#192` `dict_logged` 去重表上限条目数（默认 `262_144`；`0` = 不缓存，每事务发全量 `DictEntry`）
    pub dict_logged_max_entries: usize,
    /// `#192` WAL 累计写入字节触发自动 checkpoint 阈值（默认 `1024 MiB`；`0` = 禁用字节阈值）
    pub wal_checkpoint_bytes: u64,
    /// `#192` checkpoint 并行影子写盘线程上限（`0` 或 `>= 7` = legacy 全并行；`1..=6` = 有界并行数）
    pub checkpoint_max_parallel_writers: usize,
    /// `#194` 打开 `v8` 数据目录时的校验强度模式（默认 `Fast`：`O(1)` 头尾 64 KiB + Manifest 全文 CRC；`Full`：全块全槽巡检）
    pub verify_on_open: crate::v8::VerifyOnOpenMode,
}

impl Default for DiskOptions {
    fn default() -> Self {
        Self {
            dict_cache_max_bytes: DEFAULT_DICT_CACHE_MAX_BYTES,
            page_cache_max_bytes: DEFAULT_PAGE_CACHE_MAX_BYTES,
            enable_ifa: true,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Auto,
            cold_freeze_threshold: DEFAULT_COLD_FREEZE_THRESHOLD,
            cold_cache_max_bytes: DEFAULT_COLD_CACHE_MAX_BYTES,
            dict_forward_cache_max_bytes: DEFAULT_DICT_FORWARD_CACHE_MAX_BYTES,
            dict_str_index_cache_max_bytes: DEFAULT_DICT_STR_INDEX_CACHE_MAX_BYTES,
            dict_freeze_threshold: DEFAULT_DICT_FREEZE_THRESHOLD,
            ifa_cache_max_bytes: crate::memory_budget::DEFAULT_IFA_CACHE_MAX_BYTES,
            rdf12_cache_max_bytes: crate::memory_budget::DEFAULT_RDF12_CACHE_MAX_BYTES,
            rdf12_freeze_threshold: crate::memory_budget::DEFAULT_RDF12_FREEZE_THRESHOLD,
            dict_logged_max_entries: crate::memory_budget::DEFAULT_DICT_LOGGED_MAX_ENTRIES,
            wal_checkpoint_bytes: crate::memory_budget::DEFAULT_WAL_CHECKPOINT_BYTES,
            checkpoint_max_parallel_writers: 0,
            verify_on_open: crate::v8::VerifyOnOpenMode::Fast,
        }
    }
}

impl DiskOptions {
    /// 按 `MemoryBudgetPlan` 派生结果覆盖全套存储缓存、冻结阈值与检查点资源配额
    pub fn with_memory_budget(mut self, plan: &crate::memory_budget::MemoryBudgetPlan) -> Self {
        self.dict_cache_max_bytes = plan.dict_cache_max_mb.saturating_mul(1024 * 1024);
        self.page_cache_max_bytes = plan.page_cache_max_mb.saturating_mul(1024 * 1024);
        self.cold_cache_max_bytes = plan.cold_cache_max_mb.saturating_mul(1024 * 1024);
        self.dict_forward_cache_max_bytes =
            plan.dict_forward_cache_max_mb.saturating_mul(1024 * 1024);
        self.dict_str_index_cache_max_bytes =
            plan.dict_str_index_cache_max_mb.saturating_mul(1024 * 1024);
        self.ifa_cache_max_bytes = plan.ifa_cache_max_mb.saturating_mul(1024 * 1024);
        self.rdf12_cache_max_bytes = plan.rdf12_cache_max_mb.saturating_mul(1024 * 1024);
        self.cold_freeze_threshold = plan.cold_freeze_threshold;
        self.dict_freeze_threshold = plan.dict_freeze_threshold;
        self.rdf12_freeze_threshold = plan.rdf12_freeze_threshold;
        self.dict_logged_max_entries = plan.dict_logged_max_entries;
        self.wal_checkpoint_bytes = (plan.wal_checkpoint_mb as u64).saturating_mul(1024 * 1024);
        self.checkpoint_max_parallel_writers = plan.checkpoint_max_parallel_writers;
        self
    }

    pub fn node_cache_options(self) -> NodeCacheOptions {
        NodeCacheOptions {
            dict_cache_max_bytes: self.dict_cache_max_bytes,
            page_cache_max_bytes: self.page_cache_max_bytes,
        }
    }

    pub fn dict_cold_options(self) -> DictColdOptions {
        DictColdOptions {
            forward_cache_max_bytes: self.dict_forward_cache_max_bytes,
            str_index_cache_max_bytes: self.dict_str_index_cache_max_bytes,
            dict_freeze_threshold: self.dict_freeze_threshold,
            cold_tier_enabled: self.cold_tier_enabled,
            cold_read_mode: self.cold_read_mode,
            cold_cache_max_bytes: self.cold_cache_max_bytes,
            rdf12_cache_max_bytes: self.rdf12_cache_max_bytes,
            tt_freeze_threshold: self.rdf12_freeze_threshold,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct FxBuildHasher;

struct FxHasher(u64);

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FxHasher(0)
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 锁中毒统一映射（T2 惯例：poison → Corruption 走错误分层，禁止 unwrap 锁）
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

/// 批 BZ（ADR-BZ1）：钉扎注册表 RwLock 中毒映射（同上 T2 惯例）
fn pin_read<T>(l: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>, StorageError> {
    l.read()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

fn pin_write<T>(l: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>, StorageError> {
    l.write()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

/// 批 BZ（ADR-BZ1）：快照钉扎注册表容量上限（fail-closed——钉扎泄露防线；
/// 钉扎持有旧快照 Arc 引用，泄露 = 内存保留旧代索引，上限兜底 + pinnedCount
/// 指标 + 文档生命周期纪律，spec §7 风险表）
pub const MAX_PINNED_SNAPSHOTS: usize = 128;

/// 批 BZ（ADR-BZ1）：快照钉扎注册表——票 id → (钉扎的快照 Arc, 票证)。
/// 进程内局部状态（S2/S3 不变量：重启空态启动，丢失 = 410 引导重钉，语义不破）。
/// 并发纪律：注册表 RwLock 独立成段——锁内只做 map 增删查（O(1)），不取
/// 任何既有锁（写门/commit_lock/committed RwLock/store RwLock 序不交），
/// 默认路径不新增 root 锁。可信 root-tracking 路径先拿原 root admission
/// 再拿 pin 锁；release 在 pin 锁外 Drop 原 lease（退役 try_lock，不阻塞）。
/// feature IO 的原 commit 串行锁先于上述两者；collector 不拿 commit 锁。
struct PinRegistry {
    /// 下一票 id（进程内单调，从 1 起——0 永不颁发，装配层零值非法哨兵）
    next_id: u64,
    map: HashMap<u64, (Arc<Snapshot>, SnapshotTicket)>,
    root_leases: HashMap<u64, crate::tx::mvcc::SnapshotRootLease>,
}

/// superblock 魔数与格式版本（v2：双槽代际，body 插入 generation u64；
/// v3：批 B T6 页数 5→9（+ifa_out/ifa_in/edge_page/vertex_offset）；
/// v4：批 Q2 T1 / ADR-Q2-1（Debt #66）——字面量描述子帧化（dt/lang/dir 保真）+
/// TAG_TRIPLE_TERM 启用；hash 输入语义变更，v3 目录显式断代拒绝不静默误读。
/// **v5：批 CE Wave 2a（P3 #15，ADR-009 兑现 + ADR-CE8）——triple term 56B
/// 外置表（tt.dat）+ reifier 反查索引（rix.dat）成为 disk 权威解码路径，
/// T 帧退役；v4 目录正常打开 fail-closed 拒开（同前代断代纪律），迁移经
/// `open_legacy_v4_readonly` 只读臂 + `rena migrate` 整目录离线重写**）
use crate::dataset::TenantId;

const SUPER_MAGIC: &[u8; 4] = b"RENA";
/// `v7` 历史基准格式号（PITR/只读/migrate 护栏——严禁与 `SUPER_FMT_VERSION = 8` 混用）
pub(crate) const SUPER_FMT_VERSION_V7: u32 = crate::v8::SUPER_FMT_VERSION_V7;
/// `v8` 统一压缩权威 LSM 引擎 + `RMNF v1` Manifest 格式版本（96B 双槽超块）
const SUPER_FMT_VERSION: u32 = crate::v8::SUPER_FMT_VERSION_V8;
/// v4 legacy 读面版本号（migrate 只读臂校验用——ADR-CE4）
const SUPER_FMT_VERSION_LEGACY_V4: u32 = 4;
const SUPERBLOCK_BODY_V7_LEN: usize = 72;

const CKPT_INTENT_FILE: &str = "ckpt.intent";
const CKPT_INTENT_TMP_FILE: &str = "ckpt.intent.tmp";
const CKPT_INTENT_MAGIC: &[u8; 4] = b"RCKP";
const CKPT_INTENT_SIZE: usize = 76;

static NEXT_DATASET_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CkptIntent {
    prev_gen: u64,
    new_gen: u64,
    prev_last_ckpt: u64,
    new_last_ckpt: u64,
    new_counts: [u32; 9],
}

impl CkptIntent {
    fn encode(&self) -> [u8; CKPT_INTENT_SIZE] {
        let mut buf = [0u8; CKPT_INTENT_SIZE];
        buf[0..4].copy_from_slice(CKPT_INTENT_MAGIC);
        buf[4..12].copy_from_slice(&self.prev_gen.to_le_bytes());
        buf[12..20].copy_from_slice(&self.new_gen.to_le_bytes());
        buf[20..28].copy_from_slice(&self.prev_last_ckpt.to_le_bytes());
        buf[28..36].copy_from_slice(&self.new_last_ckpt.to_le_bytes());
        for (i, c) in self.new_counts.iter().enumerate() {
            let off = 36 + i * 4;
            buf[off..off + 4].copy_from_slice(&c.to_le_bytes());
        }
        let crc = crc32fast::hash(&buf[..72]);
        buf[72..76].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn decode(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() != CKPT_INTENT_SIZE {
            return Err(StorageError::Corruption(format!(
                "ckpt.intent 长度非法：期望 {CKPT_INTENT_SIZE}B，实得 {}B",
                bytes.len()
            )));
        }
        if &bytes[0..4] != CKPT_INTENT_MAGIC {
            return Err(StorageError::Corruption("ckpt.intent magic 不匹配".into()));
        }
        let expected_crc = u32::from_le_bytes(bytes[72..76].try_into().unwrap());
        let actual_crc = crc32fast::hash(&bytes[..72]);
        if actual_crc != expected_crc {
            return Err(StorageError::Corruption("ckpt.intent CRC 校验失败".into()));
        }
        let mut new_counts = [0u32; 9];
        for (i, c) in new_counts.iter_mut().enumerate() {
            let off = 36 + i * 4;
            *c = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        }
        Ok(Self {
            prev_gen: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            new_gen: u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
            prev_last_ckpt: u64::from_le_bytes(bytes[20..28].try_into().unwrap()),
            new_last_ckpt: u64::from_le_bytes(bytes[28..36].try_into().unwrap()),
            new_counts,
        })
    }

    fn write_atomic(&self, dir: &Path) -> Result<(), StorageError> {
        use std::io::Write as _;
        let tmp_path = dir.join(CKPT_INTENT_TMP_FILE);
        let final_path = dir.join(CKPT_INTENT_FILE);
        let buf = self.encode();
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, &final_path)?;
        sync_dir(dir)?;
        Ok(())
    }
}

/// 九索引页文件名（影子写协议：<name>.tmp 为影子路径；
/// 批 B T6 扩 +ifa_out/ifa_in/edge_page/vertex_offset）
const INDEX_FILES: [&str; 10] = [
    "spo.dat",
    "pos.dat",
    "osp.dat",
    "gspo.dat",
    "gosp.dat",
    "ifa_out.dat",
    "ifa_in.dat",
    EDGE_PAGE_DAT,
    VERTEX_OFFSET_DAT,
    "graphs.dat",
];

const PERSISTENT_FILES: [&str; 15] = [
    "nodes.dat",
    "str_store.dat",
    "spo.dat",
    "pos.dat",
    "osp.dat",
    "gspo.dat",
    "gosp.dat",
    "graphs.dat",
    "ifa_out.dat",
    "ifa_in.dat",
    EDGE_PAGE_DAT,
    VERTEX_OFFSET_DAT,
    "tt.dat",
    "rix.dat",
    "wal.log",
];

/// rdf:reifies 谓语 IRI（批 CE Wave 2a：reifier 反查挂/摘触发判定单源）
const RDFS_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

/// 取需要落原文的变体的存储文本（与 node/mod.rs term_text 同规则；仅 str_key 为 Some
/// 时调用）：N/B = 裸文本；LITERAL_HASH/TRIPLE = 描述子帧（批 Q2 / ADR-Q2-1）
fn term_text(t: &Term) -> String {
    match t {
        Term::NamedNode(nn) => nn.0.clone(),
        Term::BlankNode(b) => b.clone(),
        _ => rena_rdf::encoded::frame_text(t),
    }
}

struct LegacyV7Stores {
    spo: PageStore,
    pos: PageStore,
    osp: PageStore,
    gspo: PageStore,
    gosp: PageStore,
    graphs: Option<PageStore>,
    ifa_out: PageStore,
    ifa_in: PageStore,
    ifa_store: IfaStore,
}

pub struct DiskDataset {
    dataset_instance_id: u64,
    pub(crate) tenant: u32,
    pub(crate) dir: PathBuf,
    /// 只读臂标记（legacy v4/v5/v6/v7 或 open_readonly*）——begin_write 与写盘操作拒止硬保证
    pub(crate) read_only: bool,
    /// Node 表（Arc 共享：DiskDataset/DiskGraph/DiskTx；内部 RwLock/Mutex 线程安全）
    pub(crate) nodes: Arc<NodeStore>,
    pub(crate) wal: Arc<Wal>,
    #[cfg(feature = "owned-io-fault-tests")]
    pub(crate) owned_commit_fault: Arc<OwnedCommitFaultState>,
    /// MVCC 核心：已提交快照（Arc 换指针）+ 单写者写门 + next/last_committed txid
    pub(crate) mvcc: Arc<MvccCore>,
    /// 已被"已提交 WAL DictEntry"覆盖的 TermId 集
    dict_logged: Arc<Mutex<HashSet<u64, FxBuildHasher>>>,
    /// C2：superblock 当前代际（open 时从最大合法槽载入，checkpoint 成功写槽后推进）
    pub(crate) super_gen: AtomicU64,
    /// 最近一次 checkpoint 落盘的 last_ckpt_txid（测试观测钩子用）
    pub(crate) last_ckpt: AtomicU64,
    /// `v7/v8` 分配水位下限（72B/96B 超块第 64..72B：PITR 恢复后防 txid 号洞复用）
    pub(crate) alloc_floor: AtomicU64,
    pub(crate) manifest_gen: AtomicU64,
    pub(crate) manifest_seq: AtomicU64,
    pub(crate) last_manifest_verify_ms: AtomicU64,
    pub(crate) fail_checkpoint_after_intent_renames: std::sync::atomic::AtomicUsize,
    /// `#150` 累计成功完成的 checkpoint 次数（只读观测，用于验证去惊群行为）
    pub(crate) checkpoint_count: AtomicU64,
    /// checkpoint 串行化：影子写协议不变量（正式文件至多领先 superblock 一代）
    /// 依赖同一时刻只有一个 checkpoint 在飞
    checkpoint_lock: Mutex<()>,
    /// `#150` 流水线 WAL 组提交器（纯叶锁 `group_commit_lock`，S3 可重建内存态）
    group_committer: Arc<WalGroupCommitter>,
    /// `#150` 有界写集环形缓冲（供 `TrackingGraph` 读模式集精确冲突复核，S3 可重建内存态）
    write_delta_ring: Arc<Mutex<WriteDeltaRing>>,
    pub(crate) superblock: PageStore,
    legacy_v7: Option<LegacyV7Stores>,
    /// 批 BZ（ADR-BZ1）：快照钉扎注册表（进程内局部，重启空态——S3 不变量）
    pin_registry: Arc<RwLock<PinRegistry>>,
    pub(crate) opts: DiskOptions,
    pub(crate) active_cold_read_mode: ColdReadMode,
    pub(crate) cold_counters: Arc<ColdRuntimeCounters>,
    pub(crate) cold_seq: Arc<AtomicU64>,
    pub(crate) freeze_lock: Arc<Mutex<()>>,
}

/// `#150`/`#151` 写门外自包含预编码删除项
struct PreparedDelete {
    g: Option<PreencodedTerm>,
    s: PreencodedTerm,
    p: PreencodedTerm,
    o: PreencodedTerm,
    s_term: Term,
    o_term: Term,
    rix_tt_hash: Option<u128>,
}

/// `#150`/`#151` 写门外自包含预编码插入项（不依赖外部 `&[Quad]` 切片）
struct PreparedInsert {
    g: Option<(PreencodedTerm, String)>,
    s: PreencodedTerm,
    s_term: Term,
    p: PreencodedTerm,
    p_iri: String,
    o: PreencodedTerm,
    o_term: Term,
    rix_tt_hash: Option<u128>,
}

struct DiskPreparedEdits {
    dataset_instance_id: u64,
    tenant: u32,
    storage_format: u32,
    graph_target: GraphTarget,
    fixed_graph: Option<(PreencodedTerm, String)>,
    deletes: Vec<PreparedDelete>,
    inserts: Vec<PreparedInsert>,
}

impl DiskDataset {
    fn prepare_disk_batch(
        &self,
        target_graph: GraphTarget,
        deletes: &[Quad],
        inserts: &[Quad],
    ) -> Result<PreparedWriteBatch, StorageError> {
        fn preencode_nn<'a>(
            nodes: &NodeStore,
            iri_cache: &mut Option<HashMap<&'a str, PreencodedTerm, FxBuildHasher>>,
            iri: &'a str,
        ) -> Result<PreencodedTerm, StorageError> {
            if let Some(cache) = iri_cache.as_mut() {
                if let Some(hit) = cache.get(iri) {
                    return Ok(hit.clone());
                }
                let pre = nodes.preencode_named_node(iri)?;
                if cache.len() < 65_536 {
                    cache.insert(iri, pre.clone());
                }
                return Ok(pre);
            }
            nodes.preencode_named_node(iri)
        }

        let snap = self.mvcc.snapshot()?;
        let mut iri_cache: Option<HashMap<&str, PreencodedTerm, FxBuildHasher>> =
            (deletes.len() + inserts.len() > 4).then(|| HashMap::with_hasher(FxBuildHasher));

        let preserve_quad_graph = matches!(target_graph, GraphTarget::PreserveQuadGraph);
        let fixed_graph = match &target_graph {
            GraphTarget::Fixed(Some(nn)) => Some((
                preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                nn.0.clone(),
            )),
            GraphTarget::Fixed(None) | GraphTarget::PreserveQuadGraph => None,
        };

        let mut prep_deletes = Vec::with_capacity(deletes.len());
        for q in deletes {
            let g = if !preserve_quad_graph {
                None
            } else {
                match &q.g {
                    Some(gn) => Some(preencode_nn(&self.nodes, &mut iri_cache, &gn.0)?),
                    None => None,
                }
            };
            let s = match &q.s {
                Term::NamedNode(nn) => preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                other => self.nodes.preencode_term(other)?,
            };
            let p = preencode_nn(&self.nodes, &mut iri_cache, &q.p.0)?;
            let o = match &q.o {
                Term::NamedNode(nn) => preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                other => self.nodes.preencode_term(other)?,
            };
            let rix_tt_hash = if q.p.0 == RDFS_REIFIES && matches!(q.o, Term::Triple(_)) {
                Some(o.enc.payload_hash())
            } else {
                None
            };
            prep_deletes.push(PreparedDelete {
                g,
                s,
                p,
                o,
                s_term: q.s.clone(),
                o_term: q.o.clone(),
                rix_tt_hash,
            });
        }

        let mut prep_inserts = Vec::with_capacity(inserts.len());
        let mut last_subj: Option<(&Term, PreencodedTerm)> = None;
        for q in inserts {
            let g = if !preserve_quad_graph {
                None
            } else {
                match &q.g {
                    Some(gn) => Some((
                        preencode_nn(&self.nodes, &mut iri_cache, &gn.0)?,
                        gn.0.clone(),
                    )),
                    None => None,
                }
            };
            let s = if let Some((prev_s, prev_pre)) = &last_subj {
                if *prev_s == &q.s {
                    prev_pre.clone()
                } else {
                    let pre = match &q.s {
                        Term::NamedNode(nn) => preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                        other => self.nodes.preencode_term(other)?,
                    };
                    last_subj = Some((&q.s, pre.clone()));
                    pre
                }
            } else {
                let pre = match &q.s {
                    Term::NamedNode(nn) => preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                    other => self.nodes.preencode_term(other)?,
                };
                last_subj = Some((&q.s, pre.clone()));
                pre
            };
            let p = preencode_nn(&self.nodes, &mut iri_cache, &q.p.0)?;
            let o = match &q.o {
                Term::NamedNode(nn) => preencode_nn(&self.nodes, &mut iri_cache, &nn.0)?,
                other => self.nodes.preencode_term(other)?,
            };
            let rix_tt_hash = if q.p.0 == RDFS_REIFIES && matches!(q.o, Term::Triple(_)) {
                Some(o.enc.payload_hash())
            } else {
                None
            };
            prep_inserts.push(PreparedInsert {
                g,
                s,
                s_term: q.s.clone(),
                p,
                p_iri: q.p.0.clone(),
                o,
                o_term: q.o.clone(),
                rix_tt_hash,
            });
        }

        Ok(PreparedWriteBatch {
            inner: Some(Box::new(DiskPreparedEdits {
                dataset_instance_id: self.dataset_instance_id,
                tenant: self.tenant,
                storage_format: snap.storage_format,
                graph_target: target_graph,
                fixed_graph,
                deletes: prep_deletes,
                inserts: prep_inserts,
            })),
        })
    }
}

/// 批 BP：WAL 积压阈值（提交事务数）——超过即触发 checkpoint。定标：
/// 定向复测实测 1,800 提交未 checkpoint → 重启重放 18.4s（线性
/// 于积压量）；2,000 档触发影子写把重放截回秒级，写路径多付一次 ~0.3s
/// 影子写（占比 <0.02%）
pub const WAL_CHECKPOINT_TX_THRESHOLD: u64 = 2_000;

/// `#150` 组提交单批上限（事务数 / 连续缓冲字节数），兼顾吞吐与尾延迟
const MAX_GROUP_COMMIT_BATCH: usize = 128;
const MAX_GROUP_COMMIT_BYTES: usize = 16 * 1024 * 1024;
/// `#150` 写集环形缓冲容量与单事务最大跟踪 quad 数（总上界 < 1 MiB，S3 内存可重建态）
const WRITE_DELTA_RING_CAP: usize = 512;
const WRITE_DELTA_MAX_QUADS: usize = 64;

struct GroupCommitItem {
    txid: u64,
    wal_buf: Vec<u8>,
    next_snap: Arc<Snapshot>,
    ops: Arc<[(bool, QuadRec)]>,
    graph_states: HashMap<u64, bool>,
    rix_ops: Vec<(u128, u64, u64, bool)>,
    logged_ids: Vec<u64>,
}

struct GroupCommitState {
    queue: VecDeque<GroupCommitItem>,
    leader_active: bool,
    durable_txid: u64,
    poisoned_error: Option<String>,
}

/// `#150` 纯同步 Leader-Follower WAL 组提交器（叶锁：持锁期间永不获取其他锁或执行 I/O）
struct WalGroupCommitter {
    state: Mutex<GroupCommitState>,
    cv: std::sync::Condvar,
}

impl WalGroupCommitter {
    fn new(initial_durable_txid: u64) -> Self {
        Self {
            state: Mutex::new(GroupCommitState {
                queue: VecDeque::new(),
                leader_active: false,
                durable_txid: initial_durable_txid,
                poisoned_error: None,
            }),
            cv: std::sync::Condvar::new(),
        }
    }

    /// 写门内入队：返回 `true` 表示当前线程当选 Leader（单并发 0µs 立即刷盘）。
    fn enqueue(&self, item: GroupCommitItem) -> Result<bool, StorageError> {
        let mut st = lock(&self.state)?;
        if let Some(err) = &st.poisoned_error {
            return Err(StorageError::Corruption(err.clone()));
        }
        st.queue.push_back(item);
        if !st.leader_active {
            st.leader_active = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 释门后执行组提交刷盘或等待所属批次落盘并发布。
    #[allow(clippy::too_many_arguments)]
    fn flush_or_wait(
        &self,
        my_txid: u64,
        initially_leader: bool,
        wal: &Wal,
        mvcc: &MvccCore,
        nodes: &NodeStore,
        dict_logged: &Mutex<HashSet<u64, FxBuildHasher>>,
        dict_logged_max_entries: usize,
    ) -> Result<(), StorageError> {
        let mut am_leader = initially_leader;
        loop {
            if am_leader {
                // RAII 防御：若 Leader 路径异常 unwind，确保释放 leader_active 并毒化唤醒全部 Follower
                struct LeaderGuard<'a> {
                    committer: &'a WalGroupCommitter,
                    wal: &'a Wal,
                    armed: bool,
                }
                impl Drop for LeaderGuard<'_> {
                    fn drop(&mut self) {
                        if self.armed {
                            self.wal.mark_recovery_required();
                            if let Ok(mut st) = self.committer.state.lock() {
                                st.poisoned_error =
                                    Some("WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE".into());
                                st.queue.clear();
                                st.leader_active = false;
                                self.committer.cv.notify_all();
                            }
                        }
                    }
                }
                let mut leader_guard = LeaderGuard {
                    committer: self,
                    wal,
                    armed: true,
                };

                let _commit_guard = mvcc.lock_commit()?;
                let batch: Vec<GroupCommitItem> = {
                    let mut st = lock(&self.state)?;
                    if let Some(err) = &st.poisoned_error {
                        let code = err.clone();
                        st.queue.clear();
                        st.leader_active = false;
                        self.cv.notify_all();
                        leader_guard.armed = false;
                        return Err(StorageError::Corruption(code));
                    }
                    let mut drained =
                        Vec::with_capacity(st.queue.len().min(MAX_GROUP_COMMIT_BATCH));
                    let mut total_bytes = 0usize;
                    while let Some(front) = st.queue.front() {
                        if !drained.is_empty()
                            && (drained.len() >= MAX_GROUP_COMMIT_BATCH
                                || total_bytes.saturating_add(front.wal_buf.len())
                                    > MAX_GROUP_COMMIT_BYTES)
                        {
                            break;
                        }
                        total_bytes = total_bytes.saturating_add(front.wal_buf.len());
                        if let Some(item) = st.queue.pop_front() {
                            drained.push(item);
                        }
                    }
                    drained
                };

                let flush_res: Result<u64, StorageError> = if batch.is_empty() {
                    Ok(0)
                } else {
                    flush_group_batch(
                        &batch,
                        wal,
                        mvcc,
                        nodes,
                        dict_logged,
                        dict_logged_max_entries,
                    )
                };

                let mut st = lock(&self.state)?;
                match flush_res {
                    Ok(last_txid) => {
                        if last_txid > st.durable_txid {
                            st.durable_txid = last_txid;
                        }
                        let my_done = my_txid <= st.durable_txid;
                        if !my_done && !st.queue.is_empty() {
                            leader_guard.armed = false;
                            drop(st);
                            drop(_commit_guard);
                            continue;
                        }
                        st.leader_active = false;
                        self.cv.notify_all();
                        leader_guard.armed = false;
                        if my_done {
                            return Ok(());
                        }
                        am_leader = false;
                    }
                    Err(err) => {
                        wal.mark_recovery_required();
                        st.poisoned_error =
                            Some("WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE".into());
                        st.queue.clear();
                        st.leader_active = false;
                        self.cv.notify_all();
                        leader_guard.armed = false;
                        return Err(err);
                    }
                }
            } else {
                let mut st = lock(&self.state)?;
                loop {
                    if let Some(err) = &st.poisoned_error {
                        return Err(StorageError::Corruption(err.clone()));
                    }
                    if my_txid <= st.durable_txid {
                        return Ok(());
                    }
                    if !st.leader_active {
                        st.leader_active = true;
                        am_leader = true;
                        break;
                    }
                    st = self
                        .cv
                        .wait(st)
                        .map_err(|_| StorageError::Corruption("lock poisoned".into()))?;
                }
            }
        }
    }
}

fn extend_dict_logged_set(set: &mut HashSet<u64, FxBuildHasher>, ids: &[u64], max_entries: usize) {
    if max_entries == 0 {
        if !set.is_empty() || set.capacity() > 0 {
            set.clear();
            set.shrink_to(0);
        }
        return;
    }
    if ids.is_empty() {
        return;
    }
    if set.len().saturating_add(ids.len()) > max_entries {
        set.clear();
        set.shrink_to(max_entries.min(4096));
    }
    let tail = if ids.len() > max_entries {
        &ids[ids.len() - max_entries..]
    } else {
        ids
    };
    set.extend(tail.iter().copied());
}

fn record_dict_logged_bounded(
    dict_logged: &Mutex<HashSet<u64, FxBuildHasher>>,
    ids: &[u64],
    max_entries: usize,
) -> Result<(), StorageError> {
    let mut set = lock(dict_logged)?;
    extend_dict_logged_set(&mut set, ids, max_entries);
    Ok(())
}

/// 组提交批落盘核心（仅由持 `commit_lock` 的 Leader 调用）：
/// ① 单次连续 `write_raw_buffer`（`k == 1` 零拷贝）→ ② 单次 `Wal::sync()` →
/// ③ 按 `txid` 序应用 `rix_ops` + `sync_tt_rix()` → ④ 并入 `dict_logged` + `flush_str_store_buf()` →
/// ⑤ 单次原子发布 `committed` 快照与 `last_committed_txid` → ⑥ 解除 `WalPublicationGuard`。
fn flush_group_batch(
    batch: &[GroupCommitItem],
    wal: &Wal,
    mvcc: &MvccCore,
    nodes: &NodeStore,
    dict_logged: &Mutex<HashSet<u64, FxBuildHasher>>,
    dict_logged_max_entries: usize,
) -> Result<u64, StorageError> {
    wal.require_recovered()?;
    let mut publication = WalPublicationGuard::new(wal);
    if batch.len() == 1 {
        wal.write_raw_buffer(&batch[0].wal_buf)?;
    } else {
        let total: usize = batch.iter().map(|it| it.wal_buf.len()).sum();
        let mut combined = Vec::with_capacity(total);
        for it in batch {
            combined.extend_from_slice(&it.wal_buf);
        }
        wal.write_raw_buffer(&combined)?;
    }
    wal.sync()?;

    for it in batch {
        for &(tt_hash, reifier_id, graph_id, attach) in &it.rix_ops {
            nodes.rix_append_v7(RixOpV7 {
                attach,
                tt_hash,
                reifier_id,
                graph_id,
            })?;
        }
    }
    nodes.sync_tt_rix()?;

    let mut has_logged_ids = false;
    {
        let mut logged = lock(dict_logged)?;
        for it in batch {
            if !it.logged_ids.is_empty() {
                has_logged_ids = true;
                extend_dict_logged_set(&mut logged, &it.logged_ids, dict_logged_max_entries);
            }
        }
    }
    if has_logged_ids {
        nodes.flush_str_store_buf()?;
    }

    let last = batch
        .last()
        .ok_or_else(|| StorageError::Corruption("empty group commit batch".into()))?;
    mvcc.publish_prepared_or_rebased(
        Arc::clone(&last.next_snap),
        &last.next_snap,
        batch.len() as u64,
        last.txid,
        |rebased| {
            for it in batch {
                apply_tx_to_snapshot(rebased, &it.ops, &it.graph_states, it.txid, &it.rix_ops)?;
                rebased.record_cold_rebase_tx(it.txid, Arc::clone(&it.ops));
                rebased.version += 1;
                rebased.last_txid = rebased.last_txid.max(it.txid);
            }
            Ok(())
        },
    )?;
    publication.complete();
    Ok(last.txid)
}

fn encode_tx_wal_buffer(
    txid: u64,
    new_terms: &[WalOp],
    ops: &[(bool, QuadRec)],
    graph_states: &HashMap<u64, bool>,
) -> Result<Vec<u8>, StorageError> {
    let est_bytes = new_terms.len() * 96 + ops.len() * 28 + graph_states.len() * 24 + 64;
    let mut wal_buf = Vec::with_capacity(est_bytes);
    for op in new_terms {
        Wal::encode_op_into(txid, op, &mut wal_buf)?;
    }
    let mut run_buf: Vec<QuadRec> = Vec::new();
    let mut run_start = 0usize;
    while run_start < ops.len() {
        let is_insert = ops[run_start].0;
        let mut run_end = run_start + 1;
        while run_end < ops.len() && ops[run_end].0 == is_insert {
            run_end += 1;
        }
        run_buf.clear();
        run_buf.extend(ops[run_start..run_end].iter().map(|&(_, r)| r));
        Wal::encode_quad_slice_into(txid, is_insert, &run_buf, &mut wal_buf);
        run_start = run_end;
    }
    for (&graph, &exists) in graph_states {
        Wal::encode_op_into(txid, &WalOp::GraphState { graph, exists }, &mut wal_buf)?;
    }
    Wal::encode_op_into(txid, &WalOp::Commit, &mut wal_buf)?;
    Ok(wal_buf)
}

pub(crate) fn apply_rix_ops_to_snapshot(
    snap: &mut Snapshot,
    rix_ops: &[(u128, u64, u64, bool)],
) -> Result<(), StorageError> {
    for &(tt_hash, reifier_id, graph_id, attach) in rix_ops {
        if attach {
            snap.reifier_ix.try_insert(tt_hash, reifier_id, graph_id)?;
        } else {
            snap.reifier_ix.try_remove(tt_hash, reifier_id, graph_id)?;
        }
    }
    Ok(())
}

fn validate_term_ref(nodes: &NodeStore, id: u64, role: &str) -> Result<(), StorageError> {
    if is_inline_term_id(id) {
        if decode_inline_term_id(id).is_ok() {
            return Ok(());
        }
        return Err(StorageError::Corruption(format!(
            "Stage C/E {role} 引用无效内联标量 TermId {id:#x}"
        )));
    }
    if nodes.is_live_dict_id(id)? {
        return Ok(());
    }
    Err(StorageError::Corruption(format!(
        "Stage C/E {role} 引用无效或已墓碑化字典 TermId {id:#x}"
    )))
}

pub(crate) fn validate_snapshot_references(
    nodes: &NodeStore,
    default_ix: &TripleIndex,
    named_ix: &GraphIndexes,
    named_registry: &im::OrdSet<u64>,
    reifier_ix: &crate::node::rdf12_cold::TieredReifierIndex,
) -> Result<(), StorageError> {
    for r_res in default_ix.try_iter_spo() {
        let r = r_res?;
        let p_ord = u32::try_from(r.b).map_err(|_| {
            StorageError::Corruption(format!(
                "Stage C default_ix predicate ordinal {} overflow",
                r.b
            ))
        })?;
        validate_term_ref(nodes, r.a, "default_ix.s")?;
        if !nodes.is_live_dict_ordinal(p_ord)? {
            return Err(StorageError::Corruption(format!(
                "Stage C default_ix.p ordinal {p_ord} 无效或已墓碑化"
            )));
        }
        validate_term_ref(nodes, r.c, "default_ix.o")?;
    }
    for r_res in named_ix.try_iter_gspo() {
        let r = r_res?;
        let p_ord = u32::try_from(r.b).map_err(|_| {
            StorageError::Corruption(format!(
                "Stage C named_ix predicate ordinal {} overflow",
                r.b
            ))
        })?;
        if !nodes.is_live_dict_id(r.g)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_ix.g {:#x} 无效或已墓碑化",
                r.g
            )));
        }
        validate_term_ref(nodes, r.a, "named_ix.s")?;
        if !nodes.is_live_dict_ordinal(p_ord)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_ix.p ordinal {p_ord} 无效或已墓碑化"
            )));
        }
        validate_term_ref(nodes, r.c, "named_ix.o")?;
    }
    for &g in named_registry.iter() {
        if !nodes.is_live_dict_id(g)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_registry graph {g:#x} 无效或已墓碑化"
            )));
        }
    }
    for r_res in reifier_ix.try_iter_all()? {
        let (tt_hash, reifier_id, graph_id) = r_res?;
        if !nodes.is_live_dict_id(reifier_id)? {
            return Err(StorageError::Corruption(format!(
                "Stage C reifier_ix({tt_hash:#x}) reifier {reifier_id:#x} 无效或已墓碑化"
            )));
        }
        if graph_id != DEFAULT_GRAPH && !nodes.is_live_dict_id(graph_id)? {
            return Err(StorageError::Corruption(format!(
                "Stage C reifier_ix({tt_hash:#x}) graph {graph_id:#x} 无效或已墓碑化"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_delta_references(
    nodes: &NodeStore,
    ops: &[(bool, QuadRec)],
    graph_states: &HashMap<u64, bool>,
) -> Result<(), StorageError> {
    for &(is_insert, (g, s, p_ord, o)) in ops {
        if !is_insert {
            continue;
        }
        if g != DEFAULT_GRAPH && !nodes.is_live_dict_id(g)? {
            return Err(StorageError::Corruption(format!(
                "Stage E delta graph {g:#x} 无效或已墓碑化"
            )));
        }
        validate_term_ref(nodes, s, "delta.s")?;
        if !nodes.is_live_dict_ordinal(p_ord)? {
            return Err(StorageError::Corruption(format!(
                "Stage E delta predicate ordinal {p_ord} 无效或已墓碑化"
            )));
        }
        validate_term_ref(nodes, o, "delta.o")?;
    }
    for (&graph, &exists) in graph_states {
        if exists && !nodes.is_live_dict_id(graph)? {
            return Err(StorageError::Corruption(format!(
                "Stage E graph_state {graph:#x} 无效或已墓碑化"
            )));
        }
    }
    Ok(())
}

fn apply_tx_to_snapshot(
    snap: &mut Snapshot,
    ops: &[(bool, QuadRec)],
    graph_states: &HashMap<u64, bool>,
    txid: u64,
    rix_ops: &[(u128, u64, u64, bool)],
) -> Result<(), StorageError> {
    let mut default_ops: Vec<(bool, u64, u32, u64)> = Vec::new();
    let mut named_ops: Vec<(bool, u64, u64, u32, u64)> = Vec::new();
    let mut has_default_del = false;
    let mut has_named_del = false;
    for &(is_insert, (g, s, p, o)) in ops {
        if txid > 0 {
            snap.graph_generations.insert(g, txid);
        }
        if g == DEFAULT_GRAPH {
            if !is_insert {
                has_default_del = true;
            }
            default_ops.push((is_insert, s, p, o));
        } else {
            if !is_insert {
                has_named_del = true;
            }
            named_ops.push((is_insert, g, s, p, o));
        }
    }
    if !default_ops.is_empty() {
        crate::ifa::apply_default_ix_ops_with_ifa(
            &mut snap.default_ix,
            &mut snap.ifa,
            snap.enable_ifa,
            &default_ops,
            !has_default_del,
        )?;
    }
    if !named_ops.is_empty() {
        snap.named_ix.try_apply_batch(&named_ops, !has_named_del)?;
    }
    for (&graph, &exists) in graph_states {
        let changed = if exists {
            snap.named_registry.insert(graph).is_none()
        } else {
            snap.named_registry.remove(&graph).is_some()
        };
        if txid > 0 && changed {
            snap.graph_generations.insert(graph, txid);
        }
    }
    apply_rix_ops_to_snapshot(snap, rix_ops)?;
    Ok(())
}

struct WriteDeltaEntry {
    txid: u64,
    full_invalidation: bool,
    touched_graph_directory: bool,
    quads: Vec<QuadRec>,
}

/// `#150` 有界写集环形缓冲：用于无漏报验证 `since_txid` 之后是否有任何写入命中 `ReadPatternSet`
struct WriteDeltaRing {
    floor_txid: u64,
    entries: VecDeque<WriteDeltaEntry>,
}

impl WriteDeltaRing {
    fn new(initial_txid: u64) -> Self {
        Self {
            floor_txid: initial_txid,
            entries: VecDeque::with_capacity(64),
        }
    }

    fn push_entry(&mut self, entry: WriteDeltaEntry) {
        if self.entries.len() >= WRITE_DELTA_RING_CAP {
            if let Some(evicted) = self.entries.pop_front() {
                if evicted.txid > self.floor_txid {
                    self.floor_txid = evicted.txid;
                }
            }
        }
        self.entries.push_back(entry);
    }

    fn record_tx(
        &mut self,
        txid: u64,
        ops: &[(bool, QuadRec)],
        graph_states: &HashMap<u64, bool>,
        base_named_registry: &im::OrdSet<u64>,
    ) {
        let mut touched_dir = false;
        let mut has_drop = false;
        for (&g, &exists) in graph_states {
            if !exists {
                touched_dir = true;
                has_drop = true;
            } else if !base_named_registry.contains(&g) {
                touched_dir = true;
            }
        }
        if has_drop || ops.len() > WRITE_DELTA_MAX_QUADS {
            self.push_entry(WriteDeltaEntry {
                txid,
                full_invalidation: true,
                touched_graph_directory: true,
                quads: Vec::new(),
            });
            return;
        }
        let quads: Vec<QuadRec> = ops.iter().map(|&(_, r)| r).collect();
        self.push_entry(WriteDeltaEntry {
            txid,
            full_invalidation: false,
            touched_graph_directory: touched_dir,
            quads,
        });
    }

    fn record_full_invalidation(&mut self, txid: u64) {
        self.push_entry(WriteDeltaEntry {
            txid,
            full_invalidation: true,
            touched_graph_directory: true,
            quads: Vec::new(),
        });
    }

    fn has_conflict_since(&self, since_txid: u64, read_set: &ReadPatternSet) -> bool {
        let (patterns, read_dir) = match read_set {
            ReadPatternSet::Unbounded => return true,
            ReadPatternSet::Bounded {
                patterns,
                read_graph_directory,
            } => (patterns, *read_graph_directory),
        };
        if since_txid < self.floor_txid {
            return true;
        }
        for entry in &self.entries {
            if entry.txid <= since_txid {
                continue;
            }
            if entry.full_invalidation {
                return true;
            }
            if read_dir && entry.touched_graph_directory {
                return true;
            }
            for &(g, s, p_ord, o) in &entry.quads {
                for pat in patterns {
                    if pat.matches_quad(g, s, p_ord, o) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

impl DiskDataset {
    /// Explicit offline v5 copy migration. The source is never checkpointed or
    /// rewritten; the target must not exist. Lost historical empty graph identities
    /// remain unknown, recorded persistently as incomplete inventory provenance.
    pub fn copy_legacy_v5_to(&self, target: &Path) -> Result<(), StorageError> {
        self.copy_legacy_to(target)
    }
    pub fn copy_legacy_to(&self, target: &Path) -> Result<(), StorageError> {
        let source = self.mvcc.snapshot()?;
        if self.dir.join("raft").exists() {
            return Err(StorageError::Corruption(
                "copy_legacy_to 禁止直接迁移含 raft/ 的集群目录，请改用 migrate_quiesced_v6_cluster_dir"
                    .into(),
            ));
        }
        if !matches!(source.storage_format, 4..=7) || target.exists() {
            return Err(StorageError::Corruption(
                "legacy migration requires a v4/v5/v6/v7 source and absent target directory".into(),
            ));
        }
        let view = self.default_graph()?;
        let source_quads = view.strict_quads_for_migration()?;
        let destination = Self::open(target, self.tenant)?;
        let preserve_complete = source.storage_format >= 6 && source.inventory_complete;
        if !preserve_complete {
            // Establish provenance durably while the new target is still empty and
            // unpublished; later ordinary transactions preserve it across WAL replay.
            destination
                .mvcc
                .commit_apply(0, |snap| snap.inventory_complete = false)?;
            destination.checkpoint()?;
        }
        let graph_names: Vec<NamedNode> = if preserve_complete {
            view.complete_named_graphs(usize::MAX)?
        } else {
            view.named_graphs().collect()
        };
        let mut tx = destination.begin_write()?;
        for graph in graph_names {
            tx.create_graph(&graph)?;
        }
        for q in &source_quads {
            tx.insert(q)?;
        }
        tx.commit()?;
        destination.checkpoint()?;
        let copied = destination.default_graph()?;
        let before: HashSet<_> = source_quads.into_iter().collect();
        let after: HashSet<_> = copied.strict_quads_for_migration()?.into_iter().collect();
        if before != after {
            return Err(StorageError::Corruption(
                "migration physical quad parity mismatch".into(),
            ));
        }
        let meta = self.dir.join("rena-dataset.json");
        if meta.exists() {
            std::fs::copy(meta, target.join("rena-dataset.json"))?;
        }
        Ok(())
    }

    /// 零写盘只读探测目录的 `storage_format`（不创建目录，不改任何文件）
    pub fn probe_storage_format_readonly(
        dir: &Path,
        tenant: u32,
    ) -> Result<Option<u32>, StorageError> {
        if !dir.join("superblock.dat").exists() {
            return Ok(None);
        }
        existing_storage_format(dir, tenant).map(Some)
    }

    /// `#194` 只读打开 `v7` legacy 数据目录（兼容旧版 `v7` 只读查看/迁移）
    pub fn open_legacy_v7_readonly(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_legacy_v7_readonly_with_options(dir, tenant, DiskOptions::default())
    }

    pub fn open_legacy_v7_readonly_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        if existing_storage_format(dir, tenant)? != SUPER_FMT_VERSION_V7 {
            return Err(StorageError::Corruption("expected legacy v7 source".into()));
        }
        Self::open_internal(dir, tenant, false, true, false, opts)
    }

    /// 严格只读打开任意受支持世代（`v4..=v8`）的数据目录（零创建目录、零落盘自愈、零 HNSW `.tmp`）
    pub fn open_readonly(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_readonly_with_options(dir, tenant, DiskOptions::default())
    }

    pub fn open_readonly_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        let fmt = existing_storage_format(dir, tenant)?;
        Self::open_internal(dir, tenant, fmt == 4, true, false, opts)
    }

    /// v6 只读臂（兼容旧版 `v6` 离线查看/迁移）
    pub fn open_legacy_v6_readonly(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_legacy_v6_readonly_with_options(dir, tenant, DiskOptions::default())
    }

    pub fn open_legacy_v6_readonly_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        if existing_storage_format(dir, tenant)? != 6 {
            return Err(StorageError::Corruption("expected legacy v6 source".into()));
        }
        Self::open_internal(dir, tenant, false, true, false, opts)
    }

    /// 打开或创建数据目录（默认配置：`dict_cache = 64 MiB`, `page_cache = 16 MiB`, `enable_ifa = true`）
    pub fn open(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_with_options(dir, tenant, DiskOptions::default())
    }

    /// 带显式内存/IFA 配置打开数据目录（`#148` RENA-STORE-09）
    pub fn open_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        Self::open_internal(dir, tenant, false, false, false, opts)
    }

    /// v5 只读臂（仅供 `rena migrate` 消费）
    pub fn open_legacy_v5_readonly(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_legacy_v5_readonly_with_options(dir, tenant, DiskOptions::default())
    }

    pub fn open_legacy_v5_readonly_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        if existing_storage_format(dir, tenant)? != 5 {
            return Err(StorageError::Corruption("expected legacy v5 source".into()));
        }
        Self::open_internal(dir, tenant, false, true, false, opts)
    }

    pub fn open_legacy_v4_readonly(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_legacy_v4_readonly_with_options(dir, tenant, DiskOptions::default())
    }

    pub fn open_legacy_v4_readonly_with_options(
        dir: &Path,
        tenant: u32,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        if existing_storage_format(dir, tenant)? != 4 {
            return Err(StorageError::Corruption("expected legacy v4 source".into()));
        }
        Self::open_internal(dir, tenant, true, true, false, opts)
    }

    /// Trusted Rust root tracking only, not a GC/delete/source capability.
    pub fn open_with_read_root_tracking(dir: &Path, tenant: u32) -> Result<Self, StorageError> {
        Self::open_internal(dir, tenant, false, false, true, DiskOptions::default())
    }

    /// 返回存储词典与页缓存诚实内存账本快照（M2）
    pub fn node_memory_stats(&self) -> Result<NodeMemoryStats, StorageError> {
        self.nodes.debug_memory_stats()
    }

    /// `#154` 返回冷热分层压缩引擎诚实内存与文件账本快照
    pub fn cold_memory_stats(&self) -> ColdMemoryStats {
        let Ok(snap) = self.mvcc.snapshot() else {
            return ColdMemoryStats::default();
        };
        crate::cold::collect_cold_memory_stats(
            &snap.default_ix.core,
            &snap.named_ix.core,
            self.opts.cold_tier_enabled,
            self.active_cold_read_mode,
            &self.cold_counters,
        )
    }

    /// 测试钩子：获取底层 `NodeStore` 句柄（用于故障注入、清缓存与 ABA 同步屏障测试）
    #[doc(hidden)]
    pub fn debug_nodes(&self) -> &Arc<NodeStore> {
        &self.nodes
    }

    /// 测试钩子：在 Phase 3 intent/正式文件改名完成后注入 N 次故障以验证重试零丢失
    #[doc(hidden)]
    pub fn debug_fail_checkpoint_after_intent_renames(&self, count: usize) {
        self.fail_checkpoint_after_intent_renames
            .store(count, Ordering::SeqCst);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn finish_v8_open(
        out: crate::v8::open::V8OpenOutput,
        dir: &Path,
        tenant: u32,
        read_only: bool,
        tracking: bool,
        opts: DiskOptions,
        active_cold_read_mode: ColdReadMode,
        cold_counters: Arc<ColdRuntimeCounters>,
    ) -> Result<Self, StorageError> {
        let next_txid = out
            .effective_alloc_floor
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("WAL_TRANSACTION_ID_EXHAUSTED".into()))?;
        let mut snap = Snapshot {
            named_registry: out.named_registry,
            inventory_complete: out.inventory_complete,
            storage_format: SUPER_FMT_VERSION,
            version: 0,
            last_txid: out.committed_txid,
            default_ix: out.default_ix,
            named_ix: out.named_ix,
            ifa: out.ifa,
            enable_ifa: opts.enable_ifa,
            graph_generations: out.graph_generations,
            reifier_ix: out.reifier_ix,
            cold_epoch: 0,
            cold_rebase_floor: 0,
            cold_rebase_log: im::Vector::new(),
        };
        if out.committed_txid > 0 {
            snap.cold_rebase_floor = out.committed_txid;
        }
        Ok(Self {
            dataset_instance_id: NEXT_DATASET_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            tenant,
            dir: dir.to_path_buf(),
            read_only,
            nodes: Arc::new(out.nodes),
            wal: Arc::new(out.wal),
            #[cfg(feature = "owned-io-fault-tests")]
            owned_commit_fault: Arc::new(OwnedCommitFaultState::default()),
            mvcc: Arc::new((if tracking {
                MvccCore::new_with_read_root_tracking
            } else {
                MvccCore::new
            })(snap, next_txid, out.committed_txid)),
            dict_logged: Arc::new(Mutex::new(HashSet::with_hasher(FxBuildHasher))),
            super_gen: AtomicU64::new(out.super_gen),
            last_ckpt: AtomicU64::new(out.base_txid),
            alloc_floor: AtomicU64::new(out.effective_alloc_floor),
            manifest_gen: AtomicU64::new(out.manifest_gen),
            manifest_seq: AtomicU64::new(out.manifest_seq),
            last_manifest_verify_ms: AtomicU64::new(out.manifest_verify_ms),
            fail_checkpoint_after_intent_renames: std::sync::atomic::AtomicUsize::new(0),
            checkpoint_count: AtomicU64::new(0),
            checkpoint_lock: Mutex::new(()),
            group_committer: Arc::new(WalGroupCommitter::new(out.committed_txid)),
            write_delta_ring: Arc::new(Mutex::new(WriteDeltaRing::new(out.committed_txid))),
            superblock: out.superblock,
            legacy_v7: None,
            pin_registry: Arc::new(RwLock::new(PinRegistry {
                next_id: 1,
                map: HashMap::new(),
                root_leases: HashMap::new(),
            })),
            opts,
            active_cold_read_mode,
            cold_counters,
            cold_seq: Arc::new(AtomicU64::new(out.init_cold_seq)),
            freeze_lock: Arc::new(Mutex::new(())),
        })
    }

    fn open_internal(
        dir: &Path,
        tenant: u32,
        legacy_v4: bool,
        read_only_req: bool,
        tracking: bool,
        opts: DiskOptions,
    ) -> Result<Self, StorageError> {
        let open_start = std::time::Instant::now();
        let active_cold_read_mode = opts.cold_read_mode.resolve_effective()?;
        match std::fs::symlink_metadata(dir.join(".managed-rdf-v6")) {
            Ok(_) => return Err(StorageError::Unsupported),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(StorageError::Io(error)),
        }
        if dir.join(".snap-install.manifest").exists() {
            return Err(StorageError::Corruption(
                "存在未收敛的 .snap-install.manifest（快照安装中断，须先恢复再打开）".into(),
            ));
        }
        if !read_only_req {
            std::fs::create_dir_all(dir)?;
        }
        let super_path = dir.join("superblock.dat");
        if !super_path.exists() {
            if read_only_req || legacy_v4 {
                return Err(StorageError::Corruption(
                    "只读/legacy 臂打开目录缺少 superblock.dat".into(),
                ));
            }
            let has_v8_orphans = std::fs::read_dir(dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    e.file_name().to_str().is_some_and(|n| {
                        (n.starts_with("manifest_c") && n.ends_with(".rmf"))
                            || (n.starts_with("graphs_c") && n.ends_with(".dat"))
                    })
                });
            if has_v8_orphans || PERSISTENT_FILES.iter().any(|name| dir.join(name).exists()) {
                return Err(StorageError::Corruption(
                    "数据目录存在持久存储文件但缺少 superblock.dat".into(),
                ));
            }
        }
        let mut superblock = if super_path.exists() || read_only_req {
            PageStore::open_readonly(&super_path)?
        } else {
            PageStore::create_or_open(&super_path)?
        };
        let (_, decoded_cold_cache_bytes) =
            crate::cold::split_cold_cache_budget(active_cold_read_mode, opts.cold_cache_max_bytes);
        let cold_counters = Arc::new(ColdRuntimeCounters::with_cache_bytes(
            decoded_cold_cache_bytes,
        ));
        let fresh = superblock.page_count()? == 0;
        if fresh {
            if read_only_req || legacy_v4 {
                return Err(StorageError::Corruption(
                    "只读/legacy 臂遇空/新目录（无 superblock）——拒绝打开".into(),
                ));
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let out = crate::v8::open::open_v8_dataset(
                    dir,
                    tenant,
                    false,
                    &opts,
                    superblock,
                    None,
                    true,
                    &cold_counters,
                    active_cold_read_mode,
                )?;
                return Self::finish_v8_open(
                    out,
                    dir,
                    tenant,
                    false,
                    tracking,
                    opts,
                    active_cold_read_mode,
                    cold_counters,
                );
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = tracking;
                return Err(StorageError::Unsupported);
            }
        }

        type BestSuperblockSlot = (
            u32,
            u64,
            u64,
            [u32; 9],
            u64,
            Option<crate::v8::SuperblockV8>,
        );
        let mut torn_superblock_slot = false;
        let mut best: Option<BestSuperblockSlot> = None;
        for pid in 0..superblock.page_count()?.min(2) {
            let Ok(page) = superblock.read_page(pid) else {
                torn_superblock_slot = true;
                continue;
            };
            let body = &page[PAGE_HEADER_SIZE..];
            if &body[..4] != SUPER_MAGIC {
                return Err(StorageError::Corruption("superblock magic 不匹配".into()));
            }
            let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let fmt_ok = if legacy_v4 {
                fmt == SUPER_FMT_VERSION_LEGACY_V4
            } else if read_only_req {
                matches!(fmt, 4 | 5 | 6 | SUPER_FMT_VERSION_V7 | SUPER_FMT_VERSION)
            } else {
                fmt == SUPER_FMT_VERSION
            };
            if !fmt_ok {
                tracing::error!(
                    dir = %dir.display(),
                    expected_version = SUPER_FMT_VERSION,
                    actual_version = fmt,
                    "superblock 格式版本不支持（fmt 断代拒开）"
                );
                return Err(StorageError::Corruption(format!(
                    "superblock 格式版本不支持：{fmt}"
                )));
            }
            let slot_gen = u64::from_le_bytes(body[8..16].try_into().unwrap());
            let stored_tenant = u32::from_le_bytes(body[16..20].try_into().unwrap());
            if stored_tenant != tenant {
                return Err(StorageError::Corruption(format!(
                    "tenant 不匹配：目录属 {stored_tenant}，请求 {tenant}"
                )));
            }
            if fmt == SUPER_FMT_VERSION {
                let sb_v8 = crate::v8::SuperblockV8::decode(body)?;
                if best.is_none_or(|(_, g, _, _, _, _)| sb_v8.generation > g) {
                    best = Some((
                        fmt,
                        sb_v8.generation,
                        sb_v8.last_ckpt,
                        [0u32; 9],
                        sb_v8.alloc_floor,
                        Some(sb_v8),
                    ));
                }
                continue;
            }
            let slot_last = u64::from_le_bytes(body[20..28].try_into().unwrap());
            let mut slot_counts = [0u32; 9];
            for (i, c) in slot_counts.iter_mut().enumerate() {
                *c = u32::from_le_bytes(body[28 + i * 4..32 + i * 4].try_into().unwrap());
            }
            let floor = if fmt >= SUPER_FMT_VERSION_V7 {
                u64::from_le_bytes(body[64..72].try_into().unwrap())
            } else {
                0
            };
            if best.is_none_or(|(_, g, _, _, _, _)| slot_gen > g) {
                best = Some((fmt, slot_gen, slot_last, slot_counts, floor, None));
            }
        }
        let (storage_format, gen, base_txid, counts, slot_alloc_floor, winning_v8) =
            best.ok_or_else(|| StorageError::Corruption("no valid superblock slot".into()))?;

        if let Some(sb_v8) = winning_v8 {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if !read_only_req {
                    superblock = PageStore::create_or_open(&super_path)?;
                }
                let out = crate::v8::open::open_v8_dataset(
                    dir,
                    tenant,
                    read_only_req,
                    &opts,
                    superblock,
                    Some(sb_v8),
                    false,
                    &cold_counters,
                    active_cold_read_mode,
                )?;
                return Self::finish_v8_open(
                    out,
                    dir,
                    tenant,
                    read_only_req,
                    tracking,
                    opts,
                    active_cold_read_mode,
                    cold_counters,
                );
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = sb_v8;
                return Err(StorageError::Unsupported);
            }
        }

        let effective_read_only = read_only_req || legacy_v4 || storage_format < SUPER_FMT_VERSION;
        if !effective_read_only && storage_format == SUPER_FMT_VERSION {
            superblock = PageStore::create_or_open(&super_path)?;
            for name in INDEX_FILES {
                let _ = std::fs::remove_file(dir.join(format!("{name}.tmp")));
            }
            let _ = std::fs::remove_file(dir.join(CKPT_INTENT_TMP_FILE));
            let _ = std::fs::remove_file(dir.join("rix.dat.tmp"));
            crate::graph_gen::cleanup_tmp(dir);
        }

        // 能力开关 >= 6：v6 与 v7 均具备持久命名图目录 `graphs.dat`
        if !fresh && storage_format >= 6 && !dir.join("graphs.dat").exists() {
            return Err(StorageError::Corruption(
                "missing named graph inventory".into(),
            ));
        }
        let graphs = if !effective_read_only && storage_format == SUPER_FMT_VERSION {
            let ps = PageStore::create_or_open(&dir.join("graphs.dat"))?;
            if fresh {
                write_registry(&ps, &im::OrdSet::new(), true)?;
                ps.sync()?;
            }
            Some(ps)
        } else if storage_format >= 6 {
            Some(PageStore::open_readonly(&dir.join("graphs.dat"))?)
        } else {
            None
        };
        let (named_registry, inventory_complete) = if storage_format >= 6 {
            load_registry(graphs.as_ref().ok_or(StorageError::Unsupported)?)?
        } else {
            (im::OrdSet::new(), false)
        };

        let require_nodes_file = counts.iter().any(|&c| c > 0) || !named_registry.is_empty();
        let cache_opts = opts.node_cache_options();
        let cold_opts = opts.dict_cold_options();
        let open_nodes_with_cold = |use_cold_dict: bool| -> Result<NodeStore, StorageError> {
            let expected_gen = use_cold_dict.then_some(gen);
            if storage_format == SUPER_FMT_VERSION_V7 {
                NodeStore::open_v7_with_cold_dict(
                    dir,
                    tenant_salt(tenant),
                    effective_read_only,
                    require_nodes_file,
                    cache_opts,
                    cold_opts,
                    expected_gen,
                )
            } else if storage_format == 6 {
                NodeStore::open_readonly_v6(
                    dir,
                    tenant_salt(tenant),
                    require_nodes_file,
                    cache_opts,
                )
            } else if storage_format == 5 {
                NodeStore::open_readonly_v5(
                    dir,
                    tenant_salt(tenant),
                    require_nodes_file,
                    cache_opts,
                )
            } else if legacy_v4 {
                NodeStore::open_readonly_legacy_v4(
                    dir,
                    tenant_salt(tenant),
                    require_nodes_file,
                    cache_opts,
                )
            } else {
                Err(StorageError::Corruption(format!(
                    "superblock 格式版本不支持：{storage_format}"
                )))
            }
        };

        let open_index_page =
            |name: &str, expected_pages: u32| -> Result<PageStore, StorageError> {
                let path = dir.join(name);
                if effective_read_only || storage_format < SUPER_FMT_VERSION {
                    PageStore::open_readonly_optional(&path, expected_pages)
                } else {
                    PageStore::create_or_open(&path)
                }
            };
        let spo = open_index_page("spo.dat", counts[0])?;
        let pos = open_index_page("pos.dat", counts[1])?;
        let osp = open_index_page("osp.dat", counts[2])?;
        let gspo = open_index_page("gspo.dat", counts[3])?;
        let gosp = open_index_page("gosp.dat", counts[4])?;
        let ifa_out = open_index_page("ifa_out.dat", counts[5])?;
        let ifa_in = open_index_page("ifa_in.dat", counts[6])?;
        let ifa_store = if effective_read_only || storage_format < SUPER_FMT_VERSION {
            IfaStore::open_dat_readonly(dir, counts[7], counts[8])?
        } else {
            IfaStore::open_dat(dir)?
        };

        let actual = [
            spo.page_count()? as u32,
            pos.page_count()? as u32,
            osp.page_count()? as u32,
            gspo.page_count()? as u32,
            gosp.page_count()? as u32,
            ifa_out.page_count()? as u32,
            ifa_in.page_count()? as u32,
            ifa_store.edge_page_count()?,
            ifa_store.vot_page_count()?,
        ];

        // Stage A：在判决 `actual != counts` 之前先打开 WAL（只收集/验帧，回放仍在页加载之后）
        let (wal, txs, max_committed) = if effective_read_only || storage_format < SUPER_FMT_VERSION
        {
            Wal::open_readonly(&dir.join("wal.log"))?
        } else {
            Wal::open(&dir.join("wal.log"))?
        };
        let mut has_default_wal_quad_delta = false;
        let mut has_default_wal_remove = false;
        let mut has_named_wal_quad_delta = false;
        let mut has_named_wal_remove = false;
        for (txid, ops) in &txs {
            if *txid <= base_txid {
                continue;
            }
            for op in ops {
                match op {
                    WalOp::InsertBatch(qs) => {
                        for &(g, _, _, _) in qs {
                            if g == DEFAULT_GRAPH {
                                has_default_wal_quad_delta = true;
                            } else {
                                has_named_wal_quad_delta = true;
                            }
                        }
                    }
                    WalOp::RemoveBatch(qs) => {
                        for &(g, _, _, _) in qs {
                            if g == DEFAULT_GRAPH {
                                has_default_wal_quad_delta = true;
                                has_default_wal_remove = true;
                            } else {
                                has_named_wal_quad_delta = true;
                                has_named_wal_remove = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Stage B：76B 瞬态 ckpt.intent + 三闸门 actual != counts 判决（V7-F01 + Major-1）
        let ckpt_intent_path = dir.join(CKPT_INTENT_FILE);
        let ckpt_intent = if ckpt_intent_path.exists() {
            Some(CkptIntent::decode(&std::fs::read(&ckpt_intent_path)?)?)
        } else {
            None
        };
        let mut gate_a_mid_rename = false;
        let stale_ifa_off_residue = ckpt_intent.is_none()
            && !torn_superblock_slot
            && actual[0..5] == counts[0..5]
            && counts[5..9] == [0, 0, 0, 0]
            && actual[5..9] != [0, 0, 0, 0];
        if let Some(intent) = ckpt_intent {
            if intent.prev_gen != gen && intent.new_gen != gen {
                return Err(StorageError::Corruption(format!(
                    "ckpt.intent 代际 ({} -> {}) 与 superblock gen ({gen}) 不匹配",
                    intent.prev_gen, intent.new_gen
                )));
            }
            if intent.prev_gen == gen {
                for i in 0..9 {
                    if actual[i] != counts[i] && actual[i] != intent.new_counts[i] {
                        return Err(StorageError::Corruption(format!(
                            "ckpt.intent Gate(a) 文件 [{i}] 页数 {} 既非旧值 {} 亦非预期新值 {}",
                            actual[i], counts[i], intent.new_counts[i]
                        )));
                    }
                }
                let allow_structural_rebuild = intent.new_last_ckpt == base_txid
                    && intent.new_counts[0] == counts[0]
                    && intent.new_counts[3] == counts[3];
                #[cfg(feature = "raft")]
                let raft_max_committed = {
                    let raft_dir = dir.join(crate::raft::RAFT_DIR);
                    if raft_dir.is_dir() {
                        match crate::raft::read_readonly_raft_state(&raft_dir) {
                            Ok((hs, _trunc, entries)) => {
                                let mut m = 0u64;
                                for entry in &entries {
                                    if entry.index <= hs.commit && !entry.data.is_empty() {
                                        if let Ok((kind, txid_hdr, _)) =
                                            crate::raft::TxnEntryDecoder::header(&entry.data)
                                        {
                                            if matches!(
                                                kind,
                                                crate::raft::EntryKind::TxnBatch
                                                    | crate::raft::EntryKind::TxnBatchV7
                                            ) {
                                                m = m.max(txid_hdr);
                                            }
                                        }
                                    }
                                }
                                m
                            }
                            Err(_) => 0,
                        }
                    } else {
                        0
                    }
                };
                #[cfg(not(feature = "raft"))]
                let raft_max_committed = 0u64;
                let effective_max_committed = max_committed.max(raft_max_committed);
                if !allow_structural_rebuild && effective_max_committed < intent.new_last_ckpt {
                    return Err(StorageError::Corruption(format!(
                        "ckpt.intent Gate(a) WAL max_committed ({effective_max_committed}) 小于 intent.new_last_ckpt ({})",
                        intent.new_last_ckpt
                    )));
                }
                gate_a_mid_rename = actual != counts;
            } else if actual != counts {
                return Err(StorageError::Corruption(
                    "ckpt.intent Gate(a) 新 superblock 已落盘但索引页数与 counts 不一致".into(),
                ));
            }
        } else if actual != counts {
            if torn_superblock_slot {
                // Gate (b)：双槽有一槽 torn，须整代跨文件页数同代自洽
                if actual[0] != actual[1] || actual[0] != actual[2] || actual[3] != actual[4] {
                    return Err(StorageError::Corruption(
                        "Gate(b) torn superblock 窗口下索引文件跨簇页数不自洽".into(),
                    ));
                }
            } else if !stale_ifa_off_residue {
                // Gate (c)：按默认图/命名图分作用域核对 WAL 存在对应 txid > base_txid 的 quad delta（绝不认 GraphState）
                let default_mismatch = [0, 1, 2, 5, 6, 7, 8]
                    .iter()
                    .any(|&i| actual[i] != counts[i]);
                let named_mismatch = [3, 4].iter().any(|&i| actual[i] != counts[i]);
                if default_mismatch
                    && (!has_default_wal_quad_delta
                        || (actual[0] < counts[0] && !has_default_wal_remove)
                        || actual[0] != actual[1]
                        || actual[0] != actual[2])
                {
                    return Err(StorageError::Corruption(
                        "Gate(c) 默认图页数失配但 WAL 缺少匹配作用域的 quad 变更或页数不一致"
                            .into(),
                    ));
                }
                if named_mismatch
                    && (!has_named_wal_quad_delta
                        || (actual[3] < counts[3] && !has_named_wal_remove)
                        || actual[3] != actual[4])
                {
                    return Err(StorageError::Corruption(
                        "Gate(c) 命名图页数失配但 WAL 缺少匹配作用域的 quad 变更或页数不一致"
                            .into(),
                    ));
                }
            }
        }

        let eff = if actual == counts || stale_ifa_off_residue {
            counts
        } else {
            actual
        };
        let initial_named_registry = named_registry;
        let enable_ifa = opts.enable_ifa;
        let allow_cold_dict = opts.cold_tier_enabled
            && storage_format == SUPER_FMT_VERSION_V7
            && !fresh
            && !torn_superblock_slot
            && ckpt_intent.is_none();
        let allow_cold_mount = opts.cold_tier_enabled
            && storage_format == SUPER_FMT_VERSION_V7
            && actual == counts
            && !torn_superblock_slot
            && ckpt_intent.is_none();

        type PostMountState = (
            TripleIndex,
            GraphIndexes,
            IfaSnapshot,
            im::OrdSet<u64>,
            im::OrdMap<u64, u64>,
            crate::node::rdf12_cold::TieredReifierIndex,
        );
        let run_nodes_and_mount = |use_cold_dict: bool| -> Result<
            (NodeStore, u64, PostMountState, Option<PathBuf>),
            StorageError,
        > {
            let nodes = open_nodes_with_cold(use_cold_dict)?;
            let initial_rix_ops = if storage_format >= SUPER_FMT_VERSION_V7 {
                nodes.take_initial_rix_v7()?
            } else {
                Vec::new()
            };
            let mut replayed_ops = 0u64;
            for (_txid, ops) in &txs {
                replayed_ops += ops.len() as u64;
                for op in ops {
                    if let WalOp::DictEntry { id, encoded, text } = op {
                        nodes.replay_dict_entry(*id, encoded, text.as_deref())?;
                    }
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            let mounted_cold = if allow_cold_mount {
                let (rci_region_cache_bytes, _) = crate::cold::split_cold_cache_budget(
                    active_cold_read_mode,
                    opts.cold_cache_max_bytes,
                );
                crate::cold::lifecycle::try_mount_checkpoint_cold_with_cache(
                    dir,
                    tenant,
                    gen,
                    base_txid,
                    &spo,
                    eff[0],
                    &gspo,
                    eff[3],
                    active_cold_read_mode,
                    rci_region_cache_bytes,
                    &cold_counters.block_decode_count,
                    Some(&cold_counters.block_cache),
                )?
            } else {
                None
            };
            #[cfg(target_arch = "wasm32")]
            let mounted_cold: Option<(TripleIndex, GraphIndexes, PathBuf)> = {
                let _ = allow_cold_mount;
                None
            };

            let finish_post_mount = |mut default_ix: TripleIndex,
                                     mut named_ix: GraphIndexes|
             -> Result<PostMountState, StorageError> {
                let mut named_registry = initial_named_registry.clone();
                if storage_format < 6 {
                    named_registry = named_ix.named_graphs().into_iter().collect();
                }
                let mut ifa = if enable_ifa {
                    let (dense_hot, dense_cold, _rds_p) =
                        crate::ifa::tiered::load_tiered_ifa_streaming(
                            dir,
                            tenant,
                            gen,
                            &default_ix,
                            &ifa_out,
                            eff[5],
                            &ifa_store,
                            eff[7],
                            eff[8],
                            gate_a_mid_rename,
                            allow_cold_mount,
                            opts.cold_tier_enabled,
                            effective_read_only,
                            active_cold_read_mode,
                            opts.ifa_cache_max_bytes,
                        )?;
                    IfaSnapshot::new_tiered(default_ix.clone(), dense_hot, dense_cold)
                } else {
                    IfaSnapshot::default()
                };

                let mut graph_generations = if !fresh && storage_format >= 6 {
                    if let Some(loaded) = crate::graph_gen::try_load_matching(dir, base_txid) {
                        loaded
                    } else if base_txid > 0 {
                        let mut baseline = im::OrdMap::new();
                        if !default_ix.is_empty() {
                            baseline.insert(DEFAULT_GRAPH, base_txid);
                        }
                        for &g_id in &named_registry {
                            baseline.insert(g_id, base_txid);
                        }
                        for g_id in named_ix.named_graphs() {
                            baseline.insert(g_id, base_txid);
                        }
                        baseline
                    } else {
                        im::OrdMap::new()
                    }
                } else if !fresh && base_txid > 0 {
                    let mut baseline = im::OrdMap::new();
                    if !default_ix.is_empty() {
                        baseline.insert(DEFAULT_GRAPH, base_txid);
                    }
                    for &g_id in &named_registry {
                        baseline.insert(g_id, base_txid);
                    }
                    baseline
                } else {
                    im::OrdMap::new()
                };

                let mut reifier_ix = crate::node::rdf12_cold::TieredReifierIndex::default();
                if let Some(base_rrx) = nodes.take_mounted_base_rrx()? {
                    reifier_ix.replace_cold_and_clear_hot(vec![base_rrx]);
                }
                for op in &initial_rix_ops {
                    if op.attach {
                        reifier_ix.try_insert(op.tt_hash, op.reifier_id, op.graph_id)?;
                    } else {
                        reifier_ix.try_remove(op.tt_hash, op.reifier_id, op.graph_id)?;
                    }
                }
                for (txid, ops) in &txs {
                    for op in ops {
                        match op {
                            WalOp::DictEntry { .. } | WalOp::Commit | WalOp::Checkpoint { .. } => {}
                            WalOp::GraphState { graph, exists } => {
                                let changed = if *exists {
                                    named_registry.insert(*graph).is_none()
                                } else {
                                    named_registry.remove(graph).is_some()
                                };
                                if changed {
                                    graph_generations.insert(*graph, *txid);
                                }
                            }
                            WalOp::InsertBatch(qs) => {
                                for &(g, _, _, _) in qs {
                                    if g != DEFAULT_GRAPH {
                                        named_registry.insert(g);
                                    }
                                    graph_generations.insert(g, *txid);
                                }
                                apply_insert(
                                    &mut default_ix,
                                    &mut named_ix,
                                    &mut ifa,
                                    enable_ifa,
                                    qs,
                                )?;
                                if storage_format >= SUPER_FMT_VERSION_V7 {
                                    apply_rix_from_quads(&nodes, &mut reifier_ix, qs, true)?;
                                }
                            }
                            WalOp::RemoveBatch(qs) => {
                                for &(g, _, _, _) in qs {
                                    graph_generations.insert(g, *txid);
                                }
                                apply_remove(
                                    &mut default_ix,
                                    &mut named_ix,
                                    &mut ifa,
                                    enable_ifa,
                                    qs,
                                )?;
                                if storage_format >= SUPER_FMT_VERSION_V7 {
                                    apply_rix_from_quads(&nodes, &mut reifier_ix, qs, false)?;
                                }
                            }
                        }
                    }
                }
                if storage_format < SUPER_FMT_VERSION_V7 {
                    rebuild_reifier_ix_from_indexes(
                        &nodes,
                        &default_ix,
                        &named_ix,
                        &mut reifier_ix,
                    )?;
                }
                if storage_format == SUPER_FMT_VERSION_V7 {
                    validate_snapshot_references(
                        &nodes,
                        &default_ix,
                        &named_ix,
                        &named_registry,
                        &reifier_ix,
                    )?;
                }
                Ok((
                    default_ix,
                    named_ix,
                    ifa,
                    named_registry,
                    graph_generations,
                    reifier_ix,
                ))
            };

            let (post_state, mounted_path) = if let Some(m) = mounted_cold {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let crate::cold::lifecycle::MountedColdBaseline {
                        default_ix: m_def,
                        named_ix: m_nam,
                        path: m_path,
                        handle: _m_handle,
                    } = m;
                    match finish_post_mount(m_def, m_nam) {
                        Ok(st) => (st, Some(m_path)),
                        Err(err)
                            if (nodes.cold_dict_mounted()
                                && crate::node::dict_cold::is_rdi_cold_corruption(&err))
                                || crate::node::rdf12_cold::is_rdf12_cold_corruption(&err) =>
                        {
                            return Err(err);
                        }
                        Err(err) => {
                            tracing::warn!(
                                dir = %dir.display(),
                                rci = %m_path.display(),
                                error = %err,
                                "冷基线挂载后自愈/WAL/引用核验失败，整体回退权威页重建并重放 WAL"
                            );
                            let auth_def = TripleIndex::load_spo_pages(&spo, eff[0])?;
                            let auth_nam = GraphIndexes::load_gspo_pages(&gspo, eff[3])?;
                            (finish_post_mount(auth_def, auth_nam)?, None)
                        }
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = m;
                    unreachable!()
                }
            } else {
                let auth_def = TripleIndex::load_spo_pages(&spo, eff[0])?;
                let auth_nam = GraphIndexes::load_gspo_pages(&gspo, eff[3])?;
                (finish_post_mount(auth_def, auth_nam)?, None)
            };
            Ok((nodes, replayed_ops, post_state, mounted_path))
        };

        let (
            nodes,
            replayed_ops,
            (default_ix, named_ix, ifa, named_registry, graph_generations, reifier_ix),
            mounted_path,
        ) = match run_nodes_and_mount(allow_cold_dict) {
            Ok(ok) => ok,
            Err(err)
                if allow_cold_dict
                    && (crate::node::dict_cold::is_rdi_cold_corruption(&err)
                        || crate::node::rdf12_cold::is_rdf12_cold_corruption(&err)) =>
            {
                tracing::warn!(
                    dir = %dir.display(),
                    reason = %err,
                    "伴生 .rdi/.rtt/.rrx 冷段于 WAL 重放/引用核验期损坏，重置词典与初始 RIX 状态并回退全量权威重扫"
                );
                run_nodes_and_mount(false)?
            }
            Err(err) => return Err(err),
        };

        if !txs.is_empty() {
            if !effective_read_only && storage_format == SUPER_FMT_VERSION {
                nodes.flush_str_store_buf()?;
            }
            tracing::info!(
                dir = %dir.display(),
                txns = txs.len(),
                ops = replayed_ops,
                duration_ms = open_start.elapsed().as_secs_f64() * 1000.0,
                "WAL 回放完成（崩溃恢复）"
            );
        }
        if !effective_read_only && storage_format == SUPER_FMT_VERSION {
            #[cfg(not(target_arch = "wasm32"))]
            {
                crate::cold::lifecycle::cleanup_orphan_cold_files(
                    dir,
                    gen,
                    mounted_path.as_deref(),
                    opts.cold_tier_enabled,
                );
                crate::node::dict_cold::lifecycle::cleanup_orphan_cold_dict_files(
                    dir,
                    gen,
                    nodes.mounted_cold_dict_path().as_deref(),
                    opts.cold_tier_enabled,
                );
                let keep_rds = ifa.dense_cold().map(|r| r.handle.path.clone());
                crate::ifa::dense_cold::cleanup_rds_files(dir, gen, keep_rds.as_deref(), false);
                let keep_rtt = nodes.mounted_cold_rtt_path();
                let keep_rrx = reifier_ix
                    .cold_slice()
                    .first()
                    .map(|r| r.handle.path.clone());
                crate::node::rdf12_cold::lifecycle::cleanup_orphan_rdf12_cold_files(
                    dir,
                    gen,
                    keep_rtt.as_deref(),
                    keep_rrx.as_deref(),
                    opts.cold_tier_enabled,
                );
            }
            nodes.commit_pending_tt_rix_tail_truncate()?;
            if ckpt_intent.is_some() && !gate_a_mid_rename {
                match std::fs::remove_file(&ckpt_intent_path) {
                    Ok(()) => sync_dir(dir)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(StorageError::Io(e)),
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _: Option<std::path::PathBuf> = mounted_path;
        #[cfg(not(target_arch = "wasm32"))]
        let init_cold_seq = crate::cold::lifecycle::max_cold_seq_in_dir(dir)
            .max(crate::ifa::dense_cold::max_rds_seq_in_dir(dir))
            .max(crate::node::rdf12_cold::lifecycle::max_rdf12_seq_in_dir(
                dir,
            ));
        #[cfg(target_arch = "wasm32")]
        let init_cold_seq = 0u64;

        let effective_alloc_floor = slot_alloc_floor
            .max(base_txid)
            .max(wal.recovered_allocation_floor());
        let next_txid = effective_alloc_floor
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("WAL_TRANSACTION_ID_EXHAUSTED".into()))?;
        let committed_txid = base_txid.max(max_committed);
        Ok(Self {
            dataset_instance_id: NEXT_DATASET_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            tenant,
            dir: dir.to_path_buf(),
            read_only: effective_read_only,
            nodes: Arc::new(nodes),
            wal: Arc::new(wal),
            #[cfg(feature = "owned-io-fault-tests")]
            owned_commit_fault: Arc::new(OwnedCommitFaultState::default()),
            mvcc: Arc::new((if tracking {
                MvccCore::new_with_read_root_tracking
            } else {
                MvccCore::new
            })(
                Snapshot {
                    named_registry,
                    inventory_complete,
                    storage_format,
                    version: 0,
                    last_txid: committed_txid,
                    default_ix,
                    named_ix,
                    ifa,
                    enable_ifa,
                    graph_generations,
                    reifier_ix,
                    cold_epoch: 0,
                    cold_rebase_floor: 0,
                    cold_rebase_log: im::Vector::new(),
                },
                next_txid,
                committed_txid,
            )),
            dict_logged: Arc::new(Mutex::new(HashSet::with_hasher(FxBuildHasher))),
            super_gen: AtomicU64::new(gen),
            last_ckpt: AtomicU64::new(base_txid),
            alloc_floor: AtomicU64::new(effective_alloc_floor),
            manifest_gen: AtomicU64::new(0),
            manifest_seq: AtomicU64::new(0),
            last_manifest_verify_ms: AtomicU64::new(0),
            fail_checkpoint_after_intent_renames: std::sync::atomic::AtomicUsize::new(0),
            checkpoint_count: AtomicU64::new(0),
            checkpoint_lock: Mutex::new(()),
            group_committer: Arc::new(WalGroupCommitter::new(committed_txid)),
            write_delta_ring: Arc::new(Mutex::new(WriteDeltaRing::new(committed_txid))),
            superblock,
            legacy_v7: Some(LegacyV7Stores {
                spo,
                pos,
                osp,
                gspo,
                gosp,
                graphs,
                ifa_out,
                ifa_in,
                ifa_store,
            }),
            pin_registry: Arc::new(RwLock::new(PinRegistry {
                next_id: 1,
                map: HashMap::new(),
                root_leases: HashMap::new(),
            })),
            opts,
            active_cold_read_mode,
            cold_counters,
            cold_seq: Arc::new(AtomicU64::new(init_cold_seq)),
            freeze_lock: Arc::new(Mutex::new(())),
        })
    }

    /// 测试钩子（T6 后 trait 路径成主接口，钩子保留供恢复测试直驱 WAL；
    /// 与 DiskTx::commit 同一次序：DictEntry* → InsertBatch → Commit → fsync →
    /// commit_apply 换快照，恢复测试对两条路径的 WAL 形态断言保持一致）
    ///
    /// 提交流程次序（ADR-A2，崩溃窗口防字典缺失）：DictEntry* → InsertBatch → Commit。
    /// 新 term 的 DictEntry 必须先于引用它的 InsertBatch 落 WAL，否则崩溃后重放时
    /// 索引引用了字典里没有的 TermId（恢复后即 DictMiss / 数据不可解码）。
    #[doc(hidden)]
    pub fn debug_write_committed(&self, quads: &[Quad]) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::MutationEntryLive);
        // 批 A T6 审查收尾：debug 直写同样纳入 commit_lock——否则存在
        // "debug commit 与 checkpoint 并发丢已提交数据"（commit 落在 checkpoint 快照
        // 之后、WAL truncate 之前）及"两个 debug commit 互相覆盖"的并发窗口
        // （与 trait 路径 DiskTx::commit 同一互斥域）
        let _commit = self.mvcc.lock_commit()?;
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut publication = WalPublicationGuard::new(&self.wal);
        let txid = self.mvcc.next_txid.fetch_add(1, Ordering::SeqCst);
        let mut batch = Vec::with_capacity(quads.len());
        let mut dict_ids = Vec::new();
        let mut rix_ops = Vec::new();
        for q in quads {
            let (rec, new_terms) = self.internalize(q)?;
            for op in &new_terms {
                self.wal.append(txid, op)?; // DictEntry 先于 InsertBatch（次序见上）
                if let WalOp::DictEntry { id, .. } = op {
                    dict_ids.push(*id);
                }
            }
            if q.p.0 == RDFS_REIFIES && matches!(q.o, Term::Triple(_)) {
                let th = EncodedTerm::encode_for_format(
                    &q.o,
                    &tenant_salt(self.tenant),
                    self.nodes.inline_scalars(),
                )?
                .payload_hash();
                rix_ops.push((th, rec.1, rec.0, true));
            }
            batch.push(rec);
        }
        self.wal.append(txid, &WalOp::InsertBatch(batch.clone()))?;
        self.wal.append(txid, &WalOp::Commit)?;
        self.wal.sync()?; // Commit 后统一 fsync：WAL durable 才应用内存索引
        for &(tt_hash, reifier_id, graph_id, attach) in &rix_ops {
            self.nodes.rix_append_v7(RixOpV7 {
                attach,
                tt_hash,
                reifier_id,
                graph_id,
            })?;
        }
        if !rix_ops.is_empty() {
            self.nodes.sync_tt_rix()?;
        }
        record_dict_logged_bounded(
            &self.dict_logged,
            &dict_ids,
            self.opts.dict_logged_max_entries,
        )?;
        if !dict_ids.is_empty() {
            self.nodes.flush_str_store_buf()?;
        }
        self.mvcc.try_commit_apply(txid, |snap| {
            let enable_ifa = snap.enable_ifa;
            apply_insert(
                &mut snap.default_ix,
                &mut snap.named_ix,
                &mut snap.ifa,
                enable_ifa,
                &batch,
            )?;
            for &(g, _, _, _) in &batch {
                if g != DEFAULT_GRAPH {
                    snap.named_registry.insert(g);
                }
                snap.graph_generations.insert(g, txid);
            }
            apply_rix_ops_to_snapshot(snap, &rix_ops)?;
            Ok(())
        })?;
        if let Ok(mut ring) = self.write_delta_ring.lock() {
            ring.record_full_invalidation(txid);
        }
        publication.complete();
        Ok(())
    }

    /// 测试钩子：已提交 RemoveBatch 直写路径（RemoveBatch+Commit+apply_remove）。
    /// 与 insert 路径的差异：remove 不分配新 term——任一字段字典 lookup miss
    /// 意味着该 quad 不可能在索引中，跳过（删除不存在 = 空操作，幂等）；
    /// 因此也无 DictEntry 记录（无新登记）
    #[doc(hidden)]
    pub fn debug_remove_committed(&self, quads: &[Quad]) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::MutationEntryLive);
        // 同 debug_write_committed：纳入 commit_lock 消除与 checkpoint /
        // 并发 debug commit 的并发丢失窗口
        let _commit = self.mvcc.lock_commit()?;
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut publication = WalPublicationGuard::new(&self.wal);
        let txid = self.mvcc.next_txid.fetch_add(1, Ordering::SeqCst);
        let mut batch = Vec::with_capacity(quads.len());
        let mut rix_ops = Vec::new();
        for q in quads {
            if let Some(rec) = self.try_lookup_rec(q)? {
                if q.p.0 == RDFS_REIFIES && matches!(q.o, Term::Triple(_)) {
                    let th = EncodedTerm::encode_for_format(
                        &q.o,
                        &tenant_salt(self.tenant),
                        self.nodes.inline_scalars(),
                    )?
                    .payload_hash();
                    rix_ops.push((th, rec.1, rec.0, false));
                }
                batch.push(rec);
            }
        }
        self.wal.append(txid, &WalOp::RemoveBatch(batch.clone()))?;
        self.wal.append(txid, &WalOp::Commit)?;
        self.wal.sync()?; // 同 insert 路径：WAL durable 才应用内存索引
        for &(tt_hash, reifier_id, graph_id, attach) in &rix_ops {
            self.nodes.rix_append_v7(RixOpV7 {
                attach,
                tt_hash,
                reifier_id,
                graph_id,
            })?;
        }
        if !rix_ops.is_empty() {
            self.nodes.sync_tt_rix()?;
        }
        self.mvcc.try_commit_apply(txid, |snap| {
            let enable_ifa = snap.enable_ifa;
            apply_remove(
                &mut snap.default_ix,
                &mut snap.named_ix,
                &mut snap.ifa,
                enable_ifa,
                &batch,
            )?;
            for &(g, _, _, _) in &batch {
                snap.graph_generations.insert(g, txid);
            }
            apply_rix_ops_to_snapshot(snap, &rix_ops)?;
            Ok(())
        })?;
        if let Ok(mut ring) = self.write_delta_ring.lock() {
            ring.record_full_invalidation(txid);
        }
        publication.complete();
        Ok(())
    }

    /// 只读 internalize（remove 路径）：四字段全部 `try_lookup`、不分配并严格上抛底层冷损坏
    fn try_lookup_rec(&self, q: &Quad) -> Result<Option<QuadRec>, StorageError> {
        let g = match &q.g {
            Some(gn) => match self.nodes.try_lookup(&Term::NamedNode(gn.clone()))? {
                Some(id) => id,
                None => return Ok(None),
            },
            None => DEFAULT_GRAPH,
        };
        let Some(s) = self.nodes.try_lookup(&q.s)? else {
            return Ok(None);
        };
        let Some(p_id) = self.nodes.try_lookup(&Term::NamedNode(q.p.clone()))? else {
            return Ok(None);
        };
        let Some(o) = self.nodes.try_lookup(&q.o)? else {
            return Ok(None);
        };
        Ok(Some((g, s, term_id_ordinal(p_id), o)))
    }

    /// 测试钩子：只写 InsertBatch 不写 Commit（模拟崩溃时未提交事务）。
    /// 新 term 的 DictEntry 同样 append——恢复时无 Commit 尾部事务整体丢弃，
    /// DictEntry 随之一同丢弃，字典与索引保持一致的不变性。
    #[doc(hidden)]
    pub fn debug_write_uncommitted(&self, quads: &[Quad]) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::MutationEntryLive);
        #[cfg(feature = "owned-io-fault-tests")]
        let _fault_serial = self.mvcc.lock_commit()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(not(feature = "owned-io-fault-tests"))]
        let _commit = self.mvcc.lock_commit()?;
        self.wal.require_recovered()?;
        let txid = self.mvcc.next_txid.fetch_add(1, Ordering::SeqCst);
        let mut batch = Vec::with_capacity(quads.len());
        for q in quads {
            let (rec, new_terms) = self.internalize(q)?;
            for op in &new_terms {
                self.wal.append(txid, op)?;
            }
            batch.push(rec);
        }
        self.wal.append(txid, &WalOp::InsertBatch(batch))?;
        self.wal.sync()?;
        Ok(()) // 无 Commit 记录
    }

    /// 测试钩子：默认图模式扫描。委托 DiskGraph（trait 读路径同一代码面）；
    /// 锁中毒时返回空 vec（pub 钩子非 Result 签名）
    #[doc(hidden)]
    pub fn debug_scan_default(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        match self.default_graph() {
            Ok(g) => g.quads(s, p, o).collect(),
            Err(_) => Vec::new(), // 锁中毒：doc 注释已说明
        }
    }

    /// 测试钩子：命名图模式扫描（I5 恢复验证用）。语义与 debug_scan_default 相同，
    /// 仅索引换成 GraphIndexes::scan_graph（graph-first 前缀），g 未登记 → 空结果
    #[doc(hidden)]
    pub fn debug_scan_named(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        let g_id = match self.nodes.try_lookup(&Term::NamedNode(g.clone())) {
            Ok(Some(id)) => id,
            _ => return Vec::new(),
        };
        let lookup_or_none = |t: &Term| self.nodes.try_lookup(t).ok().flatten();
        let s_id = match s {
            Some(t) => match lookup_or_none(t) {
                some @ Some(_) => some,
                None => return Vec::new(),
            },
            None => None,
        };
        let p_ord = match p {
            Some(nn) => match lookup_or_none(&Term::NamedNode(nn.clone())) {
                Some(id) => Some(term_id_ordinal(id)),
                None => return Vec::new(),
            },
            None => None,
        };
        let o_id = match o {
            Some(t) => match lookup_or_none(t) {
                some @ Some(_) => some,
                None => return Vec::new(),
            },
            None => None,
        };
        let ix = match self.mvcc.snapshot() {
            Ok(snap) => snap,
            Err(_) => return Vec::new(), // 锁中毒：pub 钩子非 Result 签名
        };
        ix.named_ix
            .try_scan_graph(g_id, s_id, p_ord, o_id)
            .ok()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(sid, pord, oid)| {
                let s = self.nodes.decode_to_term(sid).ok()??;
                let p = match self.nodes.decode_slot_by_ordinal(pord).ok()?? {
                    Term::NamedNode(nn) => nn,
                    _ => return None,
                };
                let o = self.nodes.decode_to_term(oid).ok()??;
                Some(Quad {
                    g: Some(g.clone()),
                    s,
                    p,
                    o,
                })
            })
            .collect()
    }

    /// 测试钩子：superblock 当前状态（generation, last_ckpt_txid）——
    /// 双槽代际推进（C2）与"只推进到已提交"（M6）的断言观测点
    #[doc(hidden)]
    pub fn debug_superblock_state(&self) -> (u64, u64) {
        (
            self.super_gen.load(Ordering::SeqCst),
            self.last_ckpt.load(Ordering::SeqCst),
        )
    }

    /// Rust ownership cohort only; raw value/index/ID/WAL roots remain outside
    /// this Arc foundation and dictionary reclaim is always unauthorized.
    pub fn read_root_cohort(&self) -> Result<crate::tx::mvcc::ReadRootCohort<'_>, StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let cohort = self.mvcc.read_root_cohort()?;
        self.wal.require_recovered()?;
        Ok(cohort)
    }

    /// 测试钩子：当前已提交快照 version（Snapshot.version 单调递增的断言观测点，
    /// 批 A T6 审查收尾；锁中毒返回 0——pub 钩子非 Result 签名）
    #[doc(hidden)]
    pub fn debug_snapshot_version(&self) -> u64 {
        self.mvcc.snapshot().map(|s| s.version).unwrap_or(0)
    }

    /// 测试钩子（批 B T6）：持有当前已提交快照 Arc（快照隔离断言用——
    /// 与 DiskGraph 持 Arc 的读路径同一机制；锁中毒返回空快照，pub 钩子非 Result 签名）
    #[doc(hidden)]
    pub fn debug_snapshot(&self) -> Arc<Snapshot> {
        self.mvcc
            .snapshot()
            .unwrap_or_else(|_| Arc::new(Snapshot::default()))
    }

    /// 测试钩子（批 B T6）：当前已提交快照的 IFA 出边邻居（Term 还原）。
    /// p = None 跨谓语全部出边；s 未登记 → 空 vec
    #[doc(hidden)]
    pub fn debug_ifa_neighbors_out(&self, s: &str, p: Option<u32>) -> Vec<Term> {
        let snap = self.debug_snapshot();
        self.debug_ifa_neighbors_out_at(&snap, s, p)
    }

    /// 测试钩子（批 B T6）：指定快照上的 IFA 出边邻居（快照隔离断言用——
    /// 显式持快照 Arc 期间并发提交换的是指针，本快照内容不动）
    #[doc(hidden)]
    pub fn debug_ifa_neighbors_out_at(
        &self,
        snap: &Arc<Snapshot>,
        s: &str,
        p: Option<u32>,
    ) -> Vec<Term> {
        let Some(s_id) = self
            .nodes
            .try_lookup(&Term::NamedNode(NamedNode::new(s)))
            .ok()
            .flatten()
        else {
            return Vec::new();
        };
        snap.ifa
            .try_neighbors_out(s_id, p)
            .ok()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| self.nodes.decode_to_term(id).ok().flatten())
            .collect()
    }

    /// 测试钩子（批 B T6）：当前已提交快照的 IFA 入边邻居（入边镜像恢复断言用）
    #[doc(hidden)]
    pub fn debug_ifa_neighbors_in(&self, o: &str, p: Option<u32>) -> Vec<Term> {
        let snap = self.debug_snapshot();
        let Some(o_id) = self
            .nodes
            .try_lookup(&Term::NamedNode(NamedNode::new(o)))
            .ok()
            .flatten()
        else {
            return Vec::new();
        };
        snap.ifa
            .try_neighbors_in(o_id, p)
            .ok()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| self.nodes.decode_to_term(id).ok().flatten())
            .collect()
    }

    /// 测试钩子（批 B T6）：节点是否已切换 Edge Page（dense_nodes 标记；
    /// 切换状态恢复断言用）。s 未登记 → false
    #[doc(hidden)]
    pub fn debug_is_edge_page(&self, s: &str) -> bool {
        let snap = self.debug_snapshot();
        match self
            .nodes
            .try_lookup(&Term::NamedNode(NamedNode::new(s)))
            .ok()
            .flatten()
        {
            Some(id) => snap.ifa.try_is_edge_page(id).unwrap_or(false),
            None => false,
        }
    }

    /// checkpoint：Node 表 flush → 九索引（五索引 + IFA 双表 + Edge Page/vot）影子写+原子改名
    /// → superblock 新槽（双槽代际）→ fsync → WAL 追加 Checkpoint 记录并 sync → 截断 WAL。
    ///
    /// C1 协议次序与崩溃窗口推演（旧实现 truncate-first：第二次 checkpoint 在 truncate 后、
    /// superblock 更新前崩溃 → 旧 counts 指向被毁新文件，数据不可恢复/库不可开）：
    ///   ① 五索引各写 `<name>.tmp` 影子并 sync（tmp 写满前正式文件字节不动）
    ///   ② rename tmp → 正式（同目录原子替换；此后正式文件 = 新一代完整快照）
    ///   ③ 写 superblock 新槽（gen+1，写对侧槽位）+ sync
    ///   ④ WAL 追加 Checkpoint + sync + truncate
    /// 窗口收敛论证（配合 open 的"按文件实际页数加载 + WAL 幂等回放"）：
    ///   W1 tmp 写入中途崩溃：正式文件与 superblock 均未动，tmp 残留 open 时清理 → 收敛
    ///   W2 rename 中途（部分文件已换）：superblock 仍是旧代 counts，已换文件是新一代
    ///      完整快照；WAL 未 truncate（truncate 在最后），覆盖旧代以来全部 delta，
    ///      open 按文件实际页数加载 + 幂等回放补齐 → 收敛
    ///   W3 rename 全部完成、新槽写前崩溃：同 W2（全部文件新一代）→ 收敛
    ///   W4 新槽 torn（crc 坏）：双槽取旧代 → 同 W2；新槽 durable 后崩溃：
    ///      counts 与文件一致，WAL 增量回放幂等 → 收敛
    ///   W5 Checkpoint 记录后/truncate 中崩溃：Checkpoint 记录幂等（回放丢弃 ≤last
    ///      事务）；set_len(0) 是单次元数据调用，无中间态 → 收敛
    /// fsync 次序是正确性关键：页状态全部 durable 后才允许截断 WAL，
    /// 反过来会让崩溃窗口内的已提交事务既不在页里也不在 WAL 里（数据丢失）。
    /// （rename 后未 fsync 目录项：Rust 无便携 dir-fsync；即便 rename 元数据丢失，
    /// 文件保持旧代、counts 亦旧代，WAL 回放补齐，W2 论证同样覆盖。）
    pub fn checkpoint(&self) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::MutationEntryLive);
        let serialize = lock(&self.checkpoint_lock)?; // 同刻单 checkpoint（不变量见上）
        self.checkpoint_locked(&serialize)
    }

    /// `#194` 强制全量压缩检查点（合并冷/热段为每类至多 1 段干净 SST 并剥离全部墓碑）
    pub fn compact(&self) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let serialize = lock(&self.checkpoint_lock)?;
        if self.legacy_v7.is_some() {
            return self.checkpoint_locked(&serialize);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            crate::v8::checkpoint::checkpoint_v8_locked(
                self,
                crate::v8::CheckpointMode::FullCompact,
                &serialize,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            Err(StorageError::Unsupported)
        }
    }

    /// `#194` 全盘全块完整性巡检（验证 MANIFEST、全部 `.rci/.rdi/.rtt/.rrx/.rds/.rcd` 块 CRC、`nodes.dat`、`RST8` 与引用闭合性）
    pub fn verify_integrity(&self) -> Result<(), StorageError> {
        let _ckpt = if self.legacy_v7.is_none() {
            Some(lock(&self.checkpoint_lock)?)
        } else {
            None
        };
        let snap = self.mvcc.snapshot()?;
        if self.legacy_v7.is_some() {
            return validate_snapshot_references(
                &self.nodes,
                &snap.default_ix,
                &snap.named_ix,
                &snap.named_registry,
                &snap.reifier_ix,
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            crate::v8::verify::verify_v8_integrity(
                &self.dir,
                self.tenant,
                self.active_cold_read_mode,
                self.opts.cold_cache_max_bytes,
                &self.nodes,
                &snap,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = snap;
            Err(StorageError::Unsupported)
        }
    }

    /// `#194` 返回 `v8` 统一压缩引擎诚实磁盘、前缀压缩与冷段观测统计
    pub fn v8_storage_stats(&self) -> Result<crate::v8::V8StorageStats, StorageError> {
        let snap = self.mvcc.snapshot()?;
        let (nodes_version, nodes_record_bytes) = self.nodes.slot_version_info();
        let covered_str_len = self.nodes.str_durable_len()?;
        let prefix_count = self.nodes.snapshot_prefixes()?.len();
        let mut total_disk_bytes = 0u64;
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for ent in rd.flatten() {
                if let Ok(ft) = ent.file_type() {
                    if ft.is_file() {
                        total_disk_bytes = total_disk_bytes
                            .saturating_add(ent.metadata().map(|m| m.len()).unwrap_or(0));
                    }
                }
            }
        }
        Ok(crate::v8::V8StorageStats {
            storage_format: snap.storage_format,
            nodes_version,
            nodes_record_bytes,
            manifest_gen: self.manifest_gen.load(Ordering::SeqCst),
            manifest_seq: self.manifest_seq.load(Ordering::SeqCst),
            last_ckpt_txid: self.last_ckpt.load(Ordering::SeqCst),
            covered_str_len,
            prefix_count,
            manifest_verify_ms: self.last_manifest_verify_ms.load(Ordering::SeqCst),
            cold_ix_default_runs: snap.default_ix.core.cold_runs_slice().len(),
            cold_ix_named_runs: snap.named_ix.core.cold_runs_slice().len(),
            cold_dict_runs: self.nodes.dict_cold_run_count(),
            cold_del_count: snap.default_ix.core.hot_del_spo.len()
                + snap.named_ix.core.hot_del_gspo.len(),
            cold_dense_count: snap.ifa.dense_len(),
            total_disk_bytes,
        })
    }

    /// `#150` 阈值门控检查点（锁内二次复核 `pending_commits`，消除高并发惊群）
    pub fn checkpoint_if_needed(&self, threshold: u64) -> Result<(), StorageError> {
        let under_pressure = || {
            let dirty_pressure = if self.opts.wal_checkpoint_bytes == 0 {
                self.nodes.dirty_cold_run_count()
                    >= crate::node::dict_cold::dirty_spill::MAX_DIRTY_COLD_RUNS
            } else {
                self.nodes.dirty_cold_total_bytes()
                    >= (self.opts.wal_checkpoint_bytes / 2).max(64 * 1024 * 1024)
            };
            self.mvcc.pending_commits() >= threshold
                || (self.opts.wal_checkpoint_bytes > 0
                    && self.wal.approx_len() >= self.opts.wal_checkpoint_bytes)
                || dirty_pressure
        };
        if !under_pressure() {
            return Ok(());
        }
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let serialize = lock(&self.checkpoint_lock)?;
        if !under_pressure() {
            return Ok(());
        }
        self.checkpoint_locked(&serialize)
    }

    fn checkpoint_locked(&self, _serialize: &MutexGuard<'_, ()>) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        if self.legacy_v7.is_none() {
            #[cfg(not(target_arch = "wasm32"))]
            {
                return crate::v8::checkpoint::checkpoint_v8_locked(
                    self,
                    crate::v8::CheckpointMode::Incremental,
                    _serialize,
                );
            }
            #[cfg(target_arch = "wasm32")]
            {
                return Err(StorageError::Unsupported);
            }
        }
        let leg = self.legacy_v7.as_ref().ok_or(StorageError::Unsupported)?;
        let _freeze = lock(&self.freeze_lock)?;
        let _commit = self.mvcc.lock_commit()?;
        let _dict_freeze = lock(&self.nodes.dict_freeze_lock)?;
        let _tt_freeze = lock(&self.nodes.tt_freeze_lock)?;
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let last = self.mvcc.last_committed_txid.load(Ordering::SeqCst);
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut dict_cut =
            crate::node::dict_cold::freeze::flush_and_collect_cut(&self.nodes, &_dict_freeze)?;
        let retired_dirty_runs = std::mem::take(&mut dict_cut.retired_dirty_runs);
        let snap = self.mvcc.snapshot()?;

        // Compact cross-graph 37B rix.dat streaming shadow copy from snapshot TieredReifierIndex
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
        let (covered_rix_len, rix_count) = self
            .nodes
            .rix_compact_v7_iter(snap.reifier_ix.try_iter_all()?)?;

        // Phase 1: Prepare ALL .tmp shadow files (graphs + spo..ifa_in + ifa_store) BEFORE ckpt.intent
        let (_, tg, pg) = self.prepare_shadow_tmp("graphs.dat", |ps| {
            write_registry(ps, &snap.named_registry, snap.inventory_complete)
        })?;
        let w_spo = || self.prepare_shadow_tmp("spo.dat", |ps| snap.default_ix.write_spo_pages(ps));
        let w_pos = || self.prepare_shadow_tmp("pos.dat", |ps| snap.default_ix.write_pos_pages(ps));
        let w_osp = || self.prepare_shadow_tmp("osp.dat", |ps| snap.default_ix.write_osp_pages(ps));
        let w_gspo =
            || self.prepare_shadow_tmp("gspo.dat", |ps| snap.named_ix.write_gspo_pages(ps));
        let w_gosp =
            || self.prepare_shadow_tmp("gosp.dat", |ps| snap.named_ix.write_gosp_pages(ps));
        let w_ifa_out = || {
            self.prepare_shadow_tmp("ifa_out.dat", |ps| {
                if snap.enable_ifa {
                    snap.ifa.write_out_pages(ps)
                } else {
                    ps.truncate_pages(0)?;
                    Ok(0)
                }
            })
        };
        let w_ifa_in = || {
            self.prepare_shadow_tmp("ifa_in.dat", |ps| {
                if snap.enable_ifa {
                    if snap.ifa.is_tiered() {
                        crate::ifa::tiered::write_streaming_ifa_in(&snap.default_ix, ps, &self.dir)
                    } else {
                        snap.ifa.write_in_pages(ps)
                    }
                } else {
                    ps.truncate_pages(0)?;
                    Ok(0)
                }
            })
        };
        struct BoundedWriterSem {
            active: Mutex<usize>,
            cv: std::sync::Condvar,
            limit: usize,
        }
        struct BoundedWriterPermit<'a>(&'a BoundedWriterSem);
        impl Drop for BoundedWriterPermit<'_> {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.active.lock() {
                    *g = g.saturating_sub(1);
                    self.0.cv.notify_one();
                }
            }
        }
        impl BoundedWriterSem {
            fn acquire(&self) -> Result<Option<BoundedWriterPermit<'_>>, StorageError> {
                if self.limit == 0 || self.limit >= 7 {
                    return Ok(None);
                }
                let mut g = lock(&self.active)?;
                while *g >= self.limit {
                    g = self
                        .cv
                        .wait(g)
                        .map_err(|_| StorageError::Corruption("lock poisoned".into()))?;
                }
                *g += 1;
                Ok(Some(BoundedWriterPermit(self)))
            }
        }
        let max_w = self.opts.checkpoint_max_parallel_writers;
        let (
            (c0, t0, p0),
            (c1, t1, p1),
            (c2, t2, p2),
            (c3, t3, p3),
            (c4, t4, p4),
            (c5, t5, p5),
            (c6, t6, p6),
        ) = if max_w == 1 {
            (
                w_spo()?,
                w_pos()?,
                w_osp()?,
                w_gspo()?,
                w_gosp()?,
                w_ifa_out()?,
                w_ifa_in()?,
            )
        } else {
            let sem = BoundedWriterSem {
                active: Mutex::new(0),
                cv: std::sync::Condvar::new(),
                limit: max_w,
            };
            let run_guarded = |f: &(dyn Fn() -> Result<(u32, PathBuf, PathBuf), StorageError>
                                     + Sync)| {
                let _permit = sem.acquire()?;
                f()
            };
            std::thread::scope(|scope| -> Result<_, StorageError> {
                let h_pos = scope.spawn(|| run_guarded(&w_pos));
                let h_osp = scope.spawn(|| run_guarded(&w_osp));
                let h_gspo = scope.spawn(|| run_guarded(&w_gspo));
                let h_gosp = scope.spawn(|| run_guarded(&w_gosp));
                let h_ifa_out = scope.spawn(|| run_guarded(&w_ifa_out));
                let h_ifa_in = scope.spawn(|| run_guarded(&w_ifa_in));
                let r_spo = run_guarded(&w_spo);
                let join_err =
                    || StorageError::Corruption("checkpoint worker thread panicked".into());
                let r_pos = h_pos.join().map_err(|_| join_err())?;
                let r_osp = h_osp.join().map_err(|_| join_err())?;
                let r_gspo = h_gspo.join().map_err(|_| join_err())?;
                let r_gosp = h_gosp.join().map_err(|_| join_err())?;
                let r_ifa_out = h_ifa_out.join().map_err(|_| join_err())?;
                let r_ifa_in = h_ifa_in.join().map_err(|_| join_err())?;
                Ok((
                    r_spo?, r_pos?, r_osp?, r_gspo?, r_gosp?, r_ifa_out?, r_ifa_in?,
                ))
            })?
        };
        let prev_gen = self.super_gen.load(Ordering::SeqCst);
        let gen = prev_gen + 1;
        let (c7, c8, tmp_e, tmp_v, pending_rds) = if snap.enable_ifa {
            let rds_seq = self.cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
            crate::ifa::tiered::write_streaming_dense_and_rds_tmp(
                &self.dir,
                &snap.default_ix,
                snap.ifa.dense_hot(),
                snap.ifa.dense_cold(),
                self.opts.cold_tier_enabled,
                self.tenant,
                gen,
                rds_seq,
            )?
        } else {
            let (ce, cv, te, tv) = leg.ifa_store.prepare_shadow_tmp(&self.dir, &[])?;
            (ce, cv, te, tv, None)
        };
        #[cfg(target_arch = "wasm32")]
        let _ = &pending_rds;
        #[cfg(not(target_arch = "wasm32"))]
        let pending_rdi = if self.opts.cold_tier_enabled && !dict_cut.is_completely_empty() {
            let (seq, tmp_path, final_path) =
                crate::node::dict_cold::freeze::build_checkpoint_dict_tmp(
                    &self.nodes,
                    gen,
                    &_dict_freeze,
                    &mut dict_cut,
                )?;
            Some(crate::node::dict_cold::freeze::PendingCheckpointRdi {
                seq,
                tmp_path,
                final_path,
                super_gen: gen,
                cut: dict_cut,
            })
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let _ = (dict_cut, retired_dirty_runs);
        #[cfg(not(target_arch = "wasm32"))]
        let pending_rci = if self.opts.cold_tier_enabled
            && (!snap.default_ix.is_empty() || !snap.named_ix.is_empty())
        {
            let seq = self.cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let (tmp_rci, final_rci) =
                crate::cold::lifecycle::checkpoint_rci_paths(&self.dir, gen, seq);
            crate::cold::lifecycle::build_checkpoint_rci_tmp(
                &tmp_rci,
                self.tenant,
                gen,
                last,
                &t0,
                c0,
                &t3,
                c3,
                &snap.default_ix.core,
                &snap.named_ix.core,
            )?;
            Some((seq, tmp_rci, final_rci))
        } else {
            None
        };
        #[cfg(not(target_arch = "wasm32"))]
        let pending_rtt = if self.opts.cold_tier_enabled {
            crate::node::rdf12_cold::lifecycle::build_checkpoint_rtt_tmp(
                &self.nodes,
                gen,
                &_tt_freeze,
            )?
        } else {
            None
        };
        #[cfg(not(target_arch = "wasm32"))]
        let pending_rrx = if self.opts.cold_tier_enabled && rix_count > 0 {
            let rrx_seq = self.nodes.rdf12_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let (tmp_rrx, final_rrx) =
                crate::node::rdf12_cold::lifecycle::checkpoint_rrx_paths(&self.dir, gen, rrx_seq);
            let (hc, tc) = crate::node::rdf12_cold::format::compute_head_tail_64k_digests(
                &self.nodes.rix_path()?,
                covered_rix_len,
            )?;
            let salt_fp =
                crate::node::dict_cold::format::compute_salt_fingerprint(&tenant_salt(self.tenant));
            crate::node::rdf12_cold::builder::build_rrx_file(
                &tmp_rrx,
                None,
                true,
                true,
                gen,
                salt_fp,
                covered_rix_len,
                hc,
                tc,
                snap.reifier_ix.try_iter_all()?,
            )?;
            Some((rrx_seq, tmp_rrx, final_rrx))
        } else {
            None
        };

        // Phase 2: Persist 76B transient ckpt.intent BEFORE any official rename (Major-1)
        let prev_last_ckpt = self.last_ckpt.load(Ordering::SeqCst);
        let new_counts = [c0, c1, c2, c3, c4, c5, c6, c7, c8];
        let intent = CkptIntent {
            prev_gen,
            new_gen: gen,
            prev_last_ckpt,
            new_last_ckpt: last,
            new_counts,
        };
        intent.write_atomic(&self.dir)?;

        // Phase 3: Atomic rename barrier for graphs + spo..ifa_in + ifa_store sidecars
        leg.graphs
            .as_ref()
            .ok_or(StorageError::Unsupported)?
            .replace_with(&tg, &pg)?;
        leg.spo.replace_with(&t0, &p0)?;
        leg.pos.replace_with(&t1, &p1)?;
        leg.osp.replace_with(&t2, &p2)?;
        leg.gspo.replace_with(&t3, &p3)?;
        leg.gosp.replace_with(&t4, &p4)?;
        leg.ifa_out.replace_with(&t5, &p5)?;
        leg.ifa_in.replace_with(&t6, &p6)?;
        leg.ifa_store
            .replace_shadow_pages(&self.dir, &tmp_e, &tmp_v)?;
        if self
            .fail_checkpoint_after_intent_renames
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .is_ok()
        {
            return Err(StorageError::Corruption(
                "TEST_FAIL_AFTER_INTENT_RENAMES".into(),
            ));
        }
        sync_dir(&self.dir)?;

        // Phase 4: Write 72B superblock slot -> sync -> graph_gen -> WAL Checkpoint -> truncate -> delete ckpt.intent
        let slot = gen % 2;
        let floor = self.alloc_floor.load(Ordering::SeqCst).max(last);
        self.superblock.write_page(
            slot,
            &superblock_body(self.tenant, gen, last, new_counts, floor),
        )?;
        self.superblock.sync()?;
        crate::graph_gen::write_shadow(&self.dir, last, &snap.graph_generations)?;
        self.super_gen.store(gen, Ordering::SeqCst);
        self.last_ckpt.store(last, Ordering::SeqCst);
        self.alloc_floor.fetch_max(floor, Ordering::SeqCst);

        #[cfg(not(target_arch = "wasm32"))]
        let old_dict_state = if let Some(pending) = pending_rdi {
            let old = crate::node::dict_cold::freeze::mount_checkpoint_dict_after_sync(
                &self.nodes,
                pending,
                &_dict_freeze,
            )?;
            sync_dir(&self.dir)?;
            Some(old)
        } else {
            None
        };
        #[cfg(not(target_arch = "wasm32"))]
        let (retired_rtt_handles, active_rtt_path) = if let Some(pending) = pending_rtt {
            let (ret, keep_p) =
                crate::node::rdf12_cold::lifecycle::mount_checkpoint_rtt_after_sync(
                    &self.nodes,
                    pending,
                    &_tt_freeze,
                )?;
            sync_dir(&self.dir)?;
            (ret, Some(keep_p))
        } else {
            (Vec::new(), self.nodes.mounted_cold_rtt_path())
        };
        #[cfg(not(target_arch = "wasm32"))]
        let (
            retired_handles,
            retired_rds_handle,
            active_rds_path,
            retired_rix_handles,
            active_rrx_path,
        ) = if self.opts.cold_tier_enabled {
            let old_handles =
                crate::cold::collect_snapshot_handles(&snap.default_ix.core, &snap.named_ix.core);
            let old_rds_handle = snap.ifa.dense_cold().map(|r| Arc::clone(&r.handle));
            let old_rix_handles = snap.reifier_ix.cold_handles();
            let (cold_def, cold_nam) = if let Some((seq, tmp_rci, final_rci)) = pending_rci {
                let (rci_region_cache_bytes, _) = crate::cold::split_cold_cache_budget(
                    self.active_cold_read_mode,
                    self.opts.cold_cache_max_bytes,
                );
                let res = crate::cold::lifecycle::mount_checkpoint_rci_after_sync_with_cache(
                    &tmp_rci,
                    &final_rci,
                    gen,
                    seq,
                    self.active_cold_read_mode,
                    rci_region_cache_bytes,
                    &self.cold_counters.block_decode_count,
                    Some(&self.cold_counters.block_cache),
                )?;
                sync_dir(&self.dir)?;
                res
            } else {
                (TripleIndex::default(), GraphIndexes::default())
            };
            let (new_dense_cold, active_rds_path) = if let Some((rds_seq, tmp_rds, final_rds)) =
                pending_rds
            {
                std::fs::rename(&tmp_rds, &final_rds)?;
                sync_dir(&self.dir)?;
                let mounted_rds = Arc::new(crate::ifa::dense_cold::ColdDenseSubjects::open_file(
                    &final_rds,
                    self.active_cold_read_mode,
                    self.opts.ifa_cache_max_bytes,
                    true,
                    gen,
                    rds_seq,
                    false,
                )?);
                (Some(Some(mounted_rds)), Some(final_rds))
            } else if snap.enable_ifa
                && (old_rds_handle.is_some() || !snap.ifa.dense_hot().is_empty())
            {
                (Some(None), None)
            } else {
                (None, None)
            };
            let (new_rix_cold, active_rrx_path) =
                if let Some((rrx_seq, tmp_rrx, final_rrx)) = pending_rrx {
                    std::fs::rename(&tmp_rrx, &final_rrx)?;
                    sync_dir(&self.dir)?;
                    let rrx = Arc::new(crate::node::rdf12_cold::reader::FrozenRixRun::open_file(
                        &final_rrx,
                        self.active_cold_read_mode,
                        self.opts.rdf12_cache_max_bytes,
                        true,
                        gen,
                        rrx_seq,
                        false,
                        Arc::clone(&self.nodes.rdf12_counters.block_reads),
                        Arc::clone(&self.nodes.rdf12_counters.bloom_rejects),
                    )?);
                    (Some(vec![rrx]), Some(final_rrx))
                } else if !old_rix_handles.is_empty() || snap.reifier_ix.hot_len() > 0 {
                    (Some(Vec::new()), None)
                } else {
                    (None, None)
                };
            if !old_handles.is_empty()
                || !cold_def.is_empty()
                || !cold_nam.is_empty()
                || new_dense_cold.is_some()
                || new_rix_cold.is_some()
            {
                let installed = self.mvcc.install_cold_baseline(
                    snap.last_txid,
                    snap.cold_epoch,
                    cold_def,
                    cold_nam,
                    new_dense_cold,
                    new_rix_cold,
                )?;
                if !installed {
                    return Err(StorageError::Corruption(
                        "CHECKPOINT_COLD_BASELINE_REBASE_REJECTED".into(),
                    ));
                }
                for h in &old_handles {
                    h.set_retire_on_drop(true);
                    h.mark_retired();
                }
                if let Some(ref rh) = old_rds_handle {
                    rh.set_retire_on_drop(true);
                    rh.mark_retired();
                }
                for rh in &old_rix_handles {
                    rh.set_retire_on_drop(true);
                    rh.mark_retired();
                }
            }
            (
                old_handles,
                old_rds_handle,
                active_rds_path,
                old_rix_handles,
                active_rrx_path,
            )
        } else {
            let _ = (pending_rds, pending_rrx);
            (Vec::new(), None, None, Vec::new(), None)
        };

        self.wal
            .append(last, &WalOp::Checkpoint { last_txid: last })?;
        self.wal.sync()?;
        self.wal.truncate()?;
        match std::fs::remove_file(self.dir.join(CKPT_INTENT_FILE)) {
            Ok(()) => sync_dir(&self.dir)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StorageError::Io(e)),
        }
        *lock(&self.dict_logged)? = HashSet::with_hasher(FxBuildHasher);
        self.mvcc.reset_pending_commits();
        self.checkpoint_count.fetch_add(1, Ordering::SeqCst);
        drop(snap);
        drop(_tt_freeze);
        drop(_dict_freeze);
        drop(_commit);
        drop(_freeze);
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(old_dict) = old_dict_state {
                let keep_path = self.nodes.mounted_cold_dict_path();
                crate::node::dict_cold::freeze::finalize_retired_checkpoint_dict(
                    &self.dir,
                    gen,
                    keep_path.as_deref(),
                    old_dict,
                );
            }
            drop(retired_handles);
            drop(retired_rds_handle);
            drop(retired_rtt_handles);
            drop(retired_rix_handles);
            drop(retired_dirty_runs);
            crate::cold::lifecycle::cleanup_obsolete_checkpoint_rci(&self.dir, gen);
            crate::ifa::dense_cold::cleanup_rds_files(
                &self.dir,
                gen,
                active_rds_path.as_deref(),
                false,
            );
            crate::node::rdf12_cold::lifecycle::cleanup_orphan_rdf12_cold_files(
                &self.dir,
                gen,
                active_rtt_path.as_deref(),
                active_rrx_path.as_deref(),
                self.opts.cold_tier_enabled,
            );
        }
        Ok(())
    }

    /// C1 影子写单索引文件：tmp 写满 + sync → 返回 `(页数, tmp路径, 正式路径)`
    fn prepare_shadow_tmp(
        &self,
        name: &str,
        write_pages: impl FnOnce(&PageStore) -> Result<u32, StorageError>,
    ) -> Result<(u32, PathBuf, PathBuf), StorageError> {
        let tmp_path = self.dir.join(format!("{name}.tmp"));
        let target_path = self.dir.join(name);
        let tmp = PageStore::create_or_open(&tmp_path)?;
        let n = write_pages(&tmp)?;
        tmp.sync()?; // tmp 全量 durable 后才允许改名（窗口推演见 checkpoint 注释）
        tmp.advise_dontneed();
        Ok((n, tmp_path, target_path))
    }

    /// 批 AK（ADR-AK2）：HNSW 索引 sidecar 装载/重建便利 API。
    ///
    /// - 数据源 = 当前已提交快照（MVCC 读契约）；`graph`：None = 默认图、
    ///   Some(g) = 命名图；向量 = 该图 `(node, rena:embedding, "f1,f2,...")`
    ///   三元组、维度 ≠ `dim` 跳过（与查询面建库同语义，维度一致契约）。
    /// - 世代 = 该图 rena:embedding 三元组计数——sidecar 内嵌 (世代, 维度)
    ///   与当前快照一致 → 直接 import（免建图）；文件缺失/坏文件/不匹配 →
    ///   按快照重建并**原子回写**（`<sidecar>.tmp` 写全 + sync_all + rename——
    ///   Windows 下 std::fs::rename 携 MOVEFILE_REPLACE_EXISTING，与 checkpoint
    ///   影子写同协议）。
    /// - **不参与 SUPER_FMT_VERSION 断代门控的裁决理由**：数据主文件断代拒开
    ///   防的是「静默误读旧语义数据」；索引文件是**可再生物**（永远可从数据
    ///   主文件重建）且装载侧自带世代比对 + import 结构校验 + FNV 校验和
    ///   三重防线——坏/陈旧的唯一语义 = 重建，无静默误读面；故独立魔数
    ///   （RHNSW）+ 自有版本号（v1），open 不检查、不清理该文件（调用方
    ///   落点自管，如 --dir 下 hnsw-index.bin 或显式 sidecar 参数）。
    pub fn hnsw_sidecar(
        &self,
        dim: usize,
        graph: Option<&NamedNode>,
        sidecar: &Path,
    ) -> Result<crate::hnsw::HnswIndex<Term>, StorageError> {
        self.hnsw_sidecar_field(dim, graph, crate::hnsw::RENA_EMBEDDING, sidecar)
    }

    /// 批 CE Wave 2b（P3 #14 复合向量键）：字段参数化变体——field = 承载
    /// 谓语 IRI（缺省 rena:embedding 经 `hnsw_sidecar` 保持原签名零破坏）。
    /// sidecar 文件按字段区分（调用方路径带字段段——装配面契约）
    pub fn hnsw_sidecar_field(
        &self,
        dim: usize,
        graph: Option<&NamedNode>,
        field: &str,
        sidecar: &Path,
    ) -> Result<crate::hnsw::HnswIndex<Term>, StorageError> {
        let g = self.default_graph()?;
        let gen = g.snapshot_txid().unwrap_or(0);
        // 装载优先：世代（持久单调 txid）/维度/字段三匹配才可用（读失败 = 缓存语义，重建兜底）。
        // 批 BI（日志规范 ST3，RENA-ARCH-002）：文件存在但不匹配/损坏 →
        // WARN（性能退化线索——重建有建图开销）；文件缺失 = 首用常态，
        // 不告警（常态路径不刷屏）
        if let Ok(bytes) = std::fs::read(sidecar) {
            match crate::hnsw::HnswIndex::<Term>::import_bytes(&bytes) {
                Ok(idx) if idx.generation() == gen && idx.dim() == dim && idx.field() == field => {
                    return Ok(idx)
                }
                Ok(idx) => {
                    tracing::warn!(
                        sidecar = %sidecar.display(),
                        expected_gen = gen,
                        actual_gen = idx.generation(),
                        dim,
                        "HNSW sidecar 世代不匹配——重建回写"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        sidecar = %sidecar.display(),
                        expected_gen = gen,
                        dim,
                        "HNSW sidecar 损坏——重建回写"
                    );
                }
            }
        }
        let emb = NamedNode::new(field);
        let quads: Vec<Quad> = match graph {
            None => g.quads(None, Some(&emb), None).collect(),
            Some(gn) => g.quads_in_graph(gn, None, Some(&emb), None).collect(),
        };
        // 重建（确定性：缺省参数 + 快照扫描序 = 谓语桶扫描序）
        let mut idx = crate::hnsw::HnswIndex::new(crate::hnsw::HnswParams::default());
        idx.set_field(field); // 批 CE Wave 2b：字段自报随 export 持久化
        for q in &quads {
            if let Term::Literal(l) = &q.o {
                if let Some(v) = crate::hnsw::parse_embedding_vector(&l.lexical) {
                    if v.len() == dim {
                        idx.insert(v, q.s.clone());
                    }
                }
            }
        }
        idx.set_generation(gen);
        if self.read_only {
            return Ok(idx);
        }
        // 原子回写（影子协议：tmp durable 后 rename）
        let mut tmp = sidecar.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&idx.export_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, sidecar)?;
        Ok(idx)
    }

    /// 逻辑 Quad → 索引记录 (g, s, p_ord, o)：internalize 每字段（g=None → DEFAULT_GRAPH
    /// 哨兵；p 取 term_id_ordinal）。新 term 同步产出 DictEntry WAL 记录（调用方负责
    /// 先于 InsertBatch append；`0xA..=0xE` 内联标量永不发射 `DictEntry`）。
    fn internalize(&self, q: &Quad) -> Result<(QuadRec, Vec<WalOp>), StorageError> {
        let mut dict_ops = Vec::new();
        let salt = tenant_salt(self.tenant);
        let inline_scalars = self.nodes.inline_scalars();
        let encode = |t: &Term, dict_ops: &mut Vec<WalOp>| -> Result<u64, StorageError> {
            // 只读 try_lookup 判新：已存在或内联标量 → 直接复用 id（损坏显式上抛）
            if let Some(id) = self.nodes.try_lookup(t)? {
                return Ok(id);
            }
            let id = self.nodes.encode_term(t)?;
            if is_dict_term_id(id) {
                let enc = EncodedTerm::encode_for_format(t, &salt, inline_scalars)?;
                // hash 变体落原文（碰撞二次校验基准）；inline 字面量自带原文 → None
                let text = enc.str_key().map(|_| term_text(t));
                dict_ops.push(WalOp::DictEntry {
                    id,
                    encoded: enc.to_bytes(),
                    text,
                });
            }
            Ok(id)
        };
        let g = match &q.g {
            Some(gn) => encode(&Term::NamedNode(gn.clone()), &mut dict_ops)?,
            None => DEFAULT_GRAPH,
        };
        let s = encode(&q.s, &mut dict_ops)?;
        let p_id = encode(&Term::NamedNode(q.p.clone()), &mut dict_ops)?;
        let o = encode(&q.o, &mut dict_ops)?;
        Ok(((g, s, term_id_ordinal(p_id), o), dict_ops))
    }

    /// 批 BV（ADR-BV2）：当前已提交上界 txid（备份点取值源——装配层在
    /// 增量段拷贝前读〔先读后拷次序契约，backup.rs 模块注释〕；与 commit
    /// 推进 last_committed_txid 同一原子，M6 语义）。集群态 = apply 推进面
    /// （apply_cluster_txn 同字段）。
    pub fn committed_txid(&self) -> u64 {
        self.mvcc.last_committed_txid.load(Ordering::SeqCst)
    }

    /// `v7` 72B 超块分配水位下限（PITR 恢复后防 txid 号洞复用）
    pub fn alloc_floor(&self) -> u64 {
        self.alloc_floor.load(Ordering::SeqCst)
    }

    /// 停写 `v6` 集群目录只读无损迁移到新 `v7` 目录（零修改源目录，重放全部已提交 `raft.log` 增量）
    #[cfg(feature = "raft")]
    pub fn migrate_quiesced_v6_cluster_dir(
        src_dir: &Path,
        target_dir: &Path,
        tenant: u32,
    ) -> Result<u64, StorageError> {
        migrate_quiesced_v6_cluster_dir(src_dir, target_dir, tenant)
    }

    /// `#150` 只读观测：累计成功执行的 `Wal::sync()` 次数
    pub fn wal_sync_count(&self) -> u64 {
        self.wal.sync_count()
    }

    /// `#150` 只读观测：累计成功完成的 `checkpoint()` 次数
    pub fn checkpoint_count(&self) -> u64 {
        self.checkpoint_count.load(Ordering::SeqCst)
    }

    /// `#192` 只读观测：WAL 近似累计写入字节数
    pub fn wal_approx_len(&self) -> u64 {
        self.wal.approx_len()
    }

    /// 测试辅助：当前 `dict_logged` 去重表长度
    #[doc(hidden)]
    pub fn debug_dict_logged_len(&self) -> usize {
        lock(&self.dict_logged).map(|s| s.len()).unwrap_or(0)
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn clear_dict_logged(&self) -> Result<(), StorageError> {
        *lock(&self.dict_logged)? = HashSet::with_hasher(FxBuildHasher);
        Ok(())
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：动态库元数据文件名（数据目录内）
    fn dynamic_meta_path(&self) -> PathBuf {
        self.dir.join("rena-dataset.json")
    }
}

/// superblock 槽位 body 序列化（v7 为 72B，在 v6 64B 尾部追加 `alloc_floor: u64`）：
/// "RENA"|fmt u32|generation u64|tenant u32|last_ckpt u64|页数 u32×9|alloc_floor u64
fn superblock_body(
    tenant: u32,
    generation: u64,
    last_ckpt: u64,
    counts: [u32; 9],
    alloc_floor: u64,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(SUPERBLOCK_BODY_V7_LEN);
    body.extend_from_slice(SUPER_MAGIC);
    body.extend_from_slice(&SUPER_FMT_VERSION_V7.to_le_bytes());
    body.extend_from_slice(&generation.to_le_bytes());
    body.extend_from_slice(&tenant.to_le_bytes());
    body.extend_from_slice(&last_ckpt.to_le_bytes());
    for c in counts {
        body.extend_from_slice(&c.to_le_bytes());
    }
    body.extend_from_slice(&alloc_floor.to_le_bytes());
    body
}

fn existing_storage_format(dir: &Path, tenant: u32) -> Result<u32, StorageError> {
    let ps = PageStore::open_readonly(&dir.join("superblock.dat"))?;
    let mut best: Option<(u64, u32)> = None;
    for pid in 0..ps.page_count()?.min(2) {
        let Ok(page) = ps.read_page(pid) else {
            continue;
        };
        let body = &page[PAGE_HEADER_SIZE..];
        if &body[..4] != SUPER_MAGIC {
            return Err(StorageError::Corruption("invalid superblock magic".into()));
        }
        if u32::from_le_bytes(body[16..20].try_into().unwrap()) != tenant {
            return Err(StorageError::Corruption("tenant mismatch".into()));
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let generation = u64::from_le_bytes(body[8..16].try_into().unwrap());
        if best.is_none_or(|(old, _)| generation > old) {
            best = Some((generation, fmt));
        }
    }
    best.map(|(_, fmt)| fmt)
        .ok_or_else(|| StorageError::Corruption("no valid superblock slot".into()))
}

/// 只读读取 `superblock.dat` 最优有效槽元信息：`(storage_format, last_ckpt_txid, alloc_floor)`
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn read_superblock_meta_readonly(dir: &Path) -> Result<(u32, u64, u64), StorageError> {
    let ps = PageStore::open_readonly(&dir.join("superblock.dat"))?;
    let mut best: Option<(u64, u32, u64, u64)> = None;
    for pid in 0..ps.page_count()?.min(2) {
        let Ok(page) = ps.read_page(pid) else {
            continue;
        };
        let body = &page[PAGE_HEADER_SIZE..];
        if &body[..4] != SUPER_MAGIC {
            return Err(StorageError::Corruption("invalid superblock magic".into()));
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let generation = u64::from_le_bytes(body[8..16].try_into().unwrap());
        let last_ckpt = u64::from_le_bytes(body[20..28].try_into().unwrap());
        let alloc_floor = if fmt >= SUPER_FMT_VERSION_V7 {
            u64::from_le_bytes(body[64..72].try_into().unwrap()).max(last_ckpt)
        } else {
            last_ckpt
        };
        if best.is_none_or(|(old, _, _, _)| generation > old) {
            best = Some((generation, fmt, last_ckpt, alloc_floor));
        }
    }
    best.map(|(_, fmt, last_ckpt, floor)| (fmt, last_ckpt, floor))
        .ok_or_else(|| StorageError::Corruption("no valid superblock slot".into()))
}

/// 若目录当前为 `v7`/`v8` 且 `new_alloc_floor > 当前槽位 alloc_floor`，写入对侧槽位固化新水位并 sync 目录
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn update_v7_superblock_alloc_floor(
    dir: &Path,
    new_alloc_floor: u64,
) -> Result<(), StorageError> {
    let sb_path = dir.join("superblock.dat");
    let ro = PageStore::open_readonly(&sb_path)?;
    let mut best_v7: Option<(u64, u32, u32, u64, [u32; 9], u64)> = None;
    let mut best_v8: Option<crate::v8::SuperblockV8> = None;
    for pid in 0..ro.page_count()?.min(2) {
        let Ok(page) = ro.read_page(pid) else {
            continue;
        };
        let body = &page[PAGE_HEADER_SIZE..];
        if &body[..4] != SUPER_MAGIC {
            return Err(StorageError::Corruption("invalid superblock magic".into()));
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        if fmt == SUPER_FMT_VERSION {
            let sb8 = crate::v8::SuperblockV8::decode(body)?;
            if best_v8.is_none_or(|old| sb8.generation > old.generation) {
                best_v8 = Some(sb8);
            }
            continue;
        }
        let generation = u64::from_le_bytes(body[8..16].try_into().unwrap());
        let tenant = u32::from_le_bytes(body[16..20].try_into().unwrap());
        let last_ckpt = u64::from_le_bytes(body[20..28].try_into().unwrap());
        let mut counts = [0u32; 9];
        for (i, c) in counts.iter_mut().enumerate() {
            *c = u32::from_le_bytes(body[28 + i * 4..32 + i * 4].try_into().unwrap());
        }
        let raw_floor = if fmt >= SUPER_FMT_VERSION_V7 {
            u64::from_le_bytes(body[64..72].try_into().unwrap())
        } else {
            0
        };
        if best_v7.is_none_or(|(old, _, _, _, _, _)| generation > old) {
            best_v7 = Some((generation, fmt, tenant, last_ckpt, counts, raw_floor));
        }
    }
    drop(ro);
    if let Some(mut sb8) = best_v8 {
        if new_alloc_floor <= sb8.alloc_floor {
            return Ok(());
        }
        sb8.generation = sb8
            .generation
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("superblock generation overflow".into()))?;
        sb8.alloc_floor = new_alloc_floor;
        let sb = PageStore::create_or_open(&sb_path)?;
        sb.write_page(sb8.generation % 2, &sb8.encode())?;
        sb.sync()?;
        sync_dir(dir)?;
        return Ok(());
    }
    let Some((gen, fmt, tenant, last_ckpt, counts, old_floor)) = best_v7 else {
        return Err(StorageError::Corruption("no valid superblock slot".into()));
    };
    if fmt < SUPER_FMT_VERSION_V7 || new_alloc_floor <= old_floor {
        return Ok(());
    }
    let next_gen = gen
        .checked_add(1)
        .ok_or_else(|| StorageError::Corruption("superblock generation overflow".into()))?;
    let body = superblock_body(tenant, next_gen, last_ckpt, counts, new_alloc_floor);
    let sb = PageStore::create_or_open(&sb_path)?;
    sb.write_page(next_gen % 2, &body)?;
    sb.sync()?;
    sync_dir(dir)?;
    Ok(())
}

/// 停写 `v6`/`v7` 集群目录只读无损迁移到全新 `v8` 目录：
/// 要求 `target_dir` 不存在、`src_dir` 为带 `raft/` 且 `wal.log` 为空的 `v6`/`v7` 目录，
/// 重放全部 `e.index <= hard_state.commit` 且严格单调的 `txn.txid > sb_last_ckpt_txid` 已提交增量，
/// 并推进新 `v8` 目录 `committed_txid` / `alloc_floor` 至 `final_txid`（不向 `src_dir` 写任何字节）。
#[cfg(feature = "raft")]
pub fn migrate_quiesced_v6_cluster_dir(
    src_dir: &Path,
    target_dir: &Path,
    tenant: u32,
) -> Result<u64, StorageError> {
    if target_dir.exists() {
        return Err(StorageError::Corruption(
            "migrate_quiesced_v6_cluster_dir 目标目录已存在".into(),
        ));
    }
    let fmt = existing_storage_format(src_dir, tenant)?;
    if !matches!(fmt, 6 | SUPER_FMT_VERSION_V7) {
        return Err(StorageError::Corruption(format!(
            "migrate_quiesced_v6_cluster_dir 仅支持 v6/v7 源目录，实得 v{fmt}"
        )));
    }
    let raft_dir = src_dir.join(crate::raft::RAFT_DIR);
    if !raft_dir.exists() {
        return Err(StorageError::Corruption(
            "migrate_quiesced_v6_cluster_dir 源目录缺少 raft/ 子目录".into(),
        ));
    }
    let wal_path = src_dir.join("wal.log");
    if wal_path.exists() {
        let meta = std::fs::metadata(&wal_path)?;
        if meta.len() != 0 {
            return Err(StorageError::Corruption(
                "停写集群源目录 wal.log 非空，存在未收敛本地 WAL 写".into(),
            ));
        }
    }
    let (_sb_fmt, sb_last_ckpt_txid, _sb_floor) = read_superblock_meta_readonly(src_dir)?;
    let (hard_state, _trunc_meta, entries) = crate::raft::read_readonly_raft_state(&raft_dir)?;

    let mut pending_txns = Vec::new();
    let mut prev_committed_txid: Option<u64> = None;
    let mut last_replayed_txid = 0u64;
    for e in &entries {
        if e.index > hard_state.commit {
            break;
        }
        if e.get_entry_type() != raft::eraftpb::EntryType::EntryNormal || e.data.is_empty() {
            continue;
        }
        let (kind, _hdr_txid, _) = crate::raft::codec::TxnEntryDecoder::header(&e.data)
            .map_err(|err| StorageError::Corruption(format!("v6 raft entry 头非法: {err}")))?;
        match kind {
            crate::raft::codec::EntryKind::TxnBatch => {
                let txn =
                    crate::raft::codec::TxnEntryDecoder::decode_ops(&e.data).map_err(|err| {
                        StorageError::Corruption(format!("v6 raft entry 解码失败: {err}"))
                    })?;
                if let Some(prev) = prev_committed_txid {
                    if txn.txid <= prev {
                        return Err(StorageError::Corruption(format!(
                            "raft.log 已提交事务 txid 非严格单调递增: {} <= {}",
                            txn.txid, prev
                        )));
                    }
                }
                prev_committed_txid = Some(txn.txid);
                if txn.txid > sb_last_ckpt_txid {
                    last_replayed_txid = txn.txid;
                    pending_txns.push(txn);
                }
            }
            crate::raft::codec::EntryKind::NoOp | crate::raft::codec::EntryKind::ConfChange => {}
            crate::raft::codec::EntryKind::TxnBatchV7 => {
                if fmt == 6 {
                    return Err(StorageError::Corruption(
                        "v6 源目录 raft.log 不得出现 v7 entry kind".into(),
                    ));
                }
                let txn =
                    crate::raft::codec::TxnEntryDecoder::decode_ops(&e.data).map_err(|err| {
                        StorageError::Corruption(format!("v7 raft entry 解码失败: {err}"))
                    })?;
                if let Some(prev) = prev_committed_txid {
                    if txn.txid <= prev {
                        return Err(StorageError::Corruption(format!(
                            "raft.log 已提交事务 txid 非严格单调递增: {} <= {}",
                            txn.txid, prev
                        )));
                    }
                }
                prev_committed_txid = Some(txn.txid);
                if txn.txid > sb_last_ckpt_txid {
                    last_replayed_txid = txn.txid;
                    pending_txns.push(txn);
                }
            }
        }
    }

    let src_ds = if fmt == 6 {
        DiskDataset::open_legacy_v6_readonly(src_dir, tenant)?
    } else {
        DiskDataset::open_legacy_v7_readonly(src_dir, tenant)?
    };
    let mut replayed_snap = (*src_ds.mvcc.snapshot()?).clone();
    for txn in &pending_txns {
        let _ = crate::raft::apply::apply_txn_ops_with_rix(
            &mut replayed_snap,
            &src_ds.nodes,
            &txn.ops,
        )?;
    }
    let inv_complete = replayed_snap.inventory_complete;
    let view = DiskGraph::new(Arc::new(replayed_snap), Arc::clone(&src_ds.nodes), None);
    let source_quads = view.strict_quads_for_migration()?;
    let graph_names: Vec<NamedNode> = if inv_complete {
        view.complete_named_graphs(usize::MAX)?
    } else {
        view.named_graphs().collect()
    };
    drop(view);
    drop(src_ds);

    let destination = DiskDataset::open(target_dir, tenant)?;
    if !inv_complete {
        destination
            .mvcc
            .commit_apply(0, |snap| snap.inventory_complete = false)?;
        destination.checkpoint()?;
    }
    if !graph_names.is_empty() || !source_quads.is_empty() {
        let mut tx = destination.begin_write()?;
        for g in &graph_names {
            tx.create_graph(g)?;
        }
        for q in &source_quads {
            tx.insert(q)?;
        }
        tx.commit()?;
    }
    let final_txid = sb_last_ckpt_txid.max(last_replayed_txid);
    if destination.committed_txid() < final_txid {
        destination.mvcc.commit_apply(final_txid, |snap| {
            snap.last_txid = snap.last_txid.max(final_txid);
        })?;
    }
    let floor_txid = final_txid.max(destination.committed_txid());
    destination.calibrate_cluster_watermark(floor_txid);
    destination.checkpoint()?;

    let copied = destination.default_graph()?;
    let before: HashSet<_> = source_quads.into_iter().collect();
    let after: HashSet<_> = copied.strict_quads_for_migration()?.into_iter().collect();
    if before != after {
        return Err(StorageError::Corruption(
            "v6 cluster migration physical quad parity mismatch".into(),
        ));
    }
    let meta = src_dir.join("rena-dataset.json");
    if meta.exists() {
        std::fs::copy(meta, target_dir.join("rena-dataset.json"))?;
    }
    Ok(destination.committed_txid())
}

pub(crate) fn write_registry(
    ps: &PageStore,
    registry: &im::OrdSet<u64>,
    complete: bool,
) -> Result<u32, StorageError> {
    ps.truncate_pages(0)?;
    let ids: Vec<_> = registry.iter().copied().collect();
    let mut pages = 0;
    for chunk in ids.chunks(500) {
        let mut body = Vec::with_capacity(2 + chunk.len() * 8);
        body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        body.push(u8::from(complete));
        for id in chunk {
            body.extend_from_slice(&id.to_le_bytes());
        }
        ps.write_page(pages, &body)?;
        pages += 1;
    }
    if pages == 0 {
        ps.write_page(0, &[0, 0, u8::from(complete)])?;
        pages = 1;
    }
    Ok(pages as u32)
}

pub(crate) fn load_registry(ps: &PageStore) -> Result<(im::OrdSet<u64>, bool), StorageError> {
    let mut completeness = None;
    let mut registry = im::OrdSet::new();
    if ps.page_count()? == 0 {
        return Err(StorageError::Corruption("empty registry file".into()));
    }
    for pid in 0..ps.page_count()? {
        let page = ps.read_page(pid)?;
        let body = &page[PAGE_HEADER_SIZE..];
        let count = u16::from_le_bytes(body[..2].try_into().unwrap()) as usize;
        if body[2] > 1 || completeness.is_some_and(|v| v != (body[2] == 1)) {
            return Err(StorageError::Corruption(
                "invalid inventory provenance".into(),
            ));
        }
        completeness = Some(body[2] == 1);
        if count > 500 {
            return Err(StorageError::Corruption("invalid registry page".into()));
        }
        for b in body[3..3 + count * 8].chunks_exact(8) {
            let id = u64::from_le_bytes(b.try_into().unwrap());
            if id == DEFAULT_GRAPH || registry.contains(&id) {
                return Err(StorageError::Corruption("invalid registry graph id".into()));
            }
            registry.insert(id);
        }
    }
    Ok((registry, completeness.unwrap_or(false)))
}

fn apply_quad_batch(
    d: &mut TripleIndex,
    n: &mut GraphIndexes,
    ifa: &mut IfaSnapshot,
    enable_ifa: bool,
    qs: &[QuadRec],
    is_insert: bool,
) -> Result<(), StorageError> {
    let mut def_ops = Vec::new();
    for &(g, s, p, o) in qs {
        if g == DEFAULT_GRAPH {
            def_ops.push((is_insert, s, p, o));
        } else if is_insert {
            n.try_insert(g, s, p, o)?;
        } else {
            n.try_remove(g, s, p, o)?;
        }
    }
    crate::ifa::apply_default_ix_ops_with_ifa(d, ifa, enable_ifa, &def_ops, false)
}

/// 已提交 InsertBatch 应用进内存索引：g == DEFAULT_GRAPH → 默认图三索引 + IFA 邻接
pub(crate) fn apply_insert(
    d: &mut TripleIndex,
    n: &mut GraphIndexes,
    ifa: &mut IfaSnapshot,
    enable_ifa: bool,
    qs: &[QuadRec],
) -> Result<(), StorageError> {
    apply_quad_batch(d, n, ifa, enable_ifa, qs, true)
}

/// 从 WAL `InsertBatch` / `RemoveBatch` 更新跨图 `Snapshot::reifier_ix`
pub(crate) fn apply_rix_from_quads(
    nodes: &NodeStore,
    reifier_ix: &mut crate::node::rdf12_cold::TieredReifierIndex,
    qs: &[QuadRec],
    attach: bool,
) -> Result<(), StorageError> {
    let Some(rid) = nodes.try_lookup_named_node(RDFS_REIFIES)? else {
        return Ok(());
    };
    let rord = term_id_ordinal(rid);
    let salt = nodes.salt_copy();
    let inline_scalars = nodes.inline_scalars();
    for &(g, s, p, o) in qs {
        if p != rord || !is_dict_term_id(o) || term_id_type(o) != TAG_TRIPLE_TERM {
            continue;
        }
        let Some(Term::Triple(tt)) = nodes.decode_to_term(o)? else {
            continue;
        };
        let tt_hash = EncodedTerm::encode_for_format(&Term::Triple(tt), &salt, inline_scalars)?
            .payload_hash();
        if attach {
            reifier_ix.try_insert(tt_hash, s, g)?;
        } else {
            reifier_ix.try_remove(tt_hash, s, g)?;
        }
    }
    Ok(())
}

/// `< 7` 只读自愈：从最终 `default_ix` + `named_ix` 全量内存重建跨图 `reifier_ix`
fn rebuild_reifier_ix_from_indexes(
    nodes: &NodeStore,
    default_ix: &TripleIndex,
    named_ix: &GraphIndexes,
    reifier_ix: &mut crate::node::rdf12_cold::TieredReifierIndex,
) -> Result<(), StorageError> {
    let Some(rid) = nodes.try_lookup_named_node(RDFS_REIFIES)? else {
        return Ok(());
    };
    let rord = term_id_ordinal(rid) as u64;
    let salt = nodes.salt_copy();
    let inline_scalars = nodes.inline_scalars();
    for r_res in default_ix.try_iter_spo() {
        let r = r_res?;
        if r.b != rord || !is_dict_term_id(r.c) || term_id_type(r.c) != TAG_TRIPLE_TERM {
            continue;
        }
        if let Some(Term::Triple(tt)) = nodes.decode_to_term(r.c)? {
            let tt_hash = EncodedTerm::encode_for_format(&Term::Triple(tt), &salt, inline_scalars)?
                .payload_hash();
            reifier_ix.try_insert(tt_hash, r.a, DEFAULT_GRAPH)?;
        }
    }
    for r_res in named_ix.try_iter_gspo() {
        let r = r_res?;
        if r.b != rord || !is_dict_term_id(r.c) || term_id_type(r.c) != TAG_TRIPLE_TERM {
            continue;
        }
        if let Some(Term::Triple(tt)) = nodes.decode_to_term(r.c)? {
            let tt_hash = EncodedTerm::encode_for_format(&Term::Triple(tt), &salt, inline_scalars)?
                .payload_hash();
            reifier_ix.try_insert(tt_hash, r.a, r.g)?;
        }
    }
    Ok(())
}

/// 已提交 RemoveBatch 应用进内存索引（同 apply_insert 的图分流 + IFA 同步）
pub(crate) fn apply_remove(
    d: &mut TripleIndex,
    n: &mut GraphIndexes,
    ifa: &mut IfaSnapshot,
    enable_ifa: bool,
    qs: &[QuadRec],
) -> Result<(), StorageError> {
    apply_quad_batch(d, n, ifa, enable_ifa, qs, false)
}

/// 默认图读视图：持有 MVCC 快照 Arc（快照隔离——并发 commit 换指针不影响本视图）
/// + Node 表 Arc（字典只增，旧快照引用的 TermId 永不被新提交挤掉）
pub struct DiskGraph {
    snap: Arc<Snapshot>,
    nodes: Arc<NodeStore>,
    /// `#148`（H5）：冷读介质损坏错误通道（正常路径零锁零开销，遇首错置位并中止迭代）
    scan_error_flag: AtomicBool,
    scan_error: Mutex<Option<StorageError>>,
    // Last field drops after actual snapshot Arc; its callback only tries the
    // same registry root and a constant-size retirement sweep.
    _read_root_owner: Option<crate::tx::mvcc::SnapshotRootLease>,
}

impl DiskGraph {
    fn new(
        snap: Arc<Snapshot>,
        nodes: Arc<NodeStore>,
        read_root_owner: Option<crate::tx::mvcc::SnapshotRootLease>,
    ) -> Self {
        Self {
            snap,
            nodes,
            scan_error_flag: AtomicBool::new(false),
            scan_error: Mutex::new(None),
            _read_root_owner: read_root_owner,
        }
    }

    #[inline]
    fn has_scan_error(&self) -> bool {
        self.scan_error_flag.load(Ordering::Acquire)
    }

    #[cold]
    fn record_scan_error(&self, err: StorageError) {
        if let Ok(mut slot) = self.scan_error.lock() {
            if slot.is_none() {
                *slot = Some(err);
                self.scan_error_flag.store(true, Ordering::Release);
            }
        } else {
            self.scan_error_flag.store(true, Ordering::Release);
        }
    }

    /// 严格解码单条 quad（用于迁移与物理导出，直接保留原始 Corruption/Io 错误）
    fn decode_quad_strict(
        &self,
        g: Option<NamedNode>,
        sid: u64,
        pord: u32,
        oid: u64,
    ) -> Result<Option<Quad>, StorageError> {
        let Some(s) = self.nodes.decode_to_term(sid)? else {
            return Ok(None);
        };
        let p = match self.nodes.decode_slot_by_ordinal(pord)? {
            Some(Term::NamedNode(nn)) => nn,
            _ => return Ok(None),
        };
        let Some(o) = self.nodes.decode_to_term(oid)? else {
            return Ok(None);
        };
        Ok(Some(Quad { g, s, p, o }))
    }

    /// Migration validates every stored record, including legacy views whose
    /// historical inventory is incomplete. Never silently skip dictionary misses.
    fn strict_quads_for_migration(&self) -> Result<Vec<Quad>, StorageError> {
        let mut out = Vec::new();
        for rec_res in self.snap.default_ix.try_iter_spo() {
            let rec = rec_res?;
            out.push(
                self.decode_quad_strict(None, rec.a, rec.b as u32, rec.c)?
                    .ok_or_else(|| {
                        StorageError::Corruption(
                            "migration source contains undecodable quad".into(),
                        )
                    })?,
            );
        }
        for rec_res in self.snap.named_ix.try_iter_gspo() {
            let rec = rec_res?;
            let graph = match self.nodes.decode_to_term(rec.g)? {
                Some(Term::NamedNode(graph)) => graph,
                _ => {
                    return Err(StorageError::Corruption(
                        "migration source contains undecodable graph name".into(),
                    ))
                }
            };
            out.push(
                self.decode_quad_strict(Some(graph), rec.a, rec.b as u32, rec.c)?
                    .ok_or_else(|| {
                        StorageError::Corruption(
                            "migration source contains undecodable quad".into(),
                        )
                    })?,
            );
        }
        Ok(out)
    }
    /// Like `decode_quad_with_known`, plus optional iterator-local reuse of consecutive matching
    /// subject IDs (full SPO/GSPO scans) and a 32-slot direct-mapped predicate cache.
    #[allow(clippy::too_many_arguments)]
    fn decode_quad_with_known_cached(
        &self,
        g: Option<NamedNode>,
        known_s: Option<&Term>,
        known_p: Option<&NamedNode>,
        known_o: Option<&Term>,
        last_s: Option<&mut Option<(u64, Term)>>,
        p_cache: Option<&mut [Option<(u32, NamedNode)>; 32]>,
        sid: u64,
        pord: u32,
        oid: u64,
    ) -> Option<Quad> {
        if self.has_scan_error() {
            return None;
        }
        let s = match known_s {
            Some(t) => t.clone(),
            None => match last_s {
                Some(slot) => match slot {
                    Some((id, t)) if *id == sid => t.clone(),
                    _ => match self.nodes.decode_to_term(sid) {
                        Ok(Some(t)) => {
                            *slot = Some((sid, t.clone()));
                            t
                        }
                        Ok(None) => return None,
                        Err(e) => {
                            self.record_scan_error(e);
                            return None;
                        }
                    },
                },
                None => match self.nodes.decode_to_term(sid) {
                    Ok(Some(t)) => t,
                    Ok(None) => return None,
                    Err(e) => {
                        self.record_scan_error(e);
                        return None;
                    }
                },
            },
        };
        let p = match known_p {
            Some(nn) => nn.clone(),
            None => match p_cache {
                Some(cache) => {
                    let slot = &mut cache[(pord as usize) & 31];
                    match slot {
                        Some((ord, nn)) if *ord == pord => nn.clone(),
                        _ => match self.nodes.decode_slot_by_ordinal(pord) {
                            Ok(Some(Term::NamedNode(nn))) => {
                                *slot = Some((pord, nn.clone()));
                                nn
                            }
                            Ok(_) => return None,
                            Err(e) => {
                                self.record_scan_error(e);
                                return None;
                            }
                        },
                    }
                }
                None => match self.nodes.decode_slot_by_ordinal(pord) {
                    Ok(Some(Term::NamedNode(nn))) => nn,
                    Ok(_) => return None,
                    Err(e) => {
                        self.record_scan_error(e);
                        return None;
                    }
                },
            },
        };
        let o = match known_o {
            Some(t) => t.clone(),
            None => match self.nodes.decode_to_term(oid) {
                Ok(Some(t)) => t,
                Ok(None) => return None,
                Err(e) => {
                    self.record_scan_error(e);
                    return None;
                }
            },
        };
        Some(Quad { g, s, p, o })
    }
}

struct DecodeTermCursor<I> {
    inner: I,
    nodes: Arc<NodeStore>,
}

impl<I: Iterator<Item = Result<u64, StorageError>>> Iterator for DecodeTermCursor<I> {
    type Item = Result<Term, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        let id = match self.inner.next()? {
            Ok(id) => id,
            Err(e) => return Some(Err(e)),
        };
        match self.nodes.decode_to_term(id) {
            Ok(Some(t)) => Some(Ok(t)),
            Ok(None) => Some(Err(StorageError::DictMiss(format!("TermId {id:#x} 缺失")))),
            Err(e) => Some(Err(e)),
        }
    }
}

impl Graph for DiskGraph {
    fn has_named_graph_registry(&self) -> bool {
        self.snap.storage_format >= 6
    }
    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        if !self.has_named_graph_registry() {
            return None;
        }
        match self.nodes.try_lookup_named_node(&graph.0) {
            Ok(opt) => Some(opt.is_some_and(|id| self.snap.named_registry.contains(&id))),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }
    fn snapshot_txid(&self) -> Option<u64> {
        Some(self.snap.last_txid)
    }
    fn graph_generation(&self, graph: Option<&NamedNode>) -> Option<u64> {
        let g_id = match graph {
            None => DEFAULT_GRAPH,
            Some(gn) => match self.nodes.try_lookup_named_node(&gn.0) {
                Ok(Some(id)) => id,
                Ok(None) => return Some(0),
                Err(e) => {
                    self.record_scan_error(e);
                    return None;
                }
            },
        };
        Some(self.snap.graph_generations.get(&g_id).copied().unwrap_or(0))
    }
    fn inventory_complete(&self) -> bool {
        self.snap.inventory_complete
    }
    fn storage_format(&self) -> Option<u32> {
        Some(self.snap.storage_format)
    }
    fn complete_named_graphs(&self, limit: usize) -> Result<Vec<NamedNode>, StorageError> {
        let mut names = Vec::new();
        self.visit_named_graphs(limit, &mut |name| {
            names.push(name);
            Ok(())
        })?;
        Ok(names)
    }
    fn visit_named_graphs(
        &self,
        limit: usize,
        visitor: &mut dyn FnMut(NamedNode) -> Result<(), StorageError>,
    ) -> Result<usize, StorageError> {
        if !self.inventory_complete() {
            return Err(StorageError::Unsupported);
        }
        if self.snap.named_registry.len() > limit {
            return Err(StorageError::ExportLimitExceeded("named graphs"));
        }
        for id in self.snap.named_registry.iter() {
            match self.nodes.decode_to_term(*id)? {
                Some(Term::NamedNode(name)) => visitor(name)?,
                _ => {
                    return Err(StorageError::Corruption(
                        "undecodable named graph identity".into(),
                    ))
                }
            }
        }
        Ok(self.snap.named_registry.len())
    }
    fn physical_quads(&self, limit: usize) -> Result<Vec<Quad>, StorageError> {
        self.physical_quads_guarded(limit, &mut || Ok(()))
    }
    fn physical_quads_guarded(
        &self,
        limit: usize,
        check: &mut dyn FnMut() -> Result<(), StorageError>,
    ) -> Result<Vec<Quad>, StorageError> {
        let mut quads = Vec::new();
        self.visit_physical_quads(
            limit,
            &mut |quad| {
                quads.push(quad);
                Ok(())
            },
            check,
        )?;
        Ok(quads)
    }
    fn visit_physical_quads(
        &self,
        limit: usize,
        visitor: &mut dyn FnMut(Quad) -> Result<(), StorageError>,
        check: &mut dyn FnMut() -> Result<(), StorageError>,
    ) -> Result<usize, StorageError> {
        check()?;
        if !self.inventory_complete() {
            return Err(StorageError::Unsupported);
        }
        let mut count = 0usize;
        for step in self
            .snap
            .default_ix
            .try_iter_spo()
            .map(|r| r.map(|_| ()))
            .chain(self.snap.named_ix.try_iter_gspo().map(|r| r.map(|_| ())))
            .take(limit.saturating_add(1))
        {
            step?;
            if count.is_multiple_of(1024) {
                check()?;
            }
            count += 1;
        }
        if count > limit {
            return Err(StorageError::ExportLimitExceeded("quads"));
        }
        let mut visited = 0usize;
        for rec_res in self.snap.default_ix.try_iter_spo() {
            let rec = rec_res?;
            if visited.is_multiple_of(1024) {
                check()?;
            }
            visitor(
                self.decode_quad_strict(None, rec.a, rec.b as u32, rec.c)?
                    .ok_or_else(|| StorageError::Corruption("undecodable physical quad".into()))?,
            )?;
            visited += 1;
        }
        for rec_res in self.snap.named_ix.try_iter_gspo() {
            let rec = rec_res?;
            if visited.is_multiple_of(1024) {
                check()?;
            }
            let graph = match self.nodes.decode_to_term(rec.g)? {
                Some(Term::NamedNode(graph)) if self.snap.named_registry.contains(&rec.g) => graph,
                _ => {
                    return Err(StorageError::Corruption(
                        "quad graph missing inventory identity".into(),
                    ))
                }
            };
            visitor(
                self.decode_quad_strict(Some(graph), rec.a, rec.b as u32, rec.c)?
                    .ok_or_else(|| StorageError::Corruption("undecodable physical quad".into()))?,
            )?;
            visited += 1;
        }
        check()?;
        Ok(visited)
    }
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let try_lookup_or_err = |t: &Term| match self.nodes.try_lookup(t) {
            Ok(opt) => Some(opt),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        };
        let s_id = match s {
            Some(t) => match try_lookup_or_err(t) {
                Some(Some(id)) => Some(id),
                _ => return Box::new(std::iter::empty()),
            },
            None => None,
        };
        let p_ord = match p {
            Some(nn) => match self.nodes.try_lookup_named_node(&nn.0) {
                Ok(Some(id)) => Some(term_id_ordinal(id)),
                Ok(None) => return Box::new(std::iter::empty()),
                Err(e) => {
                    self.record_scan_error(e);
                    return Box::new(std::iter::empty());
                }
            },
            None => None,
        };
        let o_id = match o {
            Some(t) => match try_lookup_or_err(t) {
                Some(Some(id)) => Some(id),
                _ => return Box::new(std::iter::empty()),
            },
            None => None,
        };
        let recs = self.snap.default_ix.try_scan_iter(s_id, p_ord, o_id);
        let s_owned = s.cloned();
        let p_owned = p.cloned();
        let o_owned = o.cloned();
        let cache_s = s_id.is_none() && p_ord.is_none() && o_id.is_none();
        let cache_p = p_ord.is_none();
        let mut last_s: Option<(u64, Term)> = None;
        let mut p_cache: [Option<(u32, NamedNode)>; 32] = std::array::from_fn(|_| None);
        Box::new(recs.filter_map(move |res| match res {
            Ok((sid, pord, oid)) => self.decode_quad_with_known_cached(
                None,
                s_owned.as_ref(),
                p_owned.as_ref(),
                o_owned.as_ref(),
                cache_s.then_some(&mut last_s),
                cache_p.then_some(&mut p_cache),
                sid,
                pord,
                oid,
            ),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }))
    }

    /// 命名图读视图（批 B/D 接口调和）：graph-first 前缀扫描 `named_ix.scan_graph`，
    /// 逻辑与 debug_scan_named 相同但落在 DiskGraph 读视图上（持快照 Arc + Node 表 Arc，
    /// 无需新建 MVCC 快照）。g 未登记 → 空迭代器；s/p/o 任一绑定 miss → 空迭代器。
    /// 批 BJ（ADR-BJ3，R2）：同 quads 的 decode 惰性化
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let try_lookup_or_err = |t: &Term| match self.nodes.try_lookup(t) {
            Ok(opt) => Some(opt),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        };
        let g_id = match self.nodes.try_lookup_named_node(&g.0) {
            Ok(Some(id)) => id,
            Ok(None) => return Box::new(std::iter::empty()),
            Err(e) => {
                self.record_scan_error(e);
                return Box::new(std::iter::empty());
            }
        };
        let s_id = match s {
            Some(t) => match try_lookup_or_err(t) {
                Some(Some(id)) => Some(id),
                _ => return Box::new(std::iter::empty()),
            },
            None => None,
        };
        let p_ord = match p {
            Some(nn) => match self.nodes.try_lookup_named_node(&nn.0) {
                Ok(Some(id)) => Some(term_id_ordinal(id)),
                Ok(None) => return Box::new(std::iter::empty()),
                Err(e) => {
                    self.record_scan_error(e);
                    return Box::new(std::iter::empty());
                }
            },
            None => None,
        };
        let o_id = match o {
            Some(t) => match try_lookup_or_err(t) {
                Some(Some(id)) => Some(id),
                _ => return Box::new(std::iter::empty()),
            },
            None => None,
        };
        // 批 BL·其四：scan_graph_iter 惰性取数——decode 链整体不物化，
        // execute_scan 的 cap 早停在 id 层即停（旧 scan_graph 整桶 collect，
        // LIMIT 1 也支付 (g,p) 桶全额物化税——@10M NEXT 桶 ~1M 记录 ~16ms）
        let recs = self
            .snap
            .named_ix
            .try_scan_graph_iter(g_id, s_id, p_ord, o_id);
        let g_owned = g.clone();
        let s_owned = s.cloned();
        let p_owned = p.cloned();
        let o_owned = o.cloned();
        let cache_s = s_id.is_none() && p_ord.is_none() && o_id.is_none();
        let cache_p = p_ord.is_none();
        let mut last_s: Option<(u64, Term)> = None;
        let mut p_cache: [Option<(u32, NamedNode)>; 32] = std::array::from_fn(|_| None);
        Box::new(recs.filter_map(move |res| match res {
            Ok((sid, pord, oid)) => self.decode_quad_with_known_cached(
                Some(g_owned.clone()),
                s_owned.as_ref(),
                p_owned.as_ref(),
                o_owned.as_ref(),
                cache_s.then_some(&mut last_s),
                cache_p.then_some(&mut p_cache),
                sid,
                pord,
                oid,
            ),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }))
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        let mut graphs = Vec::new();
        for &id in self.snap.named_registry.iter() {
            match self.nodes.decode_to_term(id) {
                Ok(Some(Term::NamedNode(nn))) => graphs.push(nn),
                Ok(_) => {}
                Err(e) => {
                    self.record_scan_error(e);
                    break;
                }
            }
        }
        Box::new(graphs.into_iter())
    }

    fn count_quads(&self, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> usize {
        if s.is_none() && p.is_none() && o.is_none() {
            return self.snap.default_ix.len();
        }
        let try_lookup_or_zero = |t: &Term| match self.nodes.try_lookup(t) {
            Ok(opt) => Some(opt),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        };
        let s_id = match s {
            Some(t) => match try_lookup_or_zero(t) {
                Some(Some(id)) => Some(id),
                _ => return 0,
            },
            None => None,
        };
        let p_ord = match p {
            Some(nn) => match self.nodes.try_lookup_named_node(&nn.0) {
                Ok(Some(id)) => Some(term_id_ordinal(id)),
                Ok(None) => return 0,
                Err(e) => {
                    self.record_scan_error(e);
                    return 0;
                }
            },
            None => None,
        };
        let o_id = match o {
            Some(t) => match try_lookup_or_zero(t) {
                Some(Some(id)) => Some(id),
                _ => return 0,
            },
            None => None,
        };
        match self.snap.default_ix.try_count(s_id, p_ord, o_id) {
            Ok(c) => c,
            Err(e) => {
                self.record_scan_error(e);
                0
            }
        }
    }

    /// 批 BL（ADR-BL1，COUNT 免物化）：命名图模式计数覆写——四字段 lookup
    /// （miss → 0）+ GraphIndexes::count_graph（索引前缀 range 长度，零 decode
    /// 零物化）。语义 = scan_graph 路由的计数等位（GSPO/GOSP/GPSO 三臂同选）。
    fn count_quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> usize {
        let try_lookup_or_zero = |t: &Term| match self.nodes.try_lookup(t) {
            Ok(opt) => Some(opt),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        };
        let g_id = match self.nodes.try_lookup_named_node(&g.0) {
            Ok(Some(id)) => id,
            Ok(None) => return 0,
            Err(e) => {
                self.record_scan_error(e);
                return 0;
            }
        };
        let s_id = match s {
            Some(t) => match try_lookup_or_zero(t) {
                Some(Some(id)) => Some(id),
                _ => return 0,
            },
            None => None,
        };
        let p_ord = match p {
            Some(nn) => match self.nodes.try_lookup_named_node(&nn.0) {
                Ok(Some(id)) => Some(term_id_ordinal(id)),
                Ok(None) => return 0,
                Err(e) => {
                    self.record_scan_error(e);
                    return 0;
                }
            },
            None => None,
        };
        let o_id = match o {
            Some(t) => match try_lookup_or_zero(t) {
                Some(Some(id)) => Some(id),
                _ => return 0,
            },
            None => None,
        };
        match self.snap.named_ix.try_count_graph(g_id, s_id, p_ord, o_id) {
            Ok(c) => c,
            Err(e) => {
                self.record_scan_error(e);
                0
            }
        }
    }

    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        match self.nodes.try_lookup_named_node(&g.0) {
            Ok(Some(g_id)) => Some(self.snap.named_ix.graph_nonempty(g_id)),
            Ok(None) => Some(false),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }

    fn count_graph_triples(&self, graph: Option<&NamedNode>) -> Option<usize> {
        match graph {
            None => Some(self.snap.default_ix.len()),
            Some(gn) => match self.nodes.try_lookup_named_node(&gn.0) {
                Ok(Some(g_id)) => {
                    match self.snap.named_ix.try_count_graph(g_id, None, None, None) {
                        Ok(c) => Some(c),
                        Err(e) => {
                            self.record_scan_error(e);
                            None
                        }
                    }
                }
                Ok(None) => Some(0),
                Err(e) => {
                    self.record_scan_error(e);
                    None
                }
            },
        }
    }

    fn count_all_triples(&self) -> Option<usize> {
        Some(
            self.snap
                .default_ix
                .len()
                .saturating_add(self.snap.named_ix.total_len()),
        )
    }

    /// 批 BJ（ADR-BJ2，R2）：谓语级统计原始快照——TermId 键直接聚合；`#192` 起委托有界内存与大图冷块步长抽样收集器。
    fn raw_stats(&self) -> Option<crate::dataset::RawPredicateStats> {
        match crate::stats_collect::collect_disk_raw_stats(&self.snap, &self.nodes) {
            Ok(stats) => Some(stats),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }

    fn len(&self) -> usize {
        self.snap.default_ix.len()
    }

    fn resolve_graph_pred_ids(&self, g: Option<&NamedNode>, p: &NamedNode) -> ResolvedGraphPred {
        let g_id = match g {
            None => DEFAULT_GRAPH,
            Some(gn) => match self.nodes.try_lookup_named_node(&gn.0) {
                Ok(Some(id)) => id,
                Ok(None) => return ResolvedGraphPred::NotFound,
                Err(e) => {
                    self.record_scan_error(e);
                    return ResolvedGraphPred::NotFound;
                }
            },
        };
        let p_id = match self.nodes.try_lookup_named_node(&p.0) {
            Ok(Some(id)) => id,
            Ok(None) => return ResolvedGraphPred::NotFound,
            Err(e) => {
                self.record_scan_error(e);
                return ResolvedGraphPred::NotFound;
            }
        };
        ResolvedGraphPred::Found(g_id, term_id_ordinal(p_id))
    }

    fn resolve_graph_id(&self, g: Option<&NamedNode>) -> crate::ResolvedGraphId {
        match g {
            None => crate::ResolvedGraphId::Found(DEFAULT_GRAPH),
            Some(gn) => match self.nodes.try_lookup_named_node(&gn.0) {
                Ok(Some(id)) => crate::ResolvedGraphId::Found(id),
                Ok(None) => crate::ResolvedGraphId::NotFound,
                Err(e) => {
                    self.record_scan_error(e);
                    crate::ResolvedGraphId::NotFound
                }
            },
        }
    }

    fn resolve_term_id(&self, t: &Term) -> ResolvedTermId {
        match self.nodes.try_lookup(t) {
            Ok(Some(id)) => ResolvedTermId::Found(id),
            Ok(None) => ResolvedTermId::NotFound,
            Err(e) => {
                self.record_scan_error(e);
                ResolvedTermId::NotFound
            }
        }
    }

    fn take_scan_error(&self) -> Option<StorageError> {
        if !self.scan_error_flag.load(Ordering::Acquire) {
            return None;
        }
        self.scan_error_flag.store(false, Ordering::Release);
        match self.scan_error.lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => Some(StorageError::Corruption("scan_error lock poisoned".into())),
        }
    }

    fn for_each_pred_object_by_id(
        &self,
        g_id: u64,
        s: &Term,
        f: &mut dyn FnMut(NamedNode, Term),
    ) -> bool {
        let s_id = match self.nodes.try_lookup(s) {
            Ok(Some(id)) => id,
            Ok(None) => return true,
            Err(e) => {
                self.record_scan_error(e);
                return false;
            }
        };
        let mut last_p: Option<(u32, NamedNode)> = None;
        let mut emit_pair = |p_ord: u32, o_id: u64| {
            if self.has_scan_error() {
                return;
            }
            let p_nn = match &last_p {
                Some((ord, nn)) if *ord == p_ord => nn.clone(),
                _ => match self.nodes.decode_slot_by_ordinal(p_ord) {
                    Ok(Some(Term::NamedNode(nn))) => {
                        last_p = Some((p_ord, nn.clone()));
                        nn
                    }
                    Ok(_) => return,
                    Err(e) => {
                        self.record_scan_error(e);
                        return;
                    }
                },
            };
            match self.nodes.decode_to_term(o_id) {
                Ok(Some(o_term)) => f(p_nn, o_term),
                Ok(None) => {}
                Err(e) => self.record_scan_error(e),
            }
        };
        if g_id == DEFAULT_GRAPH {
            if let Err(e) = self
                .snap
                .default_ix
                .try_for_each_pred_object_id(s_id, &mut emit_pair)
            {
                self.record_scan_error(e);
            }
        } else if let Err(e) =
            self.snap
                .named_ix
                .try_for_each_pred_object_id(g_id, s_id, &mut emit_pair)
        {
            self.record_scan_error(e);
        }
        !self.has_scan_error()
    }

    fn for_each_subject_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        o: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let o_id = match self.nodes.try_lookup(o) {
            Ok(Some(id)) => id,
            Ok(None) => return true,
            Err(e) => {
                self.record_scan_error(e);
                return false;
            }
        };
        if g_id == DEFAULT_GRAPH {
            if let Err(e) = self
                .snap
                .default_ix
                .try_for_each_subject_id(p_ord, o_id, |sid| {
                    if self.has_scan_error() {
                        return;
                    }
                    match self.nodes.decode_to_term(sid) {
                        Ok(Some(term)) => f(term),
                        Ok(None) => {}
                        Err(e) => self.record_scan_error(e),
                    }
                })
            {
                self.record_scan_error(e);
            }
        } else if let Err(e) =
            self.snap
                .named_ix
                .try_for_each_subject_id(g_id, p_ord, o_id, |sid| {
                    if self.has_scan_error() {
                        return;
                    }
                    match self.nodes.decode_to_term(sid) {
                        Ok(Some(term)) => f(term),
                        Ok(None) => {}
                        Err(e) => self.record_scan_error(e),
                    }
                })
        {
            self.record_scan_error(e);
        }
        !self.has_scan_error()
    }

    fn for_each_object_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        s: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let s_id = match self.nodes.try_lookup(s) {
            Ok(Some(id)) => id,
            Ok(None) => return true,
            Err(e) => {
                self.record_scan_error(e);
                return false;
            }
        };
        if g_id == DEFAULT_GRAPH {
            if let Err(e) = self
                .snap
                .default_ix
                .try_for_each_object_id(s_id, p_ord, |oid| {
                    if self.has_scan_error() {
                        return;
                    }
                    match self.nodes.decode_to_term(oid) {
                        Ok(Some(term)) => f(term),
                        Ok(None) => {}
                        Err(e) => self.record_scan_error(e),
                    }
                })
            {
                self.record_scan_error(e);
            }
        } else if let Err(e) = self
            .snap
            .named_ix
            .try_for_each_object_id(g_id, s_id, p_ord, |oid| {
                if self.has_scan_error() {
                    return;
                }
                match self.nodes.decode_to_term(oid) {
                    Ok(Some(term)) => f(term),
                    Ok(None) => {}
                    Err(e) => self.record_scan_error(e),
                }
            })
        {
            self.record_scan_error(e);
        }
        !self.has_scan_error()
    }

    fn contains_by_ids(&self, g_id: u64, p_ord: u32, s: &Term, o: &Term) -> Option<bool> {
        let s_id = match self.nodes.try_lookup(s) {
            Ok(Some(id)) => id,
            Ok(None) => return Some(false),
            Err(e) => {
                self.record_scan_error(e);
                return None;
            }
        };
        let o_id = match self.nodes.try_lookup(o) {
            Ok(Some(id)) => id,
            Ok(None) => return Some(false),
            Err(e) => {
                self.record_scan_error(e);
                return None;
            }
        };
        let found = if g_id == DEFAULT_GRAPH {
            self.snap.default_ix.try_contains(s_id, p_ord, o_id)
        } else {
            self.snap.named_ix.try_contains(g_id, s_id, p_ord, o_id)
        };
        match found {
            Ok(b) => Some(b),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }

    fn count_pred_up_to(&self, g_id: u64, p_ord: u32, limit: usize) -> Option<usize> {
        let cnt = if g_id == DEFAULT_GRAPH {
            self.snap.default_ix.try_count_pred_up_to(p_ord, limit)
        } else {
            self.snap.named_ix.try_count_pred_up_to(g_id, p_ord, limit)
        };
        match cnt {
            Ok(c) => Some(c),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }

    fn open_pred_object_range_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> Option<PredObjectRangeCursor> {
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(
                self.snap
                    .default_ix
                    .open_pred_object_range_cursor(p_ord, ranges, descending),
            )
        } else {
            Box::new(
                self.snap
                    .named_ix
                    .open_pred_object_range_cursor(g_id, p_ord, ranges, descending),
            )
        })
    }

    fn open_subject_pred_object_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        s: &Term,
    ) -> Option<TermCursor> {
        let s_id = match self.nodes.try_lookup(s) {
            Ok(Some(id)) => id,
            Ok(None) => return Some(Box::new(std::iter::empty())),
            Err(e) => return Some(Box::new(std::iter::once(Err(e)))),
        };
        let nodes = Arc::clone(&self.nodes);
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(DecodeTermCursor {
                inner: self
                    .snap
                    .default_ix
                    .open_subject_pred_object_cursor(s_id, p_ord),
                nodes,
            })
        } else {
            Box::new(DecodeTermCursor {
                inner: self
                    .snap
                    .named_ix
                    .open_subject_pred_object_cursor(g_id, s_id, p_ord),
                nodes,
            })
        })
    }

    fn open_object_pred_subject_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        o: &Term,
    ) -> Option<TermCursor> {
        let o_id = match self.nodes.try_lookup(o) {
            Ok(Some(id)) => id,
            Ok(None) => return Some(Box::new(std::iter::empty())),
            Err(e) => return Some(Box::new(std::iter::once(Err(e)))),
        };
        let nodes = Arc::clone(&self.nodes);
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(DecodeTermCursor {
                inner: self
                    .snap
                    .default_ix
                    .open_object_pred_subject_cursor(p_ord, o_id),
                nodes,
            })
        } else {
            Box::new(DecodeTermCursor {
                inner: self
                    .snap
                    .named_ix
                    .open_object_pred_subject_cursor(g_id, p_ord, o_id),
                nodes,
            })
        })
    }

    fn decode_term_id(&self, id: crate::dataset::NodeId) -> Result<Option<Term>, StorageError> {
        self.nodes.decode_to_term(id)
    }

    fn decode_term_ids_batch(
        &self,
        ids: &[crate::dataset::NodeId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        self.nodes.decode_term_ids_batch(ids, out)
    }

    fn supports_native_term_ids(&self) -> bool {
        true
    }

    fn named_graph_ids(&self) -> Option<Vec<u64>> {
        // B-04：直读 named_registry（完整包含 CREATE/CLEAR GRAPH 空具名图，与 named_graphs() 同源）
        Some(self.snap.named_registry.iter().copied().collect())
    }

    fn open_id_scan_cursor(
        &self,
        g_id: u64,
        s: Option<NodeId>,
        p_ord: Option<u32>,
        o: Option<NodeId>,
    ) -> Option<RawTripleCursor> {
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(self.snap.default_ix.open_id_scan_cursor(s, p_ord, o))
        } else {
            Box::new(self.snap.named_ix.open_id_scan_cursor(g_id, s, p_ord, o))
        })
    }

    fn open_subject_pred_object_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        s_id: NodeId,
    ) -> Option<RawIdCursor> {
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(
                self.snap
                    .default_ix
                    .open_subject_pred_object_cursor(s_id, p_ord),
            )
        } else {
            Box::new(
                self.snap
                    .named_ix
                    .open_subject_pred_object_cursor(g_id, s_id, p_ord),
            )
        })
    }

    fn supports_native_seek_wcoj(&self) -> bool {
        true
    }

    fn open_seek_wcoj_cursor(
        &self,
        g_id: u64,
        kind: crate::cold::seek::SeekIndexKind,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Option<Box<dyn crate::cold::seek::SeekableKeyCursor>> {
        Some(crate::cold::seek::open_snapshot_seek_cursor(
            &self.snap, g_id, kind, lo, hi,
        ))
    }

    fn open_object_pred_subject_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        o_id: NodeId,
    ) -> Option<RawIdCursor> {
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(
                self.snap
                    .default_ix
                    .open_object_pred_subject_cursor(p_ord, o_id),
            )
        } else {
            Box::new(
                self.snap
                    .named_ix
                    .open_object_pred_subject_cursor(g_id, p_ord, o_id),
            )
        })
    }

    fn open_subject_pred_object_pair_id_cursor(
        &self,
        g_id: u64,
        s_id: NodeId,
    ) -> Option<RawPredObjCursor> {
        Some(if g_id == DEFAULT_GRAPH {
            Box::new(
                self.snap
                    .default_ix
                    .open_subject_pred_object_pair_cursor(s_id),
            )
        } else {
            Box::new(
                self.snap
                    .named_ix
                    .open_subject_pred_object_pair_cursor(g_id, s_id),
            )
        })
    }

    fn contains_raw_ids(&self, g_id: u64, s_id: NodeId, p_ord: u32, o_id: NodeId) -> Option<bool> {
        let found = if g_id == DEFAULT_GRAPH {
            self.snap.default_ix.try_contains(s_id, p_ord, o_id)
        } else {
            self.snap.named_ix.try_contains(g_id, s_id, p_ord, o_id)
        };
        match found {
            Ok(b) => Some(b),
            Err(e) => {
                self.record_scan_error(e);
                None
            }
        }
    }

    fn pred_ord_to_term_id(&self, p_ord: u32) -> Result<Option<NodeId>, StorageError> {
        let Some(id) = self.nodes.live_id_by_ordinal(p_ord)? else {
            return Ok(None);
        };
        if term_id_type(id) == TAG_NAMED_NODE {
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    fn term_id_to_pred_ord(&self, p_id: NodeId) -> Result<Option<u32>, StorageError> {
        if !is_dict_term_id(p_id) || term_id_type(p_id) != TAG_NAMED_NODE {
            return Ok(None);
        }
        if self.nodes.is_live_dict_id(p_id)? {
            Ok(Some(term_id_ordinal(p_id)))
        } else {
            Ok(None)
        }
    }

    fn supports_inline_ordered_scalars(&self) -> bool {
        self.snap.storage_format >= 7
    }

    fn inspect_pred_object_tags(&self, g_id: u64, p_ord: u32) -> Option<PredObjectTagMask> {
        if self.snap.storage_format < 7 {
            return None;
        }
        let check_range = |lo: u64, hi: u64| -> Option<bool> {
            let res = if g_id == DEFAULT_GRAPH {
                self.snap
                    .default_ix
                    .try_has_pred_object_in_range(p_ord, lo, hi)
            } else {
                self.snap
                    .named_ix
                    .try_has_pred_object_in_range(g_id, p_ord, lo, hi)
            };
            match res {
                Ok(b) => Some(b),
                Err(e) => {
                    self.record_scan_error(e);
                    None
                }
            }
        };
        let tag_bounds = |tag: u8| {
            let lo = (tag as u64) << 60;
            (lo, lo | INLINE_PAYLOAD_MASK)
        };
        let (bool_lo, bool_hi) = tag_bounds(INLINE_TAG_BOOLEAN);
        let (int_lo, int_hi) = tag_bounds(INLINE_TAG_INTEGER);
        let (dec_lo, dec_hi) = tag_bounds(INLINE_TAG_DECIMAL);
        let (dbl_lo, dbl_hi) = tag_bounds(INLINE_TAG_DOUBLE);
        let (dt_lo, dt_hi) = tag_bounds(INLINE_TAG_DATETIME);
        Some(PredObjectTagMask {
            has_dict: check_range(0x0000_0000_0000_0000, 0x9FFF_FFFF_FFFF_FFFF)?
                || check_range(0xF000_0000_0000_0000, 0xFFFF_FFFF_FFFF_FFFF)?,
            has_bool: check_range(bool_lo, bool_hi)?,
            has_int: check_range(int_lo, int_hi)?,
            has_dec: check_range(dec_lo, dec_hi)?,
            has_dbl: check_range(dbl_lo, dbl_hi)?,
            has_dt: check_range(dt_lo, dt_hi)?,
        })
    }

    fn try_reifiers_of(&self, tt: &Term) -> Result<Option<Vec<Term>>, StorageError> {
        let th = EncodedTerm::encode_for_format(
            tt,
            &self.nodes.salt_copy(),
            self.nodes.inline_scalars(),
        )?
        .payload_hash();
        let pairs = self.snap.reifier_ix.try_lookup_by_tt(th)?;
        if pairs.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (reifier_id, _graph_id) in pairs {
            if seen.insert(reifier_id) {
                match self.nodes.decode_to_term(reifier_id)? {
                    Some(term) => out.push(term),
                    None => {
                        return Err(StorageError::DictMiss(format!(
                            "reifier_ix reifier TermId {reifier_id:#x} 缺失"
                        )));
                    }
                }
            }
        }
        Ok(Some(out))
    }

    fn parallel_read_handle(&self) -> Option<Arc<dyn crate::dataset::NativeReadHandle>> {
        Some(Arc::new(crate::cold::batch_probe::DiskReadHandle::new(
            Arc::clone(&self.snap),
            Arc::clone(&self.nodes),
        )))
    }

    fn group_count_by_pred_object(
        &self,
        g_id: u64,
        p_ord: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        if g_id == DEFAULT_GRAPH {
            self.snap
                .default_ix
                .try_group_count_by_pred_object(p_ord, max_groups)
        } else {
            self.snap
                .named_ix
                .try_group_count_by_pred_object(g_id, p_ord, max_groups)
        }
    }
}

/// 写事务：单写者门凭证 + 有序 ops 缓冲（先删后插语义由顺序回放保证）+
/// 本事务独立记录 new_terms（T5 审查坑：不靠 lookup 判新发 DictEntry，见 encode_in_tx）
pub struct DiskTx {
    dataset_instance_id: u64,
    tenant: u32,
    dir: PathBuf,
    opts: DiskOptions,
    active_cold_read_mode: ColdReadMode,
    freeze_lock: Arc<Mutex<()>>,
    cold_seq: Arc<AtomicU64>,
    cold_counters: Arc<ColdRuntimeCounters>,
    nodes: Arc<NodeStore>,
    wal: Arc<Wal>,
    #[cfg(feature = "owned-io-fault-tests")]
    owned_commit_fault: Arc<OwnedCommitFaultState>,
    mvcc: Arc<MvccCore>,
    dict_logged: Arc<Mutex<HashSet<u64, FxBuildHasher>>>,
    group_committer: Arc<WalGroupCommitter>,
    write_delta_ring: Arc<Mutex<WriteDeltaRing>>,
    /// begin_write 时的基线快照（存在性判定基线 + 本事务 ops 顺序回放 = read-your-writes）
    base: Arc<Snapshot>,
    _read_root_owner: Option<crate::tx::mvcc::SnapshotRootLease>,
    /// 有序写集：(is_insert, (g, s, p_ord, o))；同 quad 后写覆盖先写
    ops: Vec<(bool, QuadRec)>,
    graph_states: HashMap<u64, bool>,
    /// 可见性 overlay：本事务每 quad 的最后写入状态（true=存在，false=已删）。
    overlay: HashMap<QuadRec, bool, FxBuildHasher>,
    /// 本事务需落 WAL 的 DictEntry（先于 InsertBatch/RemoveBatch append）
    new_terms: Vec<WalOp>,
    /// 跨图 reifier 反查增量（commit 时追加 `37B` `rix.dat` 并在快照发布——`(tt_hash, reifier_id, graph_id, attach)`）
    rix_ops: Vec<(u128, u64, u64, bool)>,
    /// new_terms 对应的 TermId（commit 成功后并入 dict_logged）
    logged_ids: Vec<u64>,
    /// 事务内已知已记入 dict_logged（或本事务已 emit DictEntry）的 TermId（免重复抢 dict_logged 锁）
    known_logged: HashSet<u64, FxBuildHasher>,
    /// 事务内最近命中的命名图缓存（IRI → TermId），消除重复 NamedNode 构造与查表
    last_graph: Option<(String, u64)>,
    /// 事务内谓语 IRI → (predicate_id, predicate_ordinal) 缓存
    pred_cache: HashMap<String, (u64, u32), FxBuildHasher>,
    /// 事务内 NamedNode IRI → TermId 缓存（加速同一分片重复主/客体 IRI 编码，上限 65,536）
    iri_cache: HashMap<String, u64, FxBuildHasher>,
    /// 事务内相邻同主语缓存（Turtle/RDF 文档常按主语聚集三元组）
    last_subject: Option<(Term, u64)>,
    /// 最近查过的命名图在基线快照中是否不存在（跳过空基线图的 B-tree contains 检查）
    base_empty_graph: Option<(u64, bool)>,
    /// 事务开始时的 NodeStore next_ordinal（>= 此值的新分配 TermId 必不在基线快照中，可跳过 base_contains）
    base_next_ordinal: u32,
    /// 写门凭证：Drop 复位（commit 成败/事务放弃均释放，允许后续写者进入）
    _permit: WritePermit,
}

impl DiskTx {
    /// 确认 term 是否需发射 DictEntry：新分配 term 必不在 dict_logged 中（免锁）；
    /// 已存在 term 先查事务内 known_logged，miss 时查一次 dict_logged 并缓存
    fn record_dict_if_needed(
        &mut self,
        id: u64,
        enc: &EncodedTerm,
        was_new: bool,
        text_fn: impl FnOnce() -> Option<String>,
    ) -> Result<(), StorageError> {
        if !is_dict_term_id(id) {
            return Ok(());
        }
        if !was_new {
            if self.known_logged.contains(&id) {
                return Ok(());
            }
            if lock(&self.dict_logged)?.contains(&id) {
                self.known_logged.insert(id);
                return Ok(());
            }
        }
        let text = enc.str_key().and_then(|_| text_fn());
        self.new_terms.push(WalOp::DictEntry {
            id,
            encoded: enc.to_bytes(),
            text,
        });
        self.logged_ids.push(id);
        self.known_logged.insert(id);
        Ok(())
    }

    /// 编码并登记 DictEntry（如需）。T5 审查坑修复：判据仍为"该 id 是否已被已提交 WAL
    /// DictEntry 覆盖"（dict_logged，checkpoint flush 后清空重计）
    fn encode_in_tx(&mut self, t: &Term) -> Result<u64, StorageError> {
        let (id, enc, was_new) = self.nodes.encode_term_with_flag(t)?;
        self.record_dict_if_needed(id, &enc, was_new, || Some(term_text(t)))?;
        Ok(id)
    }

    /// NamedNode 快速编码入账：免构造临时 `Term::NamedNode(String)` 并命中事务内 iri_cache 跳过锁
    fn encode_named_node_in_tx(&mut self, iri: &str) -> Result<u64, StorageError> {
        if let Some(&id) = self.iri_cache.get(iri) {
            return Ok(id);
        }
        let (id, enc, was_new) = self.nodes.encode_named_node_with_flag(iri)?;
        self.record_dict_if_needed(id, &enc, was_new, || Some(iri.to_owned()))?;
        if self.iri_cache.len() < 65_536 {
            self.iri_cache.insert(iri.to_owned(), id);
        }
        Ok(id)
    }

    fn resolve_tx_graph_id(&mut self, graph: Option<&NamedNode>) -> Result<u64, StorageError> {
        match graph {
            Some(gn) => {
                if let Some((cached_iri, cached_id)) = &self.last_graph {
                    if cached_iri == &gn.0 {
                        return Ok(*cached_id);
                    }
                }
                let id = self.encode_named_node_in_tx(&gn.0)?;
                self.last_graph = Some((gn.0.clone(), id));
                Ok(id)
            }
            None => Ok(DEFAULT_GRAPH),
        }
    }

    fn insert_quad_inner(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        let g = self.resolve_tx_graph_id(quad.g.as_ref())?;
        if g != DEFAULT_GRAPH {
            self.graph_states.insert(g, true);
        }
        self.insert_quad_with_graph(g, quad)
    }

    fn insert_quad_with_graph(&mut self, g: u64, quad: &Quad) -> Result<bool, StorageError> {
        let s = if let Some((cached_s, cached_id)) = &self.last_subject {
            if cached_s == &quad.s {
                *cached_id
            } else {
                let id = match &quad.s {
                    Term::NamedNode(nn) => self.encode_named_node_in_tx(&nn.0)?,
                    other => self.encode_in_tx(other)?,
                };
                self.last_subject = Some((quad.s.clone(), id));
                id
            }
        } else {
            let id = match &quad.s {
                Term::NamedNode(nn) => self.encode_named_node_in_tx(&nn.0)?,
                other => self.encode_in_tx(other)?,
            };
            self.last_subject = Some((quad.s.clone(), id));
            id
        };
        let p_ord = if let Some(&(_pid, ord)) = self.pred_cache.get(&quad.p.0) {
            ord
        } else {
            let pid = self.encode_named_node_in_tx(&quad.p.0)?;
            let ord = term_id_ordinal(pid);
            self.pred_cache.insert(quad.p.0.clone(), (pid, ord));
            ord
        };
        let o = match &quad.o {
            Term::NamedNode(nn) => self.encode_named_node_in_tx(&nn.0)?,
            other => self.encode_in_tx(other)?,
        };
        let rec: QuadRec = (g, s, p_ord, o);
        match self.overlay.entry(rec) {
            std::collections::hash_map::Entry::Occupied(mut ent) => {
                if *ent.get() {
                    return Ok(false);
                }
                *ent.get_mut() = true;
            }
            std::collections::hash_map::Entry::Vacant(ent) => {
                let any_new_term = (is_dict_term_id(s)
                    && term_id_ordinal(s) >= self.base_next_ordinal)
                    || p_ord >= self.base_next_ordinal
                    || (is_dict_term_id(o) && term_id_ordinal(o) >= self.base_next_ordinal)
                    || (g != DEFAULT_GRAPH
                        && is_dict_term_id(g)
                        && term_id_ordinal(g) >= self.base_next_ordinal);
                if !any_new_term
                    && Self::base_contains_with(&self.base, &mut self.base_empty_graph, &rec)?
                {
                    return Ok(false);
                }
                ent.insert(true);
            }
        }
        self.ops.push((true, rec));
        // 跨图 reifier 反查挂接（commit 时写入 37B RIX 与快照）
        if quad.p.0 == RDFS_REIFIES && matches!(quad.o, Term::Triple(_)) {
            let th = EncodedTerm::encode_for_format(
                &quad.o,
                &tenant_salt(self.tenant),
                self.nodes.inline_scalars(),
            )?
            .payload_hash();
            self.rix_ops.push((th, s, g, true));
        }
        Ok(true)
    }

    fn base_contains_with(
        base: &Snapshot,
        base_empty_graph: &mut Option<(u64, bool)>,
        rec: &QuadRec,
    ) -> Result<bool, StorageError> {
        let &(g, s, p, o) = rec;
        if g == DEFAULT_GRAPH {
            base.default_ix.try_contains(s, p, o)
        } else {
            let empty_in_base = match *base_empty_graph {
                Some((cg, empty)) if cg == g => empty,
                _ => {
                    let empty = !base.named_registry.contains(&g);
                    *base_empty_graph = Some((g, empty));
                    empty
                }
            };
            if empty_in_base {
                return Ok(false);
            }
            base.named_ix.try_contains(g, s, p, o)
        }
    }

    /// 存在性判定 = 本事务 overlay（最后写入状态，O(1) 命中）miss 则查基线快照。
    /// overlay 内后写覆盖先写：先删后插 → true，先插后删 → false
    fn visible(&mut self, rec: &QuadRec) -> Result<bool, StorageError> {
        if let Some(&exists) = self.overlay.get(rec) {
            return Ok(exists);
        }
        Self::base_contains_with(&self.base, &mut self.base_empty_graph, rec)
    }
}

impl WriteTx for DiskTx {
    fn create_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let id = self.encode_in_tx(&Term::NamedNode(graph.clone()))?;
        let exists = self
            .graph_states
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.base.named_registry.contains(&id));
        self.graph_states.insert(id, true);
        Ok(!exists)
    }

    fn drop_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let Some(id) = self.nodes.try_lookup_named_node(&graph.0)? else {
            return Ok(false);
        };
        let exists = self
            .graph_states
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.base.named_registry.contains(&id));
        if !exists {
            return Ok(false);
        }
        let mut records: HashSet<_> = self
            .base
            .named_ix
            .try_scan_graph_iter(id, None, None, None)
            .map(|r| r.map(|(s, p, o)| (id, s, p, o)))
            .collect::<Result<_, _>>()?;
        records.extend(self.overlay.keys().filter(|r| r.0 == id).copied());
        let mut to_remove = Vec::with_capacity(records.len());
        for rec in records {
            if self.visible(&rec)? {
                to_remove.push(rec);
            }
        }

        // Two-stage drop_graph: validate/decode all RIX updates BEFORE mutating ops/overlay/graph_states
        let mut pending_rix: Vec<(u128, u64, u64, bool)> = Vec::new();
        if let Some(reifies_id) = self.nodes.try_lookup_named_node(RDFS_REIFIES)? {
            let rord = term_id_ordinal(reifies_id);
            let salt = tenant_salt(self.tenant);
            let inline_scalars = self.nodes.inline_scalars();
            for &(g, s, p_ord, o) in &to_remove {
                if p_ord != rord {
                    continue;
                }
                match self.nodes.decode_slot_by_ordinal(p_ord)? {
                    Some(Term::NamedNode(nn)) if nn.0 == RDFS_REIFIES => {}
                    Some(_) => {
                        return Err(StorageError::Corruption(format!(
                            "drop_graph 谓语槽位 {p_ord} 不匹配 rdf:reifies"
                        )));
                    }
                    None => {
                        return Err(StorageError::DictMiss(format!(
                            "drop_graph 谓语槽位 {p_ord} 缺失"
                        )));
                    }
                }
                if self.nodes.decode_to_term(s)?.is_none() {
                    return Err(StorageError::DictMiss(format!(
                        "drop_graph reifier TermId {s:#x} 缺失"
                    )));
                }
                if is_dict_term_id(o) && term_id_type(o) == TAG_TRIPLE_TERM {
                    let tt = match self.nodes.decode_to_term(o)? {
                        Some(Term::Triple(tt)) => tt,
                        Some(_) => {
                            return Err(StorageError::Corruption(format!(
                                "drop_graph TripleTerm TermId {o:#x} 解码非 Triple"
                            )));
                        }
                        None => {
                            return Err(StorageError::DictMiss(format!(
                                "drop_graph TripleTerm TermId {o:#x} 缺失"
                            )));
                        }
                    };
                    let th =
                        EncodedTerm::encode_for_format(&Term::Triple(tt), &salt, inline_scalars)?
                            .payload_hash();
                    pending_rix.push((th, s, g, false));
                }
            }
        }

        // Stage 2: Commit staged mutations atomically
        for rec in to_remove {
            self.ops.push((false, rec));
            self.overlay.insert(rec, false);
        }
        self.rix_ops.extend(pending_rix);
        self.graph_states.insert(id, false);
        Ok(true)
    }
    /// 插入；false = 已存在（幂等）。字典编码即时分配（孤儿无害），
    /// 索引变更缓冲到 ops，commit 才进快照与 WAL
    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.wal.require_recovered()?;
        self.insert_quad_inner(quad)
    }

    fn insert_batch(&mut self, quads: &[Quad]) -> Result<usize, StorageError> {
        self.wal.require_recovered()?;
        self.ops.reserve(quads.len());
        self.overlay.reserve(quads.len());
        let mut added = 0usize;
        for quad in quads {
            if self.insert_quad_inner(quad)? {
                added += 1;
            }
        }
        Ok(added)
    }

    fn insert_batch_in_graph(
        &mut self,
        graph: Option<&NamedNode>,
        quads: &[Quad],
    ) -> Result<usize, StorageError> {
        self.wal.require_recovered()?;
        let g = self.resolve_tx_graph_id(graph)?;
        if g != DEFAULT_GRAPH {
            self.graph_states.insert(g, true);
        }
        if quads.is_empty() {
            return Ok(0);
        }
        self.ops.reserve(quads.len());
        self.overlay.reserve(quads.len());
        let mut added = 0usize;
        for quad in quads {
            if self.insert_quad_with_graph(g, quad)? {
                added += 1;
            }
        }
        Ok(added)
    }

    /// 删除；false = 不存在（幂等）。只读 lookup：任一字段未登记 →
    /// 该 quad 不可能在索引中（删除不存在 = 空操作，不分配字典、无 DictEntry）
    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.wal.require_recovered()?;
        let g = match &quad.g {
            Some(gn) => match self.nodes.try_lookup_named_node(&gn.0)? {
                Some(id) => id,
                None => return Ok(false),
            },
            None => DEFAULT_GRAPH,
        };
        let Some(s) = self.nodes.try_lookup(&quad.s)? else {
            return Ok(false);
        };
        let Some(p_id) = self.nodes.try_lookup_named_node(&quad.p.0)? else {
            return Ok(false);
        };
        let Some(o) = self.nodes.try_lookup(&quad.o)? else {
            return Ok(false);
        };
        let rec: QuadRec = (g, s, term_id_ordinal(p_id), o);
        if !self.visible(&rec)? {
            return Ok(false);
        }
        self.ops.push((false, rec));
        self.overlay.insert(rec, false);
        if quad.p.0 == RDFS_REIFIES && matches!(quad.o, Term::Triple(_)) {
            let th = EncodedTerm::encode_for_format(
                &quad.o,
                &tenant_salt(self.tenant),
                self.nodes.inline_scalars(),
            )?
            .payload_hash();
            self.rix_ops.push((th, s, g, false));
        }
        Ok(true)
    }

    fn apply_prepared_batch(
        &mut self,
        prepared: &PreparedWriteBatch,
    ) -> Result<bool, StorageError> {
        let Some(disk_batch) = prepared
            .inner
            .as_deref()
            .and_then(|any| any.downcast_ref::<DiskPreparedEdits>())
        else {
            return Ok(false);
        };
        self.wal.require_recovered()?;

        if disk_batch.dataset_instance_id != self.dataset_instance_id
            || disk_batch.tenant != self.tenant
            || disk_batch.storage_format != self.base.storage_format
        {
            return Err(StorageError::Corruption(
                "PreparedWriteBatch 来自不同实例、租户或存储格式版本，拒绝复用".into(),
            ));
        }

        fn validate_preencoded_term(
            nodes: &NodeStore,
            pre: &PreencodedTerm,
            term: &Term,
        ) -> Result<(), StorageError> {
            let Some(id) = pre.id else {
                return Ok(());
            };
            if is_inline_term_id(id) {
                if encode_inline_term_id(term) == Some(id) {
                    return Ok(());
                }
                return Err(StorageError::Corruption(format!(
                    "PreparedWriteBatch 内联标量 TermId {id:#x} 与 term 不一致"
                )));
            }
            if is_dict_term_id(id) && nodes.verify_dict_slot_matches(id, &pre.enc)? {
                return Ok(());
            }
            Err(StorageError::Corruption(format!(
                "PreparedWriteBatch 字典 TermId {id:#x} 已失效、跨实例或被墓碑化"
            )))
        }

        fn validate_preencoded_iri(
            nodes: &NodeStore,
            pre: &PreencodedTerm,
        ) -> Result<(), StorageError> {
            let Some(id) = pre.id else {
                return Ok(());
            };
            if is_dict_term_id(id) && nodes.verify_dict_slot_matches(id, &pre.enc)? {
                return Ok(());
            }
            Err(StorageError::Corruption(format!(
                "PreparedWriteBatch 图/谓语 TermId {id:#x} 已失效或被墓碑化"
            )))
        }

        // 在任何修改发生前，先验证所有预填充 TermId（live 非墓碑 Dict 槽或内联标量精确一致）
        if let Some((pre_g, _)) = &disk_batch.fixed_graph {
            validate_preencoded_iri(&self.nodes, pre_g)?;
        }
        for del in &disk_batch.deletes {
            if let Some(pre_g) = &del.g {
                validate_preencoded_iri(&self.nodes, pre_g)?;
            }
            validate_preencoded_term(&self.nodes, &del.s, &del.s_term)?;
            validate_preencoded_iri(&self.nodes, &del.p)?;
            validate_preencoded_term(&self.nodes, &del.o, &del.o_term)?;
        }
        for ins in &disk_batch.inserts {
            if let Some((pre_g, _)) = &ins.g {
                validate_preencoded_iri(&self.nodes, pre_g)?;
            }
            validate_preencoded_term(&self.nodes, &ins.s, &ins.s_term)?;
            validate_preencoded_iri(&self.nodes, &ins.p)?;
            validate_preencoded_term(&self.nodes, &ins.o, &ins.o_term)?;
        }

        let fixed_g_id: Option<u64> = match &disk_batch.graph_target {
            GraphTarget::Fixed(Some(_)) => {
                let Some((pre_g, iri)) = &disk_batch.fixed_graph else {
                    return Err(StorageError::Corruption(
                        "PreparedWriteBatch Fixed(Some) 缺少预编码图".into(),
                    ));
                };
                let (gid, enc, was_new) = self
                    .nodes
                    .intern_preencoded_named_node_with_flag(pre_g, iri)?;
                self.record_dict_if_needed(gid, &enc, was_new, || Some(iri.clone()))?;
                if !disk_batch.inserts.is_empty() {
                    self.graph_states.insert(gid, true);
                }
                Some(gid)
            }
            GraphTarget::Fixed(None) => Some(DEFAULT_GRAPH),
            GraphTarget::PreserveQuadGraph => None,
        };

        self.ops
            .reserve(disk_batch.deletes.len() + disk_batch.inserts.len());
        self.overlay
            .reserve(disk_batch.deletes.len() + disk_batch.inserts.len());

        // 1. 先删：全走零哈希预查/复核，未入典即不存在（幂等跳过），冷段损坏 100% Result 上抛
        #[inline]
        fn resolve_pre(
            nodes: &NodeStore,
            pre: &PreencodedTerm,
        ) -> Result<Option<u64>, StorageError> {
            match pre.id {
                Some(id) => Ok(Some(id)),
                None => nodes.try_get(&pre.enc),
            }
        }
        for del in &disk_batch.deletes {
            let g = match fixed_g_id {
                Some(gid) => gid,
                None => match &del.g {
                    Some(pre_g) => match resolve_pre(&self.nodes, pre_g)? {
                        Some(id) => id,
                        None => continue,
                    },
                    None => DEFAULT_GRAPH,
                },
            };
            let Some(s) = resolve_pre(&self.nodes, &del.s)? else {
                continue;
            };
            let Some(p_id) = resolve_pre(&self.nodes, &del.p)? else {
                continue;
            };
            let Some(o) = resolve_pre(&self.nodes, &del.o)? else {
                continue;
            };
            let rec: QuadRec = (g, s, term_id_ordinal(p_id), o);
            if !self.visible(&rec)? {
                continue;
            }
            self.ops.push((false, rec));
            self.overlay.insert(rec, false);
            if let Some(th) = del.rix_tt_hash {
                self.rix_ops.push((th, s, g, false));
            }
        }

        // 2. 后插：复用自包含预编码项，写门内仅登记新词项 + 存在性判定
        for ins in &disk_batch.inserts {
            let g = match fixed_g_id {
                Some(gid) => gid,
                None => match &ins.g {
                    Some((pre_g, g_iri)) => {
                        let (gid, enc, was_new) = self
                            .nodes
                            .intern_preencoded_named_node_with_flag(pre_g, g_iri)?;
                        self.record_dict_if_needed(gid, &enc, was_new, || Some(g_iri.clone()))?;
                        self.graph_states.insert(gid, true);
                        gid
                    }
                    None => DEFAULT_GRAPH,
                },
            };
            let s = match &ins.s_term {
                Term::NamedNode(nn) => {
                    let (id, enc, was_new) = self
                        .nodes
                        .intern_preencoded_named_node_with_flag(&ins.s, &nn.0)?;
                    self.record_dict_if_needed(id, &enc, was_new, || Some(nn.0.clone()))?;
                    id
                }
                other => {
                    let (id, enc, was_new) =
                        self.nodes.intern_preencoded_term_with_flag(&ins.s, other)?;
                    self.record_dict_if_needed(id, &enc, was_new, || Some(term_text(other)))?;
                    id
                }
            };
            let p_ord = {
                let (pid, enc, was_new) = self
                    .nodes
                    .intern_preencoded_named_node_with_flag(&ins.p, &ins.p_iri)?;
                self.record_dict_if_needed(pid, &enc, was_new, || Some(ins.p_iri.clone()))?;
                term_id_ordinal(pid)
            };
            let o = match &ins.o_term {
                Term::NamedNode(nn) => {
                    let (id, enc, was_new) = self
                        .nodes
                        .intern_preencoded_named_node_with_flag(&ins.o, &nn.0)?;
                    self.record_dict_if_needed(id, &enc, was_new, || Some(nn.0.clone()))?;
                    id
                }
                other => {
                    let (id, enc, was_new) =
                        self.nodes.intern_preencoded_term_with_flag(&ins.o, other)?;
                    self.record_dict_if_needed(id, &enc, was_new, || Some(term_text(other)))?;
                    id
                }
            };
            let rec: QuadRec = (g, s, p_ord, o);
            match self.overlay.entry(rec) {
                std::collections::hash_map::Entry::Occupied(mut ent) => {
                    if *ent.get() {
                        continue;
                    }
                    *ent.get_mut() = true;
                }
                std::collections::hash_map::Entry::Vacant(ent) => {
                    let any_new_term = (is_dict_term_id(s)
                        && term_id_ordinal(s) >= self.base_next_ordinal)
                        || p_ord >= self.base_next_ordinal
                        || (is_dict_term_id(o) && term_id_ordinal(o) >= self.base_next_ordinal)
                        || (g != DEFAULT_GRAPH
                            && is_dict_term_id(g)
                            && term_id_ordinal(g) >= self.base_next_ordinal);
                    if !any_new_term
                        && Self::base_contains_with(&self.base, &mut self.base_empty_graph, &rec)?
                    {
                        continue;
                    }
                    ent.insert(true);
                }
            }
            self.ops.push((true, rec));
            if let Some(th) = ins.rix_tt_hash {
                self.rix_ops.push((th, s, g, true));
            }
        }

        Ok(true)
    }

    /// 提交次序（ADR-A2 + M6 + 快照隔离）：
    /// ① commit_lock 与 checkpoint 互斥 → ② txid 自增 →
    /// ③ WAL：DictEntry* → 按 op 序保序拆批 InsertBatch/RemoveBatch → Commit → fsync
    /// ④ last_committed 推进 → ⑤ commit_apply 换快照（读者只见提交前/后）
    /// ⑥ dict_logged 并入 → ⑦ str_store sync → permit drop 释放写门
    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        let mut this = *self;
        this.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        this.owned_commit_fault.require_live()?;

        // Stage E：O(|Δ|) 归纳引用完备性核验
        validate_delta_references(&this.nodes, &this.ops, &this.graph_states)?;

        #[cfg(feature = "owned-io-fault-tests")]
        let use_legacy_fault_path =
            this.owned_commit_fault.has_armed_fault_or_hook() || this.wal.has_record_io_fault();
        #[cfg(not(feature = "owned-io-fault-tests"))]
        let use_legacy_fault_path = false;

        if use_legacy_fault_path {
            #[cfg(feature = "owned-io-fault-tests")]
            {
                let _commit = this.mvcc.lock_commit()?;
                this.wal.require_recovered()?;
                this.owned_commit_fault.require_live()?;
                let fault = this.owned_commit_fault.take()?;
                let _readonly = if fault == Some(OwnedCommitFault::BeforeFirstWalAppend) {
                    Some(this.wal.owned_read_only_write_fault()?)
                } else {
                    None
                };
                let mut publication = WalPublicationGuard::new(&this.wal);
                let txid = this.mvcc.next_txid.fetch_add(1, Ordering::SeqCst);
                for op in &this.new_terms {
                    this.wal.append(txid, op).inspect_err(|error| {
                        this.owned_commit_fault.note_before_error(fault, error)
                    })?;
                }
                let mut run: Vec<QuadRec> = Vec::new();
                let mut run_insert: Option<bool> = None;
                for (is_insert, rec) in &this.ops {
                    if run_insert == Some(*is_insert) {
                        run.push(*rec);
                        continue;
                    }
                    if let Some(was_insert) = run_insert.take() {
                        append_batch(&this.wal, txid, was_insert, &run).inspect_err(|error| {
                            this.owned_commit_fault.note_before_error(fault, error)
                        })?;
                        run.clear();
                    }
                    run_insert = Some(*is_insert);
                    run.push(*rec);
                }
                if let Some(was_insert) = run_insert {
                    append_batch(&this.wal, txid, was_insert, &run).inspect_err(|error| {
                        this.owned_commit_fault.note_before_error(fault, error)
                    })?;
                }
                for (&graph, &exists) in &this.graph_states {
                    this.wal
                        .append(txid, &WalOp::GraphState { graph, exists })
                        .inspect_err(|error| {
                            this.owned_commit_fault.note_before_error(fault, error)
                        })?;
                }
                this.wal
                    .append(txid, &WalOp::Commit)
                    .inspect_err(|error| this.owned_commit_fault.note_before_error(fault, error))?;
                this.wal.sync()?;
                if fault == Some(OwnedCommitFault::AfterDurableBeforeApply) {
                    this.owned_commit_fault
                        .phase(OwnedCommitDiagnosticPhase::DurableBeforeFence);
                    this.owned_commit_fault.fence_durable(txid);
                    return Err(StorageError::Corruption(
                        "OWNED_DIAGNOSTIC_DURABLE_CRASH_WINDOW".into(),
                    ));
                }
                let rix_ops = std::mem::take(&mut this.rix_ops);
                for &(tt_hash, reifier_id, graph_id, attach) in &rix_ops {
                    this.nodes.rix_append_v7(RixOpV7 {
                        attach,
                        tt_hash,
                        reifier_id,
                        graph_id,
                    })?;
                }
                if !rix_ops.is_empty() {
                    this.nodes.sync_tt_rix()?;
                }
                let has_logged_ids = !this.logged_ids.is_empty();
                record_dict_logged_bounded(
                    &this.dict_logged,
                    &this.logged_ids,
                    this.opts.dict_logged_max_entries,
                )?;
                if has_logged_ids {
                    this.nodes.flush_str_store_buf()?;
                }
                let ops = std::mem::take(&mut this.ops);
                let graph_states = std::mem::take(&mut this.graph_states);
                this.mvcc.try_commit_apply(txid, |snap| {
                    apply_tx_to_snapshot(snap, &ops, &graph_states, txid, &rix_ops)
                })?;
                if let Ok(mut ring) = this.write_delta_ring.lock() {
                    ring.record_full_invalidation(txid);
                }
                publication.complete();
                return Ok(());
            }
        }

        // `#150` 流水线 WAL 组提交热路径：
        // ① 持 WritePermit 内极短逻辑序列化：分配单调 txid、编码 wal_buf、推进 staged_snap、入队
        let txid = this.mvcc.next_txid.fetch_add(1, Ordering::SeqCst);
        let wal_buf = encode_tx_wal_buffer(txid, &this.new_terms, &this.ops, &this.graph_states)?;
        let ops: Arc<[(bool, QuadRec)]> = std::mem::take(&mut this.ops).into();
        let graph_states = std::mem::take(&mut this.graph_states);
        let rix_ops = std::mem::take(&mut this.rix_ops);
        let next_snap = this
            .mvcc
            .try_stage_apply(txid, Some(Arc::clone(&ops)), |snap| {
                apply_tx_to_snapshot(snap, &ops, &graph_states, txid, &rix_ops)
            })?;
        {
            let mut ring = lock(&this.write_delta_ring)?;
            ring.record_tx(txid, &ops, &graph_states, &this.base.named_registry);
        }
        let item = GroupCommitItem {
            txid,
            wal_buf,
            next_snap,
            ops,
            graph_states,
            rix_ops,
            logged_ids: std::mem::take(&mut this.logged_ids),
        };
        let is_leader = this.group_committer.enqueue(item)?;

        // ② 提前释放旧快照基线租约与 WritePermit，允许后续写者并发进入写门并汇入下一批次
        let dir = this.dir.clone();
        let tenant = this.tenant;
        let opts = this.opts;
        let active_cold_read_mode = this.active_cold_read_mode;
        let freeze_lock = Arc::clone(&this.freeze_lock);
        let cold_seq = Arc::clone(&this.cold_seq);
        let cold_counters = Arc::clone(&this.cold_counters);
        let group_committer = Arc::clone(&this.group_committer);
        let wal = Arc::clone(&this.wal);
        let mvcc = Arc::clone(&this.mvcc);
        let nodes = Arc::clone(&this.nodes);
        let dict_logged = Arc::clone(&this.dict_logged);
        drop(this);

        // ③ 释门后由 Leader-Follower 合并 write_raw_buffer + 单次 Wal::sync() + 单次发布 committed
        group_committer.flush_or_wait(
            txid,
            is_leader,
            &wal,
            &mvcc,
            &nodes,
            &dict_logged,
            opts.dict_logged_max_entries,
        )?;
        #[cfg(not(target_arch = "wasm32"))]
        if opts.cold_tier_enabled {
            if opts.cold_freeze_threshold > 0 {
                let (rci_region_cache_bytes, _) = crate::cold::split_cold_cache_budget(
                    active_cold_read_mode,
                    opts.cold_cache_max_bytes,
                );
                if let Err(err) = crate::cold::lifecycle::maybe_cold_freeze(
                    &dir,
                    tenant,
                    opts.cold_freeze_threshold,
                    active_cold_read_mode,
                    rci_region_cache_bytes,
                    &mvcc,
                    &freeze_lock,
                    &cold_seq,
                    &cold_counters,
                ) {
                    tracing::warn!(error = %err, "运行期冷冻结/合并失败，保留当前已提交快照");
                }
            }
            if opts.dict_freeze_threshold > 0 {
                if let Err(err) = nodes.maybe_dict_freeze() {
                    tracing::warn!(
                        dir = %dir.display(),
                        error = %err,
                        "运行期词典冷冻结/合并失败，保留当前热词典视图"
                    );
                }
            }
            if let Err(err) = nodes.maybe_tt_freeze() {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "运行期 RDF 1.2 triple_term 冷冻结/合并失败，保留当前热缓存视图"
                );
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (
            dir,
            tenant,
            opts,
            active_cold_read_mode,
            freeze_lock,
            cold_seq,
            cold_counters,
        );
        Ok(())
    }

    fn pending_txid(&self) -> Option<u64> {
        Some(self.mvcc.next_txid.load(Ordering::SeqCst))
    }
}

/// 保序拆批的单批 append 辅助
#[cfg(feature = "owned-io-fault-tests")]
fn append_batch(
    wal: &Wal,
    txid: u64,
    is_insert: bool,
    run: &[QuadRec],
) -> Result<(), StorageError> {
    let op = if is_insert {
        WalOp::InsertBatch(run.to_vec())
    } else {
        WalOp::RemoveBatch(run.to_vec())
    };
    wal.append(txid, &op)
}

// ============ 批 BU / #232：通用复制态方法（非 wasm32 默认可用，零 raft/protobuf 依赖） ============

#[cfg(not(target_arch = "wasm32"))]
impl DiskDataset {
    /// 集群态 txid 分配（leader propose 前——延续 next_txid 单调语义；
    /// 调用时刻在写门内（RaftTx 持 permit），与单机 commit 同串行域）
    pub fn alloc_txid(&self) -> u64 {
        self.mvcc.next_txid.fetch_add(1, Ordering::SeqCst)
    }

    /// 集群态 entry apply（驱动线程独占调用——apply 域归属，ADR-BU2 R1 锁单向）：
    /// 字典幂等回放 + commit_apply 换快照 + last_committed_txid 推进。
    /// 与 open 的 WAL 回放同一套幂等语义（双红利：apply = 回放器）。
    pub fn apply_cluster_txn(&self, txid: u64, ops: &[WalOp]) -> Result<(), StorageError> {
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::MutationEntryLive);
        let _commit = self.mvcc.lock_commit()?;
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut candidate = (*self.mvcc.snapshot()?).clone();
        let rix_ops = crate::cluster_core::apply::apply_txn_ops_with_rix_and_txid(
            &mut candidate,
            &self.nodes,
            ops,
            txid,
        )?;
        // Stage E：O(|Δ|) 增量引用一致性校验（确保 DictEntry 已提交并阻止无效 TermId）
        for op in ops {
            match op {
                WalOp::GraphState { graph, exists } if *exists => {
                    if !self.nodes.is_live_dict_id(*graph)? {
                        return Err(StorageError::Corruption(format!(
                            "Stage E cluster GraphState {graph:#x} 无效或已墓碑化"
                        )));
                    }
                }
                WalOp::InsertBatch(qs) => {
                    for &(g, s, p_ord, o) in qs {
                        if g != DEFAULT_GRAPH && !self.nodes.is_live_dict_id(g)? {
                            return Err(StorageError::Corruption(format!(
                                "Stage E cluster graph {g:#x} 无效或已墓碑化"
                            )));
                        }
                        validate_term_ref(&self.nodes, s, "cluster.s")?;
                        if !self.nodes.is_live_dict_ordinal(p_ord)? {
                            return Err(StorageError::Corruption(format!(
                                "Stage E cluster predicate ordinal {p_ord} 无效或已墓碑化"
                            )));
                        }
                        validate_term_ref(&self.nodes, o, "cluster.o")?;
                    }
                }
                _ => {}
            }
        }
        for op in &rix_ops {
            self.nodes.rix_append_v7(*op)?;
        }
        if !rix_ops.is_empty() {
            self.nodes.sync_tt_rix()?;
        }
        if ops.iter().any(|op| matches!(op, WalOp::DictEntry { .. })) {
            self.nodes.flush_str_store_buf()?;
        }
        candidate.version += 1;
        candidate.last_txid = candidate.last_txid.max(txid);
        self.mvcc
            .publish_cluster_snapshot(Arc::new(candidate), txid)?;
        self.alloc_floor.fetch_max(txid, Ordering::SeqCst);
        if let Ok(mut ring) = self.write_delta_ring.lock() {
            ring.record_full_invalidation(txid);
        }
        Ok(())
    }

    /// NodeStore 访问（集群态 RaftTx 编码侧复用——internalize 与原文兜底）
    pub fn nodes_arc(&self) -> Arc<crate::node::NodeStore> {
        Arc::clone(&self.nodes)
    }

    /// 集群态提交后原文仓 durable（对齐单机 commit 尾部 flush_str_store_buf 纪律；失败显式上抛）
    pub fn sync_str_cluster(&self) -> Result<(), StorageError> {
        self.nodes.sync_str_store()
    }

    /// 集群态恢复水位校准（同时推进 `alloc_floor` 与 `next_txid`）
    pub fn calibrate_cluster_watermark(&self, max_txid: u64) {
        self.alloc_floor.fetch_max(max_txid, Ordering::SeqCst);
        self.mvcc
            .next_txid
            .fetch_max(max_txid.saturating_add(1), Ordering::SeqCst);
    }

    /// 字典已落账记账并入（集群态 leader 侧——DictEntry 随 entry 复制后生效；
    /// 不维护则重启后少量重发，幂等无害——open 注释同论证；遵循 `dict_logged_max_entries` 有界封顶）
    pub fn extend_dict_logged(&self, ids: &[u64]) {
        let _ =
            record_dict_logged_bounded(&self.dict_logged, ids, self.opts.dict_logged_max_entries);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DiskTx {
    /// 导出本事务的 WalOp 编码序列（与 commit 的 WAL 写序同源：DictEntry* 先行
    /// → ops 保序拆批；不写 wal 不 apply——集群态 entry 编码源，ADR-BU2 方案 A'）
    pub fn export_txn_ops(self: Box<Self>) -> (Vec<WalOp>, Vec<u64>) {
        let this = *self;
        let mut ops = this.new_terms;
        // 保序拆批：相邻同类 op 合批（与 DiskTx::commit 同逻辑）
        let mut run: Vec<QuadRec> = Vec::new();
        let mut run_insert: Option<bool> = None;
        for (is_insert, rec) in &this.ops {
            if run_insert == Some(*is_insert) {
                run.push(*rec);
                continue;
            }
            if let Some(was_insert) = run_insert.take() {
                push_batch(&mut ops, was_insert, &run);
                run.clear();
            }
            run_insert = Some(*is_insert);
            run.push(*rec);
        }
        if let Some(was_insert) = run_insert {
            push_batch(&mut ops, was_insert, &run);
        }
        for (&graph, &exists) in &this.graph_states {
            ops.push(WalOp::GraphState { graph, exists });
        }
        (ops, this.logged_ids)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn push_batch(ops: &mut Vec<WalOp>, is_insert: bool, run: &[QuadRec]) {
    let op = if is_insert {
        WalOp::InsertBatch(run.to_vec())
    } else {
        WalOp::RemoveBatch(run.to_vec())
    };
    ops.push(op);
}

impl DiskDataset {
    /// 跨图 reifier 反查（底层读取已提交快照的跨图 `reifier_ix` 并传播损坏错）
    pub fn reifier_lookup(&self, tt: &Term) -> Result<Vec<Term>, StorageError> {
        self.wal.require_recovered()?;
        let out = self
            .default_graph()?
            .try_reifiers_of(tt)?
            .unwrap_or_default();
        self.wal.require_recovered()?;
        Ok(out)
    }
}

impl DiskDataset {
    fn begin_write_with_permit(&self, permit: WritePermit) -> Result<Box<DiskTx>, StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let (base, read_root_owner) = self.mvcc.managed_staging_snapshot()?;
        let base_next_ordinal = self.nodes.current_next_ordinal()?;
        Ok(Box::new(DiskTx {
            dataset_instance_id: self.dataset_instance_id,
            tenant: self.tenant,
            dir: self.dir.clone(),
            opts: self.opts,
            active_cold_read_mode: self.active_cold_read_mode,
            freeze_lock: Arc::clone(&self.freeze_lock),
            cold_seq: Arc::clone(&self.cold_seq),
            cold_counters: Arc::clone(&self.cold_counters),
            nodes: Arc::clone(&self.nodes),
            wal: Arc::clone(&self.wal),
            #[cfg(feature = "owned-io-fault-tests")]
            owned_commit_fault: self.owned_commit_fault.clone(),
            mvcc: Arc::clone(&self.mvcc),
            dict_logged: Arc::clone(&self.dict_logged),
            group_committer: Arc::clone(&self.group_committer),
            write_delta_ring: Arc::clone(&self.write_delta_ring),
            base,
            _read_root_owner: read_root_owner,
            ops: Vec::new(),
            graph_states: HashMap::new(),
            overlay: HashMap::with_hasher(FxBuildHasher),
            new_terms: Vec::new(),
            rix_ops: Vec::new(),
            logged_ids: Vec::new(),
            known_logged: HashSet::with_hasher(FxBuildHasher),
            last_graph: None,
            pred_cache: HashMap::with_hasher(FxBuildHasher),
            iri_cache: HashMap::with_hasher(FxBuildHasher),
            last_subject: None,
            base_empty_graph: None,
            base_next_ordinal,
            _permit: permit,
        }))
    }
}

impl Dataset for DiskDataset {
    type G = DiskGraph;
    type Tx = DiskTx;

    /// 批 BJ（ADR-BJ5，工单 R4）：checkpoint 透传（装配层周期任务/优雅关停/
    /// compact 端点消费——checkpoint 机制首获生产接线）
    fn checkpoint_hint(&self) -> Result<(), String> {
        self.checkpoint().map_err(|e| e.to_string())
    }

    fn compact_hint(&self) -> Result<(), String> {
        self.compact().map_err(|e| e.to_string())
    }

    /// 批 BP：WAL 积压超阈值（WAL_CHECKPOINT_TX_THRESHOLD）触发影子写——
    /// 写 handler 尾部调用（`#150` 经 `checkpoint_if_needed` 锁内二次复核消除惊群）
    fn maybe_checkpoint(&self) -> Result<(), String> {
        self.checkpoint_if_needed(WAL_CHECKPOINT_TX_THRESHOLD)
            .map_err(|e| e.to_string())
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：动态库元数据持久化——rena-dataset.json
    /// 写数据目录内（注册面与数据面同目录；tmp durable 后 rename 影子协议）
    fn persist_dynamic_meta(&self, union_default_graph: bool) {
        if self.read_only {
            return;
        }
        let path = self.dynamic_meta_path();
        let body = format!(
            "{{\"unionDefaultGraph\":{union_default_graph}}}
"
        );
        let tmp = self.dir.join("rena-dataset.json.tmp");
        if let Ok(mut f) = std::fs::File::create(&tmp) {
            use std::io::Write;
            if f.write_all(body.as_bytes()).is_ok() && f.sync_all().is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
        // 写失败容忍：元数据缺失时重启扫描按「无 union 开关」注册（降级不阻断）
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：删除墓碑——deleted:true 覆写元数据
    fn persist_deleted(&self) {
        if self.read_only {
            return;
        }
        let tmp = self.dir.join("rena-dataset.json.tmp");
        if let Ok(mut f) = std::fs::File::create(&tmp) {
            use std::io::Write;
            if f.write_all(
                b"{\"deleted\":true}
",
            )
            .is_ok()
                && f.sync_all().is_ok()
            {
                let _ = std::fs::rename(&tmp, self.dynamic_meta_path());
            }
        }
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：元数据读取（手解析两键——不引 serde_json
    /// 进存储层；格式由本类型单源写）
    fn read_dynamic_meta(&self) -> Option<(bool, bool)> {
        let body = std::fs::read_to_string(self.dynamic_meta_path()).ok()?;
        let union = body.contains("\"unionDefaultGraph\":true");
        let deleted = body.contains("\"deleted\":true");
        Some((union, deleted))
    }

    fn tenant(&self) -> TenantId {
        self.tenant
    }

    /// 读已提交 = 每次调用取当前已提交快照的新 Arc（新语句新快照）
    fn default_graph(&self) -> Result<Self::G, StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::TicketEntryLive);

        #[cfg(feature = "owned-io-fault-tests")]
        let _fault_serial = self.mvcc.lock_commit()?;

        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let (snap, read_root_owner) = self.mvcc.managed_snapshot()?;
        self.wal.require_recovered()?;
        Ok(DiskGraph::new(
            snap,
            Arc::clone(&self.nodes),
            read_root_owner,
        ))
    }

    fn reifiers_of(&self, tt: &Term) -> Option<Vec<Term>> {
        self.reifier_lookup(tt).ok()
    }

    fn try_reifiers_of(&self, tt: &Term) -> Result<Option<Vec<Term>>, StorageError> {
        self.reifier_lookup(tt).map(Some)
    }

    /// 单写者：写门已占用 → WriteConflict（可重试信号）
    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        // 批 CE Wave 2a（ADR-CE4）：v4 legacy 只读臂硬拒写（migrate 消费面
        // 是只读导出——任何写尝试 = 误用，fail-closed）
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        self.wal.require_recovered()?;
        let permit = self.mvcc.acquire_writer()?;
        self.begin_write_with_permit(permit)
    }

    /// Condvar 阻塞等待写门，避免并发写者退避空转延迟
    fn begin_write_wait(
        &self,
        timeout: std::time::Duration,
    ) -> Result<Box<Self::Tx>, StorageError> {
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        if self.read_only {
            return Err(StorageError::Unsupported);
        }
        self.wal.require_recovered()?;
        let permit = self.mvcc.acquire_writer_wait(timeout)?;
        self.begin_write_with_permit(permit)
    }

    /// 批 BO（Debt #74）起为写原子性验证锚；**批 CA（ADR-CA1）语义升级 =
    /// committed_txid（last_committed_txid 无锁读）**：持久版本坐标——跨进程
    /// （superblock last_ckpt + WAL 回放恢复；孤儿 Commit 修复后空写集 commit
    /// 亦不回退）、集群跨节点同一（raft 日志前缀确定性 apply）、单调允许
    /// gap 绝不 reuse。UPDATE 锚语义不变（单调不等检测）。
    fn committed_version(&self) -> Option<u64> {
        Some(self.mvcc.last_committed_txid.load(Ordering::SeqCst))
    }

    fn supports_staged_read_validation(&self) -> bool {
        true
    }

    fn staging_version(&self) -> Option<u64> {
        Some(self.mvcc.staging_txid())
    }

    fn has_write_conflict_since(&self, since_txid: u64, read_set: &ReadPatternSet) -> bool {
        if self.mvcc.staging_txid() == since_txid {
            return false;
        }
        match self.write_delta_ring.lock() {
            Ok(ring) => ring.has_conflict_since(since_txid, read_set),
            Err(_) => true,
        }
    }

    fn tx_base_graph(&self, tx: &Self::Tx) -> Option<Self::G> {
        Some(DiskGraph::new(
            Arc::clone(&tx.base),
            Arc::clone(&tx.nodes),
            None,
        ))
    }

    fn prepare_write_batch(
        &self,
        target_graph: GraphTarget,
        deletes: &[Quad],
        inserts: &[Quad],
    ) -> Result<PreparedWriteBatch, StorageError> {
        self.prepare_disk_batch(target_graph, deletes, inserts)
    }

    fn is_write_gate_busy(&self) -> bool {
        self.mvcc.is_write_gate_busy()
    }

    /// 批 BZ（ADR-BZ1）：钉扎当前已提交快照——Arc::clone 结构共享零拷贝
    /// （与 DiskGraph 读路径同一机制：读者持旧 Arc，并发 commit 换指针不动
    /// 本快照字节）。ticket.version 取**被钉扎快照自身的 last_txid**（批 CA
    /// ADR-CA3：快照与票严格同源——持久坐标随快照本体携带，消「取快照后、
    /// 读版本前并发提交插队」错位窗口 + 坐标跨进程/跨节点同一）。
    /// 上限 MAX_PINNED_SNAPSHOTS fail-closed Err（PinLimitExceeded——钉扎泄露防线）。
    fn pin_snapshot(&self) -> Result<SnapshotTicket, StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::TicketEntryLive);

        #[cfg(feature = "owned-io-fault-tests")]
        let _fault_serial = self.mvcc.lock_commit()?;

        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut admission = self.mvcc.read_root_admission()?;
        let snap = self.mvcc.snapshot_under_admission(&admission)?;
        let root_owner = admission.as_mut().map(|a| a.lease(&snap)).transpose()?;
        let mut reg = pin_write(&self.pin_registry)?;
        self.wal.require_recovered()?;
        if reg.map.len() >= MAX_PINNED_SNAPSHOTS {
            return Err(StorageError::PinLimitExceeded(MAX_PINNED_SNAPSHOTS));
        }
        let id = reg.next_id;
        reg.next_id += 1;
        let ticket = SnapshotTicket {
            id,
            version: Some(snap.last_txid),
            pinned_at_ms: epoch_millis(),
        };
        reg.map.insert(id, (snap, ticket.clone()));
        if let Some(owner) = root_owner {
            reg.root_leases.insert(id, owner);
        }
        if let Err(error) = self.wal.require_recovered() {
            reg.map.remove(&id);
            let owner = reg.root_leases.remove(&id);
            drop(reg);
            drop(admission);
            drop(owner);
            return Err(error);
        }
        Ok(ticket)
    }

    /// 批 BZ（ADR-BZ1）：钉扎票读——用钉扎的 Arc<Snapshot> 构造只读
    /// DiskGraph（与 default_graph() 同一绑定路径，仅快照源换为注册表
    /// 钉扎份）。票不存在/已释放 → PinnedTicketNotFound（HTTP 面 410 +
    /// 「历史版本读 = 备份 PITR」引导的存储层语义根）。
    fn read_pinned(&self, ticket_id: u64) -> Result<Self::G, StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::TicketEntryLive);

        #[cfg(feature = "owned-io-fault-tests")]
        let _fault_serial = self.mvcc.lock_commit()?;

        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut admission = self.mvcc.read_root_admission()?;
        let reg = pin_read(&self.pin_registry)?;
        self.wal.require_recovered()?;
        let (snap, _) = reg
            .map
            .get(&ticket_id)
            .ok_or(StorageError::PinnedTicketNotFound(ticket_id))?;
        let snap = Arc::clone(snap);
        let read_root_owner = admission.as_mut().map(|a| a.lease(&snap)).transpose()?;
        self.wal.require_recovered()?;
        Ok(DiskGraph::new(
            snap,
            Arc::clone(&self.nodes),
            read_root_owner,
        ))
    }

    /// 批 BZ（ADR-BZ1）：显式释放钉扎（摘除注册项——Arc 计数归零后旧代
    /// 索引随结构共享回收）。票不存在 → PinnedTicketNotFound（幂等删除
    /// 会掩盖双重释放/错票两类误用，fail-closed 精确文案）。
    fn release_pinned(&self, ticket_id: u64) -> Result<(), StorageError> {
        self.wal.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault
            .phase(OwnedCommitDiagnosticPhase::TicketEntryLive);

        #[cfg(feature = "owned-io-fault-tests")]
        let _fault_serial = self.mvcc.lock_commit()?;

        #[cfg(feature = "owned-io-fault-tests")]
        self.owned_commit_fault.require_live()?;
        let mut reg = pin_write(&self.pin_registry)?;
        self.wal.require_recovered()?;
        let snapshot = reg
            .map
            .remove(&ticket_id)
            .ok_or(StorageError::PinnedTicketNotFound(ticket_id))?;
        let owner = reg.root_leases.remove(&ticket_id);
        drop(reg);
        drop(snapshot);
        drop(owner);
        Ok(())
    }

    /// 批 BZ（ADR-BZ1）：钉扎计数（pinnedCount 指标数据源；锁中毒保守 0——
    /// 观测面非 Result 签名，debug_* 钩子同先例）
    fn pinned_count(&self) -> usize {
        pin_read(&self.pin_registry)
            .map(|r| r.map.len())
            .unwrap_or(0)
    }

    /// 批 BV（ADR-BV1/BV2）：单机在线备份。**不刷新 checkpoint 代**——打包
    /// 当前正式文件（影子写协议不变量：正式文件永远是某一代完整快照）+
    /// wal.log 增量段（自上次 checkpoint 起全部已提交事务——PITR 恢复窗 =
    /// [上次 checkpoint, 备份点]）。若备份时刷新代，快照即含备份点全部
    /// 事务，PITR（W3）在真实备份路径上将不可达（空转）——刷新代只该由
    /// 周期 checkpoint（60s/阈值）自然推进。
    ///
    /// 一致性：全程持 checkpoint_lock 阻断并发 checkpoint（周期任务/写路径
    /// 阈值）——「pack + 拷 wal 尾」之间无 wal 截断竞态；**commit 不取此锁**
    /// （W1 不停服：并发写照常进行，段尾 torn 容忍 = 既有 open 语义）。
    /// 次序契约（backup.rs 模块注释）：max 先读、段后拷——txid ≤ max 的
    /// 已提交事务必在快照代或增量段内。
    #[cfg(not(target_arch = "wasm32"))]
    fn backup_to(&self, path: &Path) -> Result<u64, String> {
        let _no_checkpoint = lock(&self.checkpoint_lock).map_err(|e| e.to_string())?;
        self.nodes
            .sync_str_store()
            .map_err(|e| format!("备份前同步 str_store 失败：{e}"))?;
        self.nodes
            .sync_tt_rix()
            .map_err(|e| format!("备份前同步 tt/rix 失败：{e}"))?;
        let max = self.committed_txid();
        crate::backup::backup_to_file(&self.dir, path, false, max)
            .map_err(|e| format!("备份失败（{}）：{e}", self.dir.display()))?;
        Ok(max)
    }
}

#[cfg(feature = "owned-io-fault-tests")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedCommitFault {
    BeforeFirstWalAppend,
    AfterDurableBeforeApply,
}
#[cfg(feature = "owned-io-fault-tests")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedCommitFaultObservation {
    pub stage: OwnedCommitFault,
    pub io_kind: Option<std::io::ErrorKind>,
    pub durable_txid: Option<u64>,
    pub requires_reopen: bool,
}
#[cfg(feature = "owned-io-fault-tests")]
type OwnedCommitDiagnosticHook = Arc<dyn Fn(OwnedCommitDiagnosticPhase) + Send + Sync>;
#[cfg(feature = "owned-io-fault-tests")]
#[derive(Default)]
pub(crate) struct OwnedCommitFaultState {
    armed: Mutex<Option<OwnedCommitFault>>,
    observed: Mutex<Option<OwnedCommitFaultObservation>>,
    fenced: std::sync::atomic::AtomicBool,
    phase_hook: Mutex<Option<OwnedCommitDiagnosticHook>>,
}
#[cfg(feature = "owned-io-fault-tests")]
impl OwnedCommitFaultState {
    pub(crate) fn require_live(&self) -> Result<(), StorageError> {
        if self.fenced.load(Ordering::Acquire) {
            Err(StorageError::Corruption(
                "OWNED_DIAGNOSTIC_REOPEN_REQUIRED".into(),
            ))
        } else {
            Ok(())
        }
    }
    fn take(&self) -> Result<Option<OwnedCommitFault>, StorageError> {
        Ok(lock(&self.armed)?.take())
    }
    fn has_armed_fault_or_hook(&self) -> bool {
        let has_fault = self.armed.lock().ok().is_some_and(|g| g.is_some());
        let has_hook = self.phase_hook.lock().ok().is_some_and(|g| g.is_some());
        has_fault || has_hook
    }
    fn note_before_error(&self, fault: Option<OwnedCommitFault>, error: &StorageError) {
        if fault != Some(OwnedCommitFault::BeforeFirstWalAppend) {
            return;
        }
        if let StorageError::Io(error) = error {
            if let Ok(mut observed) = self.observed.lock() {
                *observed = Some(OwnedCommitFaultObservation {
                    stage: OwnedCommitFault::BeforeFirstWalAppend,
                    io_kind: Some(error.kind()),
                    durable_txid: None,
                    requires_reopen: true,
                });
            }
        }
    }
    fn phase(&self, phase: OwnedCommitDiagnosticPhase) {
        let hook = self.phase_hook.lock().ok().and_then(|hook| hook.clone());
        if let Some(hook) = hook {
            hook(phase);
        }
    }
    fn fence_durable(&self, txid: u64) {
        self.fenced.store(true, Ordering::Release);
        if let Ok(mut observed) = self.observed.lock() {
            *observed = Some(OwnedCommitFaultObservation {
                stage: OwnedCommitFault::AfterDurableBeforeApply,
                io_kind: None,
                durable_txid: Some(txid),
                requires_reopen: true,
            });
        }
    }
}
#[cfg(feature = "owned-io-fault-tests")]
impl DiskDataset {
    /// Explicit diagnostic on THIS owner. No environment, path selector, global
    /// state, activation by RDF data or cross-Dataset resource/permission.
    pub fn arm_owned_commit_fault(&self, fault: OwnedCommitFault) -> Result<(), StorageError> {
        let _fault_serial = self.mvcc.lock_commit()?;
        self.wal.require_recovered()?;
        self.owned_commit_fault.require_live()?;
        let mut armed = lock(&self.owned_commit_fault.armed)?;
        if armed.is_some() {
            return Err(StorageError::WriteConflict);
        }
        *armed = Some(fault);
        Ok(())
    }
    pub fn owned_commit_fault_observation(
        &self,
    ) -> Result<Option<OwnedCommitFaultObservation>, StorageError> {
        Ok(*lock(&self.owned_commit_fault.observed)?)
    }
}

#[cfg(feature = "owned-io-fault-tests")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedCommitDiagnosticPhase {
    MutationEntryLive,
    TicketEntryLive,
    DurableBeforeFence,
}
#[cfg(feature = "owned-io-fault-tests")]
impl DiskDataset {
    /// Controlled diagnostic callbacks only, never a lock/authority/clock DTO.
    /// DurableBeforeFence callback runs while real commit lock remains held;
    /// it must only coordinate external test threads and never reenter this owner.
    pub fn set_owned_commit_phase_hook(
        &self,
        hook: Option<Arc<dyn Fn(OwnedCommitDiagnosticPhase) + Send + Sync>>,
    ) -> Result<(), StorageError> {
        *lock(&self.owned_commit_fault.phase_hook)? = hook;
        Ok(())
    }
}

#[cfg(feature = "owned-io-fault-tests")]
impl DiskDataset {
    pub fn arm_owned_wal_io_fault(
        &self,
        fault: crate::wal::OwnedWalIoFault,
    ) -> Result<(), StorageError> {
        let _commit = self.mvcc.lock_commit()?;
        self.wal.arm_io_fault(fault)
    }
    pub fn owned_wal_io_observation(
        &self,
    ) -> Result<Option<crate::wal::OwnedWalIoObservation>, StorageError> {
        self.wal.io_observation()
    }
}

#[cfg(test)]
#[path = "disk_decode_memo_lifecycle_tests.rs"]
mod decode_memo_lifecycle_tests;

#[cfg(test)]
mod unit_tests {
    use super::*;
    use rena_rdf::{Literal, Term};

    #[test]
    fn record_dict_if_needed_skips_inline_scalar_term_id() {
        let dir = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(dir.path(), 151).unwrap();
        let mut tx = ds
            .begin_write_wait(std::time::Duration::from_secs(5))
            .unwrap();
        let dt_int = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer");
        let term = Term::Literal(Literal {
            lexical: "42".into(),
            datatype: Some(dt_int),
            lang: None,
            dir: None,
        });
        let inline_id = encode_inline_term_id(&term).expect("canonical integer is inline");
        let inline_enc = EncodedTerm::encode_for_format(&term, &tenant_salt(151), true).unwrap();
        tx.record_dict_if_needed(inline_id, &inline_enc, true, || Some("42".into()))
            .unwrap();
        assert!(
            tx.new_terms.is_empty() && tx.logged_ids.is_empty(),
            "内联标量 TermId 不得发射 DictEntry 或 logged_ids"
        );
    }

    #[test]
    fn ckpt_intent_shrink_and_truncated_wal_enable_ifa_rebuild_recovery_major1() {
        // 1. WAL 存在已提交删除使冷/热三元组收缩 + checkpoint 在超块切换前崩溃 -> 下次重开清理未提交 Stage1 产物并从 WAL 正确收敛
        let dir1 = tempfile::tempdir().unwrap();
        let ds1 = DiskDataset::open(dir1.path(), 151).unwrap();
        let pred = NamedNode::new("urn:major1:p");
        {
            let mut tx = ds1.begin_write().unwrap();
            for i in 0..300u64 {
                tx.insert(&Quad::triple(
                    Term::NamedNode(NamedNode::new(format!("urn:major1:s{i}"))),
                    pred.clone(),
                    Term::NamedNode(NamedNode::new(format!("urn:major1:o{i}"))),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
        }
        ds1.checkpoint().unwrap();
        {
            let mut tx = ds1.begin_write().unwrap();
            for i in 0..290u64 {
                tx.remove(&Quad::triple(
                    Term::NamedNode(NamedNode::new(format!("urn:major1:s{i}"))),
                    pred.clone(),
                    Term::NamedNode(NamedNode::new(format!("urn:major1:o{i}"))),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
        }
        ds1.fail_checkpoint_after_intent_renames
            .store(1, Ordering::SeqCst);
        assert!(ds1.checkpoint().is_err());
        drop(ds1);

        let recovered1 = DiskDataset::open(dir1.path(), 151).unwrap();
        assert_eq!(
            recovered1
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .count(),
            10
        );
        drop(recovered1);

        // 2. Major-1: wal.log 截空后从 enable_ifa=false 切 enable_ifa=true，Stage1 崩溃后重开仍流式完成 IFA 升级
        let dir2 = tempfile::tempdir().unwrap();
        let opts_off = DiskOptions {
            enable_ifa: false,
            ..DiskOptions::default()
        };
        let ds2 = DiskDataset::open_with_options(dir2.path(), 151, opts_off).unwrap();
        {
            let mut tx = ds2.begin_write().unwrap();
            for i in 0..80u64 {
                tx.insert(&Quad::triple(
                    Term::NamedNode(NamedNode::new(format!("urn:ifa:s{i}"))),
                    pred.clone(),
                    Term::NamedNode(NamedNode::new(format!("urn:ifa:o{i}"))),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
        }
        ds2.checkpoint().unwrap();
        drop(ds2);
        assert_eq!(
            std::fs::metadata(dir2.path().join("wal.log"))
                .unwrap()
                .len(),
            0
        );

        let ds2_on = DiskDataset::open_with_options(
            dir2.path(),
            151,
            DiskOptions {
                enable_ifa: true,
                ..DiskOptions::default()
            },
        )
        .unwrap();
        ds2_on
            .fail_checkpoint_after_intent_renames
            .store(1, Ordering::SeqCst);
        assert!(ds2_on.checkpoint().is_err());
        drop(ds2_on);

        let ds2_recovered = DiskDataset::open(dir2.path(), 151).unwrap();
        assert_eq!(
            ds2_recovered
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .count(),
            80
        );
        assert!(!ds2_recovered.debug_is_edge_page("urn:ifa:s0"));
        drop(ds2_recovered);

        // 3. 篡改 v8 superblock.manifest_crc32（保持页 CRC 合法）须在打开时 fail-closed 拒开
        let (sb_fmt, _, _) = read_superblock_meta_readonly(dir2.path()).unwrap();
        assert_eq!(sb_fmt, SUPER_FMT_VERSION);
        let ro_sb = PageStore::open_readonly(&dir2.path().join("superblock.dat")).unwrap();
        let mut best_pid = 0u64;
        let mut best_gen = 0u64;
        let mut best_body = Vec::new();
        for pid in 0..ro_sb.page_count().unwrap().min(2) {
            if let Ok(p) = ro_sb.read_page(pid) {
                let body = &p[PAGE_HEADER_SIZE..];
                let g = u64::from_le_bytes(body[8..16].try_into().unwrap());
                if g >= best_gen {
                    best_gen = g;
                    best_pid = pid;
                    best_body = body.to_vec();
                }
            }
        }
        drop(ro_sb);
        best_body[88] ^= 0xFF;
        let rw_sb = PageStore::create_or_open(&dir2.path().join("superblock.dat")).unwrap();
        rw_sb.write_page(best_pid, &best_body).unwrap();
        rw_sb.sync().unwrap();
        drop(rw_sb);
        assert!(matches!(
            DiskDataset::open(dir2.path(), 151),
            Err(StorageError::Corruption(_))
        ));
    }
}
