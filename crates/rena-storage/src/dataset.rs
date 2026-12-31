//! Dataset/Graph/WriteTx 主 trait（永恒契约，存储可插拔，红线 4）
//! tenant 参数贯穿（不变量 5 / 路线图 P0 第 6 条）

use crate::error::StorageError;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::HashMap;
use std::sync::Arc;

pub type TenantId = u32;
pub type NodeId = u64;

/// 批 BZ（ADR-BZ1）：快照钉扎票——`Dataset::pin_snapshot` 颁发的钉扎凭证。
///
/// 语义钉版（spec §1.1-④）：只能读「仍被钉扎」的版本——MVCC 快照的时间方向性
/// 决定「钉住当下、留住过去」，未钉扎的历史不可得（任意历史版本读 = 备份 PITR
/// 批 BV 的职责面，不在此 API）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTicket {
    /// 票 id（进程内单调，引擎局部——重启失效，不跨进程，S2 不变量）
    pub id: u64,
    /// 钉扎时刻的已提交**持久坐标**（批 CA ADR-CA1/CA3：= 被钉扎快照自身的
    /// last_txid，票与快照严格同源；跨进程持久、集群跨节点同一、单调允许
    /// gap 绝不 reuse。None = 引擎无版本观测，与 committed_version() 缺省
    /// 同口径）
    pub version: Option<u64>,
    /// 钉扎时刻（epoch millis；wasm32 无 OS 时钟退化定值 0——批 AG 垫片先例）
    pub pinned_at_ms: u64,
}

/// epoch millis（钉扎票/流游标时间戳单源）。wasm32-unknown-unknown 无 OS 时钟
/// （SystemTime::now 运行时 panic，批 AG Node 冒烟实证）——复用 rena-rdf
/// DateTime::now_utc 的 wasm 臂（定值 Unix 纪元），原生目标行为不受影响。
pub(crate) fn epoch_millis() -> u64 {
    (rena_rdf::datetime::DateTime::now_utc().to_epoch_micros() / 1000).max(0) as u64
}

/// 批 BJ（ADR-BJ2，R2）：单谓语统计（total / 不同主语数 / 不同宾语数）
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PredicateStat {
    pub total: u64,
    pub distinct_subject: u64,
    pub distinct_object: u64,
}

/// 批 BJ（ADR-BJ2，R2）：单图谓语统计集 + 同实体谓语共现对计数
/// （join 选序估计消费——键 NamedNode，仅不同谓语解码一次）
#[derive(Debug, Default, Clone)]
pub struct GraphPredicateStats {
    pub per_predicate: HashMap<NamedNode, PredicateStat>,
    pub pair_count: HashMap<(NamedNode, NamedNode), u64>,
    /// `#146`: 按谓语索引的宾语 Top-K MCV 与 `0xB..=0xE` 内联标量直方图摘要。
    pub object_sketches: HashMap<NamedNode, crate::stats_sketch::PredicateObjectSketch>,
}

/// 批 BJ（ADR-BJ2，R2）：全库谓语统计原始快照（默认图 + 命名图分桶）。
/// 产出方 = Graph::raw_stats（DiskGraph 从 TermId 索引直接聚合——零
/// subject/object decode、零 Term 克隆；旧 MemStatsProvider::collect 走解码
/// quad 全量 ingest，100 万档秒级且在装配层缓存锁内执行 = 并发写负载下
/// 的全局串行点，高并发基准 R2 的 DNF 主因之一）。
#[derive(Debug, Default, Clone)]
pub struct RawPredicateStats {
    pub default_graph: GraphPredicateStats,
    pub named: HashMap<String, GraphPredicateStats>,
}

/// Pre-resolved storage ID for concrete graph scopes (`?s ?p ?o` open-predicate probes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedGraphId {
    /// Backend does not support raw-ID direct probes; caller falls back to `quads`/`quads_in_graph`.
    Unsupported,
    /// The graph IRI is absent from the dictionary, so matches are empty.
    NotFound,
    /// Concrete graph ID (`DEFAULT_GRAPH` for default graph).
    Found(u64),
}

/// Pre-resolved storage ID for a concrete RDF term (used for read-pattern conflict tracking).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTermId {
    /// Backend does not support raw term-ID resolution; caller must fall back conservatively.
    Unsupported,
    /// Term is not present in the dictionary at the read snapshot.
    NotFound,
    /// Concrete dictionary TermId.
    Found(u64),
}

/// A storage quad scan pattern recorded during optimistic `WHERE` evaluation.
/// `None` in any slot denotes a wildcard; `Some(id)` denotes a concrete storage ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadPatternId {
    pub g: Option<u64>,
    pub s: Option<u64>,
    pub p_ord: Option<u32>,
    pub o: Option<u64>,
}

impl ReadPatternId {
    #[inline]
    pub fn matches_quad(&self, g: u64, s: u64, p_ord: u32, o: u64) -> bool {
        self.g.is_none_or(|pg| pg == g)
            && self.s.is_none_or(|ps| ps == s)
            && self.p_ord.is_none_or(|pp| pp == p_ord)
            && self.o.is_none_or(|po| po == o)
    }
}

/// Maximum number of tracked read patterns before conservatively degrading to `Unbounded`.
pub const MAX_TRACKED_READ_PATTERNS: usize = 64;

/// Bounded set of storage read patterns observed during optimistic `WHERE` evaluation.
#[derive(Debug, Clone)]
pub enum ReadPatternSet {
    Bounded {
        patterns: Vec<ReadPatternId>,
        read_graph_directory: bool,
    },
    Unbounded,
}

impl ReadPatternSet {
    pub fn empty() -> Self {
        Self::Bounded {
            patterns: Vec::new(),
            read_graph_directory: false,
        }
    }

    pub fn push_pattern(&mut self, pat: ReadPatternId) {
        match self {
            Self::Bounded { patterns, .. } => {
                if patterns.contains(&pat) {
                    return;
                }
                if patterns.len() >= MAX_TRACKED_READ_PATTERNS {
                    *self = Self::Unbounded;
                } else {
                    patterns.push(pat);
                }
            }
            Self::Unbounded => {}
        }
    }

    pub fn mark_graph_directory(&mut self) {
        if let Self::Bounded {
            read_graph_directory,
            ..
        } = self
        {
            *read_graph_directory = true;
        }
    }

    pub fn mark_unbounded(&mut self) {
        *self = Self::Unbounded;
    }
}

/// Pre-resolved storage IDs for `(graph, predicate)` fast point probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedGraphPred {
    /// Backend does not support raw-ID direct probes; caller falls back to `quads`/`quads_in_graph`.
    Unsupported,
    /// Either the graph or predicate IRI is absent from the dictionary, so matches are empty.
    NotFound,
    /// Concrete graph ID (`DEFAULT_GRAPH` for default graph) and predicate ordinal.
    Found(u64, u32),
}

/// `'static + Send` 单谓词区间范围游标（产出有序 `(subject_id, object_id)`）
pub type PredObjectRangeCursor =
    Box<dyn Iterator<Item = Result<(NodeId, NodeId), StorageError>> + Send>;

/// Issue `#147`: `'static + Send` 单列原生 `TermId` 游标
pub type RawIdCursor = Box<dyn Iterator<Item = Result<NodeId, StorageError>> + Send>;

/// Issue `#147`: `'static + Send` 开放谓词对原生 `TermId` 游标 `(p_ord, o_id)`
pub type RawPredObjCursor = Box<dyn Iterator<Item = Result<(u32, NodeId), StorageError>> + Send>;

/// Issue `#147`: `'static + Send` 全模式原生 `TermId` 游标 `(s_id, p_ord, o_id)`
pub type RawTripleCursor =
    Box<dyn Iterator<Item = Result<(NodeId, u32, NodeId), StorageError>> + Send>;

/// Issue `#155`: 并行向量化批处理固定块容量（1024 行对齐列块）。
pub const MORSEL_BATCH_CAP: usize = 1024;

/// Issue `#155`: 离散 `[lo, hi]` 原生 ID 扫描切分区间描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdScanMorsel {
    pub g_id: u64,
    pub kind: u8,
    pub lo: [u64; 4],
    pub hi: [u64; 4],
}

/// Issue `#155`: 可并发拉取 `MORSEL_BATCH_CAP` 批原始三元组的原生块游标。
pub trait MorselCursor: Send {
    fn fill_batch(
        &mut self,
        dst: &mut [(u64, u32, u64); MORSEL_BATCH_CAP],
    ) -> Result<usize, StorageError>;
}

/// Issue `#155`: 仅向并发读执行器开放的原生快照只读句柄（`Send + Sync + 'static`，无 `TrackingGraph` 旁路）。
pub trait NativeReadHandle: Send + Sync + 'static {
    fn estimate_id_scan_count(
        &self,
        g_id: u64,
        s: Option<u64>,
        p_ord: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError>;

    fn split_id_scan_morsels(
        &self,
        g_id: u64,
        s: Option<u64>,
        p_ord: Option<u32>,
        o: Option<u64>,
        target_morsels: usize,
    ) -> Result<Vec<IdScanMorsel>, StorageError>;

    fn open_morsel_cursor(&self, morsel: &IdScanMorsel) -> Box<dyn MorselCursor>;

    fn probe_spo_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        s_keys: &[u64],
        out: &mut Vec<(u16, u64)>,
    ) -> Result<(), StorageError>;

    fn probe_ops_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        o_keys: &[u64],
        out: &mut Vec<(u16, u64)>,
    ) -> Result<(), StorageError>;

    fn contains_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        pairs: &[(u64, u64)],
        out_hits: &mut Vec<u16>,
    ) -> Result<(), StorageError>;

    fn decode_term_id(&self, id: NodeId) -> Result<Option<Term>, StorageError>;

    /// Issue `#195`: 批量延迟解码 64-bit `TermId` 切片（默认逐项委托，磁盘后端按 `ordinal`/`str_off` 排序合并读盘）
    fn decode_term_ids_batch(
        &self,
        ids: &[NodeId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        if ids.len() != out.len() {
            return Err(StorageError::Corruption(format!(
                "decode_term_ids_batch 长度失配：ids={}, out={}",
                ids.len(),
                out.len()
            )));
        }
        for (slot, &id) in out.iter_mut().zip(ids.iter()) {
            *slot = self.decode_term_id(id)?;
        }
        Ok(())
    }

    fn resolve_term_id(&self, term: &Term) -> Result<Option<NodeId>, StorageError>;

    fn pred_ord_to_term_id(&self, p_ord: u32) -> Result<Option<NodeId>, StorageError>;

    /// Issue `#195`: 打开原生可重定位寻址游标（供并行 WCOJ worker 直接对磁盘冷段 + 热脏层二分跳寻）
    fn open_seek_wcoj_cursor(
        &self,
        _g_id: u64,
        _kind: crate::cold::seek::SeekIndexKind,
        _lo: [u64; 3],
        _hi: [u64; 3],
    ) -> Option<Box<dyn crate::cold::seek::SeekableKeyCursor>> {
        None
    }
}
/// `'static + Send` 单槽绑定投影游标（产出有序 `Term`）
pub type TermCursor = Box<dyn Iterator<Item = Result<Term, StorageError>> + Send>;

/// Issue `#151`: 单谓词客体槽在目标图内存在的 `TermId` 类别掩码（`O(log N)` 范围存在探测结果）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PredObjectTagMask {
    pub has_dict: bool,
    pub has_bool: bool,
    pub has_int: bool,
    pub has_dec: bool,
    pub has_dbl: bool,
    pub has_dt: bool,
}

impl PredObjectTagMask {
    #[inline]
    pub fn is_empty(&self) -> bool {
        !self.has_dict
            && !self.has_bool
            && !self.has_int
            && !self.has_dec
            && !self.has_dbl
            && !self.has_dt
    }

    /// 仅当不含词典 `TermId` 且满足「单内联族」或「纯 `{0xB Integer, 0xC Decimal}`」时允许免解码保序，
    /// 显式拒绝 `{0xA,0xB}` / `{0xA,0xE}` / `{0xB,0xE}` / `{0xC,0xE}` 及任何含 `0xD Double` 的混排。
    #[inline]
    pub fn inline_order_whitelisted(&self) -> bool {
        if self.has_dict {
            return false;
        }
        let family_count = (self.has_bool as u8)
            + (self.has_int as u8)
            + (self.has_dec as u8)
            + (self.has_dbl as u8)
            + (self.has_dt as u8);
        if family_count <= 1 {
            return true;
        }
        self.has_int && self.has_dec && !self.has_bool && !self.has_dbl && !self.has_dt
    }
}

/// Graph 读视图（写仅经 WriteTx）
pub trait Graph {
    /// Current graph-identity storage capability, independent of historical
    /// completeness provenance. Migrated v6 has this capability but cannot prove
    /// empty identities discarded by legacy storage.
    fn has_named_graph_registry(&self) -> bool {
        false
    }
    /// Existence includes empty named graphs. None means no current identity registry.
    fn named_graph_exists(&self, _graph: &NamedNode) -> Option<bool> {
        None
    }
    /// Historical inventory completeness provenance. False on migrated legacy
    /// data whose old empty graph identities may have been discarded.
    fn inventory_complete(&self) -> bool {
        false
    }
    fn storage_format(&self) -> Option<u32> {
        None
    }
    /// Bounded physical snapshot collection. Unsupported backends fail closed.
    fn physical_quads(&self, _limit: usize) -> Result<Vec<Quad>, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn physical_quads_guarded(
        &self,
        _limit: usize,
        _check: &mut dyn FnMut() -> Result<(), StorageError>,
    ) -> Result<Vec<Quad>, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn complete_named_graphs(&self, _limit: usize) -> Result<Vec<NamedNode>, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn visit_physical_quads(
        &self,
        _limit: usize,
        _visitor: &mut dyn FnMut(Quad) -> Result<(), StorageError>,
        _check: &mut dyn FnMut() -> Result<(), StorageError>,
    ) -> Result<usize, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn visit_named_graphs(
        &self,
        _limit: usize,
        _visitor: &mut dyn FnMut(NamedNode) -> Result<(), StorageError>,
    ) -> Result<usize, StorageError> {
        Err(StorageError::Unsupported)
    }
    /// 三视图模式查询：(s,p,o) 任意绑定组合（SPO/POS/OSP，功能详细设计 §3.5.6）
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_>;
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 命名图读视图：按图名查四元组（SPARQL GRAPH 子句接线，批 B/D 接口调和）。
    /// 未实现的引擎返回空（优雅降级，红线4 能力探测同 knn_neighbors/ppr_expand 模式：
    /// 带默认实现不绑死能力，是 trait 的向后兼容扩展）。
    fn quads_in_graph(
        &self,
        _g: &NamedNode,
        _s: Option<&Term>,
        _p: Option<&NamedNode>,
        _o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        Box::new(std::iter::empty())
    }

    /// 批 BJ（ADR-BJ1，R1）：命名图非空快探针（Some(true) = 图有记录，
    /// Some(false) = 图无记录/图名未登记）。消费面 = 「只问存在性」的调用
    /// （GSP POST 成功码 201/200 判定）——避免物化整图 + 逐条 decode 的
    /// O(n) 成本。缺省 None = 实现无快速路径，调用方回退
    /// `quads_in_graph(g,..).next().is_none()` 物化判定（红线 4 向后兼容
    /// 扩展：提供方法 + 缺省，既有实现零改动）。
    fn graph_nonempty(&self, _g: &NamedNode) -> Option<bool> {
        None
    }

    /// 批 BL（ADR-BL1，COUNT 免物化）：命名图模式计数——返回匹配
    /// (s,p,o) 的 quad 数**不物化行不 decode**。缺省实现走迭代计数（语义
    /// 等位）；持久引擎覆写为索引前缀 range 长度（O(log n + 命中段迭代），
    /// 消费面 = rena-sparql COUNT(*) 快路径——COUNT-only 聚合免 Bindings
    /// 物化（对标 Neo4j 存储级标签统计：实体计数 75× 差距的清偿面）。
    /// 语义注意：**单图计数**（跨图并集去重计数不在此面——多 FROM 联合
    /// 场景调用方回退行计数路径）。
    fn count_quads_in_graph(
        &self,
        _g: &NamedNode,
        _s: Option<&Term>,
        _p: Option<&NamedNode>,
        _o: Option<&Term>,
    ) -> usize {
        self.quads_in_graph(_g, _s, _p, _o).count()
    }

    /// `#192` 默认图模式计数（免物化免 decode）：返回匹配 `(s,p,o)` 的默认图三元组总数。
    fn count_quads(&self, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> usize {
        self.quads(s, p, o).count()
    }

    /// Issue `#152`：O(1)/O(log N) 返回指定图在本快照中的精确三元组基数（`None` = 默认图，`Some(gn)` = 命名图）。
    /// 不物化行、不解码词项；外部未覆写实现默认返回 `None`。
    fn count_graph_triples(&self, _graph: Option<&NamedNode>) -> Option<usize> {
        None
    }

    /// Issue `#200`：以 O(1) 返回默认图与全部命名图的净活跃三元组总数（不改变 `len()` 既有默认图语义）；
    /// 非原生封装（如 `TrackingGraph`/`UnionView`）保持默认 `None`。
    fn count_all_triples(&self) -> Option<usize> {
        None
    }

    /// 批 CA（ADR-CA4）：本读视图绑定快照的**持久版本坐标**（last_txid）。
    /// 消费面 = 会话/钉扎的同源记录（从钉扎视图本体读坐标，消「取视图与
    /// 读坐标」两读错位窗口）。缺省 None = 实现无快照坐标绑定（MemoryGraph
    /// ——读当前共享 Store 非快照语义，调用方回退 Dataset::committed_version
    /// 进程内纪元口径）。红线 4 提供方法扩展（graph_nonempty 同先例）。
    fn snapshot_txid(&self) -> Option<u64> {
        None
    }

    /// 返回指定图在本读快照绑定的最后变更事务坐标（`last_touched_txid`）。
    /// - `None` 表示默认图，`Some(gn)` 表示指定命名图；
    /// - 从未写入过的图返回 `Some(0)`；`DROP GRAPH` 仍保留删除时的单调坐标（防 ABA）；
    /// - 不支持按图版本追踪的外部实现默认返回 `None`。
    fn graph_generation(&self, _graph: Option<&NamedNode>) -> Option<u64> {
        None
    }

    /// Resolve `(g, p)` dictionary IDs once before tight join/OPTIONAL probe loops.
    fn resolve_graph_pred_ids(&self, _g: Option<&NamedNode>, _p: &NamedNode) -> ResolvedGraphPred {
        ResolvedGraphPred::Unsupported
    }

    /// Resolve `g` dictionary ID once before open-predicate `?s ?p ?o` probe loops.
    fn resolve_graph_id(&self, _g: Option<&NamedNode>) -> ResolvedGraphId {
        ResolvedGraphId::Unsupported
    }

    /// Resolve a concrete `Term` to its storage `TermId` for read-pattern tracking.
    fn resolve_term_id(&self, _t: &Term) -> ResolvedTermId {
        ResolvedTermId::Unsupported
    }

    /// `#148`（H5）：取回扫描迭代期间记录的首条底层存储错误（如冷读 `str_store.dat` CRC/UTF-8 损坏）。
    /// 正常路径零开销；非 `None` 时查询执行器必须中断并上抛错误，严禁返回 HTTP 200 少行。
    fn take_scan_error(&self) -> Option<StorageError> {
        None
    }

    /// Visit matching `(predicate, object)` pairs for bound `(g_id, s)` without allocating `Vec<Quad>`
    /// or decoding `g`/`s`. Returns `false` if backend does not support raw-ID probes.
    fn for_each_pred_object_by_id(
        &self,
        _g_id: u64,
        _s: &Term,
        _f: &mut dyn FnMut(NamedNode, Term),
    ) -> bool {
        false
    }

    /// Visit matching subject terms for bound `(g_id, p_ord, o)` without allocating `Vec<Quad>`
    /// or decoding `g`/`p`/`o`. Returns `false` if backend does not support raw-ID probes.
    fn for_each_subject_by_ids(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _o: &Term,
        _f: &mut dyn FnMut(Term),
    ) -> bool {
        false
    }

    /// Visit matching object terms for bound `(g_id, p_ord, s)` without allocating `Vec<Quad>`
    /// or decoding `g`/`s`/`p`. Returns `false` if backend does not support raw-ID probes.
    fn for_each_object_by_ids(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _s: &Term,
        _f: &mut dyn FnMut(Term),
    ) -> bool {
        false
    }

    /// Check exact `(g_id, s, p_ord, o)` membership without decoding any term.
    /// Returns `None` if backend does not support raw-ID probes.
    fn contains_by_ids(&self, _g_id: u64, _p_ord: u32, _s: &Term, _o: &Term) -> Option<bool> {
        None
    }

    /// Count triples with `(g_id, p_ord)` up to `limit` without decoding terms.
    /// Returns `None` if backend does not support raw-ID probes.
    fn count_pred_up_to(&self, _g_id: u64, _p_ord: u32, _limit: usize) -> Option<usize> {
        None
    }

    /// 批 BJ（ADR-BJ2，R2）：谓语级统计原始快照（TermId 键聚合、零 decode）。
    /// 缺省 None = 实现无快速路径，调用方回退解码 quad 全量收集
    /// （MemStatsProvider::collect 旧路径；红线 4 提供方法扩展）。
    fn raw_stats(&self) -> Option<RawPredicateStats> {
        None
    }

    /// Issue `#151` (`V6-B03`): 打开零 `unsafe` `'static + Send` 单谓词区间范围游标，产出有序 `(s_id, o_id)`（含可传播底层损坏错）。
    fn open_pred_object_range_cursor(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _ranges: Vec<(u64, u64)>,
        _descending: bool,
    ) -> Option<PredObjectRangeCursor> {
        None
    }

    /// Issue `#151` (`V6-B03`): 打开零 `unsafe` `'static + Send` 两槽点探游标 `(g, s, p) -> Result<Term, StorageError>`
    fn open_subject_pred_object_cursor(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _s: &Term,
    ) -> Option<TermCursor> {
        None
    }

    /// Issue `#151` (`V6-B03`): 打开零 `unsafe` `'static + Send` 两槽反查游标 `(g, p, o) -> Result<Term, StorageError>`
    fn open_object_pred_subject_cursor(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _o: &Term,
    ) -> Option<TermCursor> {
        None
    }

    /// Issue `#151`: 由游标延迟解码 64-bit `TermId`（支持 `0xA..=0xE` 内联标量零 I/O 还原与词典冷盘校验）
    fn decode_term_id(&self, _id: NodeId) -> Result<Option<Term>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// Issue `#195`: 批量延迟解码 64-bit `TermId` 切片（`out.len()` 须与 `ids.len()` 相等）
    fn decode_term_ids_batch(
        &self,
        ids: &[NodeId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        if ids.len() != out.len() {
            return Err(StorageError::Corruption(format!(
                "decode_term_ids_batch 长度失配：ids={}, out={}",
                ids.len(),
                out.len()
            )));
        }
        for (slot, &id) in out.iter_mut().zip(ids.iter()) {
            *slot = self.decode_term_id(id)?;
        }
        Ok(())
    }

    /// Issue `#151` (`V6-M02`): 可传播损坏错误的 `reifiers_of`（图视图自身绑定已提交快照）
    fn try_reifiers_of(&self, _tt: &Term) -> Result<Option<Vec<Term>>, StorageError> {
        Ok(None)
    }

    /// Issue `#151`: 底层快照是否启用 `v7` 64-bit 内联保序标量编码（`storage_format >= 7`）
    fn supports_inline_ordered_scalars(&self) -> bool {
        false
    }

    /// Issue `#151`: 探测 `(g_id, p_ord)` 下现有客体 `TermId` 的高 4 位类别分布（`O(log N)`）
    fn inspect_pred_object_tags(&self, _g_id: u64, _p_ord: u32) -> Option<PredObjectTagMask> {
        None
    }

    /// Issue `#147`: 后端是否支持零解码原生 64-bit `TermId` 流式游标
    fn supports_native_term_ids(&self) -> bool {
        false
    }

    /// Issue `#147`: 返回完整具名图原始 ID 列表（必须包含 `CREATE/CLEAR GRAPH` 空具名图）
    fn named_graph_ids(&self) -> Option<Vec<u64>> {
        None
    }

    /// Issue `#147`: 打开 `'static + Send` 全 8 模式零后过滤原生 `TermId` 扫描游标 `(s_id, p_ord, o_id)`
    fn open_id_scan_cursor(
        &self,
        _g_id: u64,
        _s: Option<NodeId>,
        _p_ord: Option<u32>,
        _o: Option<NodeId>,
    ) -> Option<RawTripleCursor> {
        None
    }

    /// Issue `#195`: 是否支持原生可重定位 WCOJ 游标（仅真磁盘快照 `DiskGraph` 返 `true`；`TrackingGraph`/`UnionView`/`MemoryGraph` 强制 `false`）
    fn supports_native_seek_wcoj(&self) -> bool {
        false
    }

    /// Issue `#195`: 打开原生可重定位 3-元组寻址游标（`SPO`/`POS`/`OSP` 或指定 `g_id` 之 `GSPO`/`GPOS`/`GOSP`）
    fn open_seek_wcoj_cursor(
        &self,
        _g_id: u64,
        _kind: crate::cold::seek::SeekIndexKind,
        _lo: [u64; 3],
        _hi: [u64; 3],
    ) -> Option<Box<dyn crate::cold::seek::SeekableKeyCursor>> {
        None
    }

    /// Issue `#147`: 打开 `'static + Send` 双槽点探原生 `TermId` 游标 `(g, s, p_ord) -> o_id`
    fn open_subject_pred_object_id_cursor(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _s_id: NodeId,
    ) -> Option<RawIdCursor> {
        None
    }

    /// Issue `#147`: 打开 `'static + Send` 双槽反查原生 `TermId` 游标 `(g, p_ord, o) -> s_id`
    fn open_object_pred_subject_id_cursor(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _o_id: NodeId,
    ) -> Option<RawIdCursor> {
        None
    }

    /// Issue `#147`: 打开 `'static + Send` 开放谓词对原生 `TermId` 游标 `(g, s) -> (p_ord, o_id)`
    fn open_subject_pred_object_pair_id_cursor(
        &self,
        _g_id: u64,
        _s_id: NodeId,
    ) -> Option<RawPredObjCursor> {
        None
    }

    /// Issue `#147`: 零解码四元组存在性探测
    fn contains_raw_ids(
        &self,
        _g_id: u64,
        _s_id: NodeId,
        _p_ord: u32,
        _o_id: NodeId,
    ) -> Option<bool> {
        None
    }

    /// Issue `#147`: 由谓词 `p_ord` 还原保留真实非零 `generation` 的 `NamedNode` `TermId`
    fn pred_ord_to_term_id(&self, _p_ord: u32) -> Result<Option<NodeId>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// Issue `#147`: 核验 `p_id` 为 live 非墓碑 `NamedNode` 后提取 `p_ord`（严禁仅低 32 位截断）
    fn term_id_to_pred_ord(&self, _p_id: NodeId) -> Result<Option<u32>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// Issue `#155`: 仅允许原生只读快照后端返回并发读句柄（`TrackingGraph` 严禁覆写以护住 `#150` OCC）。
    fn parallel_read_handle(&self) -> Option<Arc<dyn NativeReadHandle>> {
        None
    }

    /// Issue `#212` (`RENA-STORE-I212-01`): 按 `(g_id, p_ord)` 对 `POS`/`GPOS` 索引执行
    /// 零格式变更块级跳跃分组计数，返回按 `o_id` 升序且净活跃 `count > 0` 的 `(o_id, count)`；
    /// 超过 `max_groups` 或后端不支持时返回 `Ok(None)`（`TrackingGraph` 须在委托前登记 OCC 模式）。
    fn group_count_by_pred_object(
        &self,
        _g_id: u64,
        _p_ord: u32,
        _max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        Ok(None)
    }
}

/// Issue `#151` (`V6-B02`): 显式区分写入批次的目标图覆盖语义，彻底消除 `Option<NamedNode>` 歧义：
/// - `PreserveQuadGraph`: 尊重每条 `Quad.g` 自身归属（SPARQL `INSERT DATA` / TriG 多图整批等）；
/// - `Fixed(g_opt)`: 强制覆盖为单一目标图（`Fixed(None)` = `DEFAULT_GRAPH`，即使用户传入非空 TriG 具名图载荷）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphTarget {
    PreserveQuadGraph,
    Fixed(Option<NamedNode>),
}

impl GraphTarget {
    #[inline]
    pub fn resolve_effective_graph<'a>(
        &'a self,
        quad_g: Option<&'a NamedNode>,
    ) -> Option<&'a NamedNode> {
        match self {
            Self::PreserveQuadGraph => quad_g,
            Self::Fixed(target) => target.as_ref(),
        }
    }
}

/// `#150` 写门外并行准备结果：封装后端专属的预编码、只读查表与去重批（非磁盘引擎默认空壳）。
pub struct PreparedWriteBatch {
    pub(crate) inner: Option<Box<dyn std::any::Any + Send>>,
}

impl PreparedWriteBatch {
    pub fn empty() -> Self {
        Self { inner: None }
    }

    pub fn is_prepared(&self) -> bool {
        self.inner.is_some()
    }
}

pub trait WriteTx {
    /// Create an identity without inserting a quad. false means already present.
    fn create_graph(&mut self, _graph: &NamedNode) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    /// Remove a named graph identity and all its quads atomically.
    fn drop_graph(&mut self, _graph: &NamedNode) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    /// 插入；false = 已存在（幂等）
    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError>;
    /// 批量插入；返回实际新增条数（默认逐条委托，存储实现可覆写以批编码/批落盘）
    fn insert_batch(&mut self, quads: &[Quad]) -> Result<usize, StorageError> {
        let mut added = 0usize;
        for q in quads {
            if self.insert(q)? {
                added += 1;
            }
        }
        Ok(added)
    }
    /// 固定目标图批量插入（跳过逐条克隆 `quad.g`）。
    fn insert_batch_in_graph(
        &mut self,
        graph: Option<&NamedNode>,
        quads: &[Quad],
    ) -> Result<usize, StorageError> {
        let mut added = 0usize;
        for q in quads {
            let scoped = Quad {
                g: graph.cloned(),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            };
            if self.insert(&scoped)? {
                added += 1;
            }
        }
        Ok(added)
    }
    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError>;
    /// `#150` 应用写门外自包含预编码批次（内置 `GraphTarget`）；返回 `Ok(true)` 表示已由快路径应用，`Ok(false)` 由调用方退回标准 `remove`/`insert_batch`。
    fn apply_prepared_batch(
        &mut self,
        _prepared: &PreparedWriteBatch,
    ) -> Result<bool, StorageError> {
        Ok(false)
    }
    fn commit(self: Box<Self>) -> Result<(), StorageError>;

    /// 在已持有单写者门的前提下，返回本事务即将提交的确定性 `txid`。
    /// 供同事务写入事件日志时绑定自身提交世代，消除双事务撕裂窗口。
    fn pending_txid(&self) -> Option<u64> {
        None
    }
}

pub trait Dataset {
    type G: Graph;
    type Tx: WriteTx;

    fn tenant(&self) -> TenantId;
    fn default_graph(&self) -> Result<Self::G, StorageError>;
    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError>;

    /// 带超时的写事务获取（默认直接委托 `begin_write`；支持条件变量的引擎可覆写以消除退避睡眠）
    fn begin_write_wait(
        &self,
        _timeout: std::time::Duration,
    ) -> Result<Box<Self::Tx>, StorageError> {
        self.begin_write()
    }

    /// 批 BP（定向复测新观察）：WAL 积压阈值触发 checkpoint——
    /// 写 handler 尾部调用；DiskDataset = pending_commits 超阈值时影子写
    /// （默认 no-op——内存引擎/无 WAL 引擎零行为）
    fn maybe_checkpoint(&self) -> Result<(), String> {
        Ok(())
    }

    /// 批 BO（Debt #74 清偿，写原子性）：当前已提交版本——UPDATE 读-写原子化
    /// 的验证锚：WHERE 物化时记录 v0，`begin_write` 持写门后复核——不一致 =
    /// 物化基于过期状态（并发提交插队），须持门重物化（语义对齐 Jena 事务
    /// 串行化：编辑 = 持门时刻最新已提交状态的函数）。None = 引擎无版本观测
    /// （保守退化为既有两步形态——库级调用方/嵌入式单线程场景无并发面）。
    ///
    /// **批 CA（ADR-CA1）语义钉版 = 持久版本坐标（txid）**：单调推进允许
    /// gap（提案烧毁/调试钩子跳号）绝不 reuse；DiskDataset 跨进程持久
    /// （superblock last_ckpt + WAL 回放恢复，空写集 commit 亦不回退——
    /// ADR-CA2 孤儿 Commit 修复）、集群 RaftDataset 跨节点同一（raft 日志
    /// 前缀确定性 apply）；MemoryDataset 维持进程内纪元（内存引擎无跨进程
    /// 承诺——诚实口径）。消费面：BO 锚（单调不等检测）+ 批 BZ 钉扎票/会话
    /// snapshotVersion/drift（跨进程、跨节点同一性坐标）。
    fn committed_version(&self) -> Option<u64> {
        None
    }

    /// `#150`: Whether this backend supports staged-snapshot read-pattern conflict validation
    /// alongside pipelined WAL group commit.
    fn supports_staged_read_validation(&self) -> bool {
        false
    }

    /// `#150`: Latest logically staged (or durably committed) version coordinate visible
    /// inside the write gate. External readers still observe only `committed_version()`.
    fn staging_version(&self) -> Option<u64> {
        self.committed_version()
    }

    /// `#150`: Conservative conflict check for all staged/committed writes strictly after
    /// `since_txid` against `read_set`. Must have zero false negatives: returns `true`
    /// whenever any intervening write could affect any recorded pattern or ring capacity
    /// was exceeded.
    fn has_write_conflict_since(&self, since_txid: u64, _read_set: &ReadPatternSet) -> bool {
        self.staging_version() != Some(since_txid)
    }

    /// `#150`: Read view bound to `tx`'s own base snapshot (which reflects the latest staged
    /// snapshot while holding `WritePermit`), used only when conflict re-evaluation is required.
    fn tx_base_graph(&self, _tx: &Self::Tx) -> Option<Self::G> {
        None
    }

    /// `#150`: Prepare a batch of deletes/inserts outside the write gate (term encoding,
    /// read-only dictionary lookup, and in-batch deduplication). Default returns an empty handle.
    fn prepare_write_batch(
        &self,
        _target: GraphTarget,
        _deletes: &[Quad],
        _inserts: &[Quad],
    ) -> Result<PreparedWriteBatch, StorageError> {
        Ok(PreparedWriteBatch::empty())
    }

    /// `#150`: Hint whether the write gate is currently busy so uncontended single-writer
    /// bulk loads can avoid allocating an intermediate prepared buffer.
    fn is_write_gate_busy(&self) -> bool {
        false
    }

    /// 批 CE Wave 2a（P3 #15，ADR-009）：reifier 反查索引——给定 triple term
    /// 返回其全部 reifier 词项（`r rdf:reifies <<(…)>>` 挂接集）。缺省 None =
    /// 实现无索引（红线 4 提供方法扩展，pin_snapshot 同先例）；Some(空) =
    /// 有索引且无挂接
    fn reifiers_of(&self, _tt: &rena_rdf::term::Term) -> Option<Vec<rena_rdf::term::Term>> {
        None
    }

    /// Issue `#151` (`V6-M02`): 可传播存储损坏错误的 `reifiers_of`
    fn try_reifiers_of(
        &self,
        tt: &rena_rdf::term::Term,
    ) -> Result<Option<Vec<rena_rdf::term::Term>>, StorageError> {
        Ok(self.reifiers_of(tt))
    }

    /// 批 BZ（ADR-BZ1）：钉扎当前已提交快照，返回票证。钉扎后该快照在
    /// release_pinned 前保持可读（MVCC 结构共享，读者零阻塞）。提供方法扩展
    /// （红线 4 向后兼容，knn_neighbors/backup_to 同先例）：缺省 =
    /// Unsupported fail-closed（无快照钉扎能力的引擎——如 MemoryDataset，
    /// 与批 BW 会话钉扎的 memory 降级口径一致）。
    fn pin_snapshot(&self) -> Result<SnapshotTicket, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 批 BZ（ADR-BZ1）：在钉扎票对应的快照上取只读图视图（读已钉扎版本，
    /// 不受后续提交影响）。票不存在/已释放 → Err（PinnedTicketNotFound——
    /// 精确文案面，HTTP 装配层映射 410）。缺省 Unsupported fail-closed。
    fn read_pinned(&self, _ticket_id: u64) -> Result<Self::G, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 批 BZ（ADR-BZ1）：显式释放钉扎票（生命周期纪律——钉扎持有内存引用，
    /// 泄露撑爆上限由实现侧容量护栏 fail-closed 兜底）。票不存在 → Err
    /// （PinnedTicketNotFound）。缺省 Unsupported fail-closed。
    fn release_pinned(&self, _ticket_id: u64) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 批 BZ（ADR-BZ1）：当前钉扎计数（指标/观测面——pinnedCount gauge 数据源）。
    /// 缺省 0（无钉扎能力引擎恒零）。
    fn pinned_count(&self) -> usize {
        0
    }

    /// 能力探测【v2】：kNN 邻域（未实现的引擎返回 Unsupported，优雅降级，STO-065）
    fn knn_neighbors(&self, _query: &[f32], _k: usize) -> Result<Vec<(NodeId, f32)>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 能力探测【v2】：PPR 邻域展开（未实现的引擎返回 Unsupported，STO-065）
    fn ppr_expand(
        &self,
        _seeds: &[NodeId],
        _depth: usize,
        _alpha: f32,
        _top: usize,
    ) -> Result<Box<dyn Iterator<Item = (NodeId, f32)>>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：持久化健康检查点提示——持久引擎把内存
    /// 索引/字典全量落盘并截断 WAL（DiskDataset::checkpoint）；内存引擎缺省
    /// no-op。消费面 = 装配层周期任务 + 优雅关停收尾（批 BJ 起 checkpoint
    /// 机制首获生产接线——此前全链零调用，WAL/脏槽/字典记账无界增长）。
    /// 提供方法扩展（红线 4 向后兼容，graph_nonempty 同先例）。
    fn checkpoint_hint(&self) -> Result<(), String> {
        Ok(())
    }

    /// `#194` HTTP `/$/datasets/{ds}/compact` 触发的冷热分层全量压缩提示；
    /// 默认回退至 `checkpoint_hint()`，磁盘数据集可覆写为 `v8` 全量压缩。
    fn compact_hint(&self) -> Result<(), String> {
        self.checkpoint_hint()
    }

    /// 批 BJ（ADR-BJ5，工单 R4）：动态库创建元数据持久化（重启自动重注册的
    /// unionDefaultGraph 恢复源）。DiskDataset 写数据目录内 rena-dataset.json；
    /// 缺省 no-op（内存引擎无目录）。
    fn persist_dynamic_meta(&self, _union_default_graph: bool) {}

    /// 批 BJ（ADR-BJ5，工单 R4）：动态库删除墓碑持久化——重启扫描跳过已删
    /// 库（注册表摘除语义跨重启保持：磁盘保留但不再自动回注册）。
    fn persist_deleted(&self) {}

    /// 批 BJ（ADR-BJ5，工单 R4）：动态库元数据读取（重启扫描消费）：
    /// Some((union, deleted)) = 元数据在；None = 无元数据（非动态创建目录）。
    fn read_dynamic_meta(&self) -> Option<(bool, bool)> {
        None
    }

    /// 批 BV（ADR-BV5）：在线备份——把当前 dataset 状态以 RNBK 封套写入
    /// `path`（checkpoint 产物快照 + 增量段；返回备份点 max_txid——PITR
    /// 恢复的事务上界源）。缺省 Err = 引擎无备份能力（内存引擎——无落盘
    /// 状态可打包）。提供方法扩展（红线 4 向后兼容，raw_stats 同先例）：
    /// DiskDataset = 单机备份；RaftDataset（rena-server）= leader 校验 +
    /// 驱动线程串行集群备份。
    fn backup_to(&self, _path: &std::path::Path) -> Result<u64, String> {
        Err("该引擎不支持备份（内存引擎无落盘状态）".into())
    }
}

/// 只读快照视图（功能详细设计 §3.3.8/L1216 设计债补齐，批 F ADR-F1）：
/// rena-sparql/rena-shacl/rena-owl 共享的「MVCC 快照，全程一致」读语义概念。
/// 语义 = Graph 读视图 + 调用方契约（快照期间不写）；纯追加新 trait，
/// 对一切 `T: Graph` blanket impl——`Dataset`/`Graph`/`WriteTx` 签名零改动（红线 4）。
pub trait ReadOnlySnapshot: Graph {}

impl<T: Graph> ReadOnlySnapshot for T {}
