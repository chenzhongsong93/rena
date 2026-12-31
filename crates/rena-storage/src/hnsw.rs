//! 批 AH（ADR-AH1/AH2）+ 批 AK（ADR-AK1/AK2）：HNSW 近似最近邻索引
//! （向量·其二·其三，库级）。
//!
//! - 算法 = Malkov & Yashunin《Efficient and robust approximate nearest
//!   neighbor search using Hierarchical Navigable Small World graphs》
//!   （TPAMI 2018）标准形态：多层邻接图 + 自顶层贪心下降 + ef 宽度候选集
//!   扩展（SEARCH-LAYER，论文 Alg 1/2）；层高按指数分布抽样（乘子
//!   mL = 1/ln(M)），层 0 度上限 2M、其余层 M（论文 M_max0 约定）。
//! - 距离 = 欧氏距离**平方**（与开根比较单调性等价——内部比较省 sqrt，出口
//!   开根），与批 AD 精确 kNN（rena-sparql physical.rs execute_knn_scan）
//!   同口径；向量承载 = rena:embedding "f1,f2,..." simple literal（RENA_EMBEDDING
//!   常量单源在本模块，查询面引用对齐；词法解析单源 = 本模块
//!   `parse_embedding_vector`，批 AK 起 rena-sparql 查询面委托之）。
//! - **确定性军规（ADR-AH1）**：层高抽样与建图顺序均由固定种子 SplitMix64
//!   驱动（零新依赖手滚，不引 rand）——同种子 + 同插入序列 ⇒ 逐字段相同
//!   索引（STO-092 PartialEq 全结构锁）；全部堆序/排序以 (d², id) 全序决胜，
//!   不依赖迭代器序。
//! - 邻居选择 = **论文 Alg 4 启发式多样性选择**（批 AK ADR-AK1 升级——批 AH
//!   为朴素 top-M，高维枢纽覆盖丢失见台账踩坑②；keepPrunedConnections
//!   回填开关缺省开，理由见 `select_neighbors_heuristic` 文档）。
//! - 删除 = 软删除（墓碑）：点保留在图中承担路由（连通性保持），结果输出
//!   面排除；硬删除/图修复/墓碑压缩归续批（ADR-AH5）。
//! - 承载面：泛型 payload `T`（查询面 = rena-rdf Term）；**维度一致契约由
//!   调用方保证**（查询面按查询维度过滤后建库——批 AD「维度不齐跳过」同
//!   语义；debug_assert 钉契约）。
//! - **持久化（批 AK ADR-AK2）**：`export_bytes`/`import_bytes` 手滚二进制
//!   sidecar 格式（魔数 + 版本 + FNV-1a 校验和，坏输入 fail-closed Err；
//!   零新依赖不引 serde/bincode）——payload 编解码契约 = `HnswPayloadCodec`
//!   （查询承载面特化实现：rena-rdf Term）；DiskDataset 便利装载/重建面 =
//!   `DiskDataset::hnsw_sidecar`（disk.rs，世代 = rena:embedding 三元组计数）。

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// usize 键恒等哈希（visited 集专用）：跳过 SipHash——debug 构建/大 N 下
/// SEARCH-LAYER 的 visited 判重是热路径（确定性不受影响：仅判重无迭代序依赖）
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write_usize(&mut self, v: usize) {
        self.0 = v as u64;
    }
    fn write(&mut self, bytes: &[u8]) {
        // 回退混合（usize 键不走此路径；防御实现完整）
        for &b in bytes {
            self.0 = self.0.wrapping_mul(31).wrapping_add(b as u64);
        }
    }
}

/// visited 集类型别名（恒等哈希构造器）
type IdSet = HashSet<usize, BuildHasherDefault<IdHasher>>;

/// 批 AD（ADR-AD1）向量承载谓语 rena:embedding——(node, rena:embedding,
/// "f1,f2,..."^^simple) 存量三元组。批 AH 起常量单源在本模块（查询面
/// rena-sparql physical.rs RENA_EMBEDDING 引用此值，两侧零漂移）
pub const RENA_EMBEDDING: &str = "https://rena.dev/ns#embedding";

/// SplitMix64 固定种子伪随机（批 AH 军规：零新依赖——手滚，不引 rand）。
/// 公共领域算法形态（Steele/Dom/Lea）；测试数据生成复用（STO-092 段）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// 固定种子构造（确定性锚：同种子 = 同流）
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// 推进一个 u64（黄金比例增量 + 二轮 xmix）
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// (0,1) 开区间均匀样本（层高抽样 -ln(u) 恒有限；+0.5 偏置避开 0）
    pub fn next_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
}

/// HNSW 构建参数（批 AH ADR-AH2：缺省 = 论文推荐中档——1k~10k 点规模；
/// 批 AK ADR-AK1：+ keep_pruned 开关）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HnswParams {
    /// 每点每层邻居选择数 M（层 0 邻接上限 2M——论文 M_max0 约定）。
    /// 构造期下限钳 2（mL = 1/ln(M) 在 M=1 除零）
    pub m: usize,
    /// 建图期候选集宽度 ef_construction（下限钳 1）
    pub ef_construction: usize,
    /// 查询期候选集宽度缺省 ef_search（下限钳 1；单查询可 search_with_ef 覆写）
    pub ef_search: usize,
    /// 层高抽样种子（确定性军规：固定值）
    pub seed: u64,
    /// 批 AK（ADR-AK1）：论文 Alg 4 keepPrunedConnections——启发式选中不足 M
    /// 时以被弃者近序回填至 M。**缺省 true 理由**：回填保证节点度数贴近上限
    /// （图连通性/搜索覆盖下界——批 AH 实测朴素 top-M 靠满度密度在 efs=200
    /// 达 recall 1.0；纯启发式（不回填）主动降度，均匀负载下召回不抵度密度
    /// 损失），keepPruned=true = 多样性优先序 + 度密度兼得，缺省档召回不回退
    /// （预注册矩阵复测四格 ≥0.99 见台账批 AK 段）
    pub keep_pruned: bool,
}

impl Default for HnswParams {
    fn default() -> Self {
        // M=16 论文中档；efc=100 建图档（批 AH 实测调参：efc 200→100 建图
        // 减 1/3 召回无损）；efs=300（批 AK ADR-AK1 复测调参：邻居选择升级
        // Alg 4 启发式后，均匀高维格 dim=64/N=10k 实测 efs=200 recall 0.9800
        // < 0.99 预注册阈 → efs 300 复测 1.0000〔调参过程全表见台账 batchAK §1
        // ——efc 300/efs 200 亦达 1.0 但建图成本 ~3×；efs 是查询侧廉价旋钮，
        // efc 保持批 AH 建图优化〕）；seed = "RENA" 字节序
        Self {
            m: 16,
            ef_construction: 100,
            ef_search: 300,
            seed: 0x5245_4E41,
            keep_pruned: true,
        }
    }
}

/// 距离堆元素：f64 全序化（`total_cmp` + id 决胜）——NaN 不 panic、平距
/// 确定序（建图/查询全程确定性的排序前置）。批 AK 起公开（ADR-AK1：
/// `select_neighbors_heuristic` 公开面的候选形态）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistId {
    /// 至锚点/查询的欧氏距离平方
    pub d2: f64,
    /// 点 id（插入序）
    pub id: usize,
}

impl Eq for DistId {}

impl Ord for DistId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.d2
            .total_cmp(&other.d2)
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for DistId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 欧氏距离平方（内部比较口径；维度一致契约调用方保证——debug_assert 钉）。
/// 手工下标循环：debug 构建下比 zip 迭代器链快数倍（召回矩阵 N=10k 热路径）
#[inline]
fn dist2(a: &[f64], b: &[f64]) -> f64 {
    debug_assert_eq!(
        a.len(),
        b.len(),
        "HnswIndex 维度一致契约：调用方保证（查询面按查询维度过滤建库）"
    );
    // 批 CE Wave 2b（P2 #13 NaviX in-buffer distance + Rust SIMD 面）：
    // chunks_exact(8) 八车道展开 —— 等宽分块使 LLVM 生成 SIMD（AVX2 FMA
    // 通路）；尾段标量。微基准锚 = STO-161（对比标量基线）
    let n = a.len().min(b.len());
    let mut lanes = [0.0f64; 8];
    let ac = &a[..n];
    let bc = &b[..n];
    let mut ac_it = ac.chunks_exact(8);
    let mut bc_it = bc.chunks_exact(8);
    for (ca, cb) in ac_it.by_ref().zip(bc_it.by_ref()) {
        for l in 0..8 {
            let d = ca[l] - cb[l];
            lanes[l] += d * d;
        }
    }
    let mut sum = (lanes[0] + lanes[1])
        + (lanes[2] + lanes[3])
        + (lanes[4] + lanes[5])
        + (lanes[6] + lanes[7]);
    for (x, y) in ac_it.remainder().iter().zip(bc_it.remainder()) {
        let d = x - y;
        sum += d * d;
    }
    // 防御：a/b 不等长时尾部差按标量补（契约 = 等长；防御臂不静默）
    if a.len() != b.len() {
        let (longer, short_len) = if a.len() > b.len() {
            (a, b.len())
        } else {
            (b, a.len())
        };
        for x in &longer[short_len..] {
            sum += x * x;
        }
    }
    sum
}

/// 批 AK（ADR-AK1）：论文 Algorithm 4（SELECT-NEIGHBORS-HEURISTIC）——
/// 按近序遍历候选，仅保留比已选集**所有**成员更近于锚点者（多样性保链：
/// 近旁冗余点让位给方向覆盖点——批 AH 朴素 top-M 在高维丢枢纽覆盖的根治，
/// 台账踩坑②）。
///
/// - **调用方契约**：candidates 已按 `(d², id)` 升序（d² = 至锚点距离平方
///   ——建图路径 search_layer 返回序 / 收缩路径显式排序，天然满足）；
///   候选 id 均 < vectors.len()。
/// - `keep_pruned` = 论文 keepPrunedConnections：被弃者按近序回填至 M——
///   **缺省开理由**：纯启发式主动降度（选中数可 < M），均匀负载下度密度
///   损失不抵多样性收益；回填后节点度数贴近上限（图连通性/搜索覆盖下界
///   与朴素选择等），成员序为多样性优先——两头兼得（hnswlib 同款取舍）。
/// - **确定性军规不破**：给定候选序（升序）输出确定——全程无迭代器序依赖、
///   距离平局以输入序（(d², id) 升序）决胜。
/// - 候选数 ≤ M 时全取（论文 |C| < M 情形）。
/// - extendCandidates（论文 Alg 4 第二开关）**不实现**：均匀/低维负载增益
///   不抵建图成本 ×邻居数放大（hnswlib 同不开），裁决登记台账批 AK 段。
pub fn select_neighbors_heuristic(
    vectors: &[Vec<f64>],
    candidates: &[DistId],
    m: usize,
    keep_pruned: bool,
) -> Vec<usize> {
    if m == 0 || candidates.len() <= m {
        return candidates.iter().map(|d| d.id).collect();
    }
    let mut selected: Vec<usize> = Vec::with_capacity(m);
    let mut discarded: Vec<usize> = Vec::new();
    for c in candidates {
        if selected.len() == m {
            break;
        }
        // e 比 q 更近于任一已选 r（d(e,q) < min_r d(e,r)，严格比较——平局弃）；
        // d(e,q) 即 c.d2（候选序契约），d(e,r) 现算
        let keep = selected
            .iter()
            .all(|&r| c.d2 < dist2(&vectors[c.id], &vectors[r]));
        if keep {
            selected.push(c.id);
        } else {
            discarded.push(c.id);
        }
    }
    if keep_pruned {
        for id in discarded {
            if selected.len() == m {
                break;
            }
            selected.push(id);
        }
    }
    selected
}

/// 批 AK（ADR-AK2）：rena:embedding 向量词法 `"f1,f2,..."` 解析**单源**
/// （simple literal；trim + Rust f64 词法；空/任一段坏 → None）——
/// rena-sparql 查询面（physical.rs parse_embedding_literal 委托此函数，
/// 行为逐字不变）与 DiskDataset sidecar 建库共用，两侧零漂移
pub fn parse_embedding_vector(lex: &str) -> Option<Vec<f64>> {
    let v: Option<Vec<f64>> = lex
        .split(',')
        .map(|c| c.trim().parse::<f64>().ok())
        .collect();
    v.filter(|v| !v.is_empty())
}

/// HNSW 索引（泛型 payload `T`——查询面 = rena-rdf Term，测试可用 usize）。
/// PartialEq 派生含 rng 状态——同种子同插入序列两索引全结构相等（STO-092 锚）
#[derive(Debug, PartialEq)]
pub struct HnswIndex<T> {
    params: HnswParams,
    vectors: Vec<Vec<f64>>,
    payloads: Vec<T>,
    /// 点 → 层 → 邻接表（层 0 上限 2m，其余 m；批 AK ADR-AK1：邻居选择 =
    /// 论文 Alg 4 启发式 + keepPruned 回填，见 select_neighbors_heuristic）
    links: Vec<Vec<Vec<usize>>>,
    /// 软删除墓碑（路由面保留、结果面排除——ADR-AH5）
    deleted: Vec<bool>,
    entry: Option<usize>,
    max_level: usize,
    /// 层高抽样流（插入序驱动；确定性军规）
    rng: SplitMix64,
    /// 图世代（批 AK ADR-AK2）：调用方语义 = rena:embedding 三元组计数——
    /// sidecar/跨查询缓存的世代对齐判定用；构造缺省 0。计入 PartialEq
    /// （export→import roundtrip 逐字等价锁 STO-100 含此字段）
    generation: u64,
    /// 批 CE Wave 2b（P3 #14）：字段 IRI（承载谓语——复合向量键 FieldId；
    /// 缺省 RENA_EMBEDDING）。export_bytes v2 头部自报
    field: String,
    /// 批 CE Wave 2b（P2 #13 NaviX CSR lower layer）：层 0 邻接的 CSR 冻结
    /// 视图（扁平 offsets+targets——缓存行局部性，替代三层嵌套 Vec 的
    /// 指针追逐）。惰性构建 + 点数失效（vectors.len 变即重建）；RwLock
    /// 保持 Arc<HnswIndex> 跨查询共享的 Sync 契约（RefCell 会破坏）
    csr0: Csr0Cache,
}

/// CSR 缓存包装：PartialEq 恒真（纯派生缓存——是否已构建不影响索引语义，
/// export→import roundtrip 等价锁 STO-100 不因缓存态破裂）；Debug 透传
#[derive(Debug)]
struct Csr0Cache(std::sync::RwLock<Option<Csr0>>);
impl PartialEq for Csr0Cache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}
impl Default for Csr0Cache {
    fn default() -> Self {
        Self(std::sync::RwLock::new(None))
    }
}

/// 层 0 邻接 CSR 视图（offsets 长度 = 点数+1；targets = 压缩邻接）
#[derive(Debug, Clone)]
struct Csr0 {
    nodes_len: usize,
    offsets: Vec<u64>,
    targets: Vec<u32>,
}

impl<T> HnswIndex<T> {
    /// 构造（参数下限钳制：m≥2 防 mL 除零、ef_construction/ef_search≥1）
    pub fn new(params: HnswParams) -> Self {
        let params = HnswParams {
            m: params.m.max(2),
            ef_construction: params.ef_construction.max(1),
            ef_search: params.ef_search.max(1),
            seed: params.seed,
            keep_pruned: params.keep_pruned,
        };
        Self {
            rng: SplitMix64::new(params.seed),
            params,
            vectors: Vec::new(),
            payloads: Vec::new(),
            links: Vec::new(),
            deleted: Vec::new(),
            entry: None,
            max_level: 0,
            generation: 0,
            field: RENA_EMBEDDING.to_string(),
            csr0: Csr0Cache::default(),
        }
    }

    /// 字段标注（批 CE Wave 2b：建库方按承载谓语标注——export v2 头部自报；
    /// import 校验字段一致，不一致 = Err〔拼装错索引防静默〕）
    pub fn set_field(&mut self, field: &str) {
        field.clone_into(&mut self.field);
    }

    /// 字段读取（复合向量键 FieldId 观测面）
    pub fn field(&self) -> &str {
        &self.field
    }

    /// CSR 视图取读（惰性构建：缺席/点数漂移 → 写锁重建后读）
    fn csr0_get(&self) -> std::sync::RwLockReadGuard<'_, Option<Csr0>> {
        {
            let g = self.csr0.0.read().unwrap_or_else(|e| e.into_inner());
            if g.as_ref()
                .is_some_and(|c| c.nodes_len == self.vectors.len())
            {
                return g;
            }
        }
        {
            let mut g = self.csr0.0.write().unwrap_or_else(|e| e.into_inner());
            let mut offsets = Vec::with_capacity(self.vectors.len() + 1);
            let mut targets = Vec::new();
            offsets.push(0u64);
            for l0 in self.links.iter().map(|l| l.first()) {
                if let Some(l0) = l0 {
                    targets.extend(l0.iter().map(|&t| t as u32));
                }
                offsets.push(targets.len() as u64);
            }
            *g = Some(Csr0 {
                nodes_len: self.vectors.len(),
                offsets,
                targets,
            });
        }
        self.csr0.0.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 图世代读取（批 AK ADR-AK2：sidecar/缓存世代对齐判定）
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 图世代写入（批 AK ADR-AK2：建库方按「rena:embedding 三元组计数」
    /// 语义标注——export_bytes 随文件持久化）
    pub fn set_generation(&mut self, g: u64) {
        self.generation = g;
    }

    /// 向量维度（首点维度；空索引 = 0）——批 AK ADR-AK2：sidecar 维度
    /// 对齐判定观测面（维度一致契约由建库方保证，此处为事后只读）
    pub fn dim(&self) -> usize {
        self.vectors.first().map_or(0, |v| v.len())
    }

    /// 构建参数快照（钳制后）
    pub fn params(&self) -> HnswParams {
        self.params
    }

    /// 已插入点数（含墓碑）
    pub fn len(&self) -> usize {
        self.vectors.len()
    }

    /// 空索引判定
    pub fn is_empty(&self) -> bool {
        self.vectors.is_empty()
    }

    /// 存活点数（剔除墓碑）
    pub fn alive_len(&self) -> usize {
        self.deleted.iter().filter(|d| !**d).count()
    }

    /// 存活点数别名（#137 §8.B HNSW 增量/墓碑率门控观测面）
    pub fn live_len(&self) -> usize {
        self.alive_len()
    }

    /// 已软删除（墓碑）点数
    pub fn deleted_len(&self) -> usize {
        self.deleted.iter().filter(|d| **d).count()
    }

    /// 墓碑占比（空索引 = 0.0）
    pub fn tombstone_ratio(&self) -> f64 {
        if self.deleted.is_empty() {
            0.0
        } else {
            self.deleted_len() as f64 / self.deleted.len() as f64
        }
    }

    /// 估算索引驻留内存字节数（vectors + links + deleted + payloads，供 LRU 字节上限会计）
    pub fn estimated_bytes(&self) -> usize {
        let vec_bytes: usize = self
            .vectors
            .iter()
            .map(|v| std::mem::size_of::<Vec<f64>>() + v.capacity() * std::mem::size_of::<f64>())
            .sum();
        let link_bytes: usize = self
            .links
            .iter()
            .map(|levels| {
                std::mem::size_of::<Vec<Vec<usize>>>()
                    + levels.capacity() * std::mem::size_of::<Vec<usize>>()
                    + levels
                        .iter()
                        .map(|l| l.capacity() * std::mem::size_of::<usize>())
                        .sum::<usize>()
            })
            .sum();
        let del_bytes = self.deleted.capacity() * std::mem::size_of::<bool>();
        let payload_bytes = self.payloads.capacity() * (std::mem::size_of::<T>() + 64);
        std::mem::size_of::<Self>()
            + vec_bytes
            + link_bytes
            + del_bytes
            + payload_bytes
            + self.field.capacity()
    }

    /// 克隆独立索引副本（重置派生 CSR 视图，供缓存线程外增量 update/delete 使用）
    pub fn clone_index(&self) -> Self
    where
        T: Clone,
    {
        Self {
            params: self.params,
            vectors: self.vectors.clone(),
            payloads: self.payloads.clone(),
            links: self.links.clone(),
            deleted: self.deleted.clone(),
            entry: self.entry,
            max_level: self.max_level,
            rng: self.rng,
            generation: self.generation,
            field: self.field.clone(),
            csr0: Csr0Cache::default(),
        }
    }

    /// 点 payload 只读访问（id = 插入序；越界 None）
    pub fn payload(&self, id: usize) -> Option<&T> {
        self.payloads.get(id)
    }

    /// 点是否墓碑（越界 false）
    pub fn is_deleted(&self, id: usize) -> bool {
        self.deleted.get(id).copied().unwrap_or(false)
    }

    /// 层高抽样：level = floor(-ln(u) · mL)，u ∈ (0,1)（论文 §4.2 指数分布；
    /// u ≥ 0.5/2⁵³ ⇒ -ln(u) ≤ ~37.4，层高天然有界）
    fn sample_level(&mut self) -> usize {
        let u = self.rng.next_unit();
        let ml = 1.0 / (self.params.m as f64).ln();
        ((-u.ln()) * ml) as usize
    }

    /// 插入一个点（论文 Alg 1）：上层贪心下降（ef=1）至新点层高 +1，再自
    /// min(level, max_level) 逐层向下 ef_construction 候选集选 top-M 双向
    /// 连边（超限邻收缩）；层高新高于顶层 → 入口/顶层前移
    pub fn insert(&mut self, vector: Vec<f64>, payload: T) {
        *self.csr0.0.write().unwrap_or_else(|e| e.into_inner()) = None; // CSR 失效
        let id = self.vectors.len();
        let level = self.sample_level();
        self.vectors.push(vector);
        self.payloads.push(payload);
        self.deleted.push(false);
        self.links.push(vec![Vec::new(); level + 1]);
        let Some(ep0) = self.entry else {
            // 首点：仅立入口
            self.entry = Some(id);
            self.max_level = level;
            return;
        };
        // 上层贪心（ef=1）：max_level ↓ level+1——只路由不连边
        let mut eps: Vec<usize> = vec![ep0];
        for lc in ((level + 1)..=self.max_level).rev() {
            let w = self.search_layer(&self.vectors[id], &eps, 1, lc);
            if let Some(nearest) = w.first() {
                eps = vec![nearest.id];
            }
        }
        let m = self.params.m;
        // 连层：min(level, max_level) ↓ 0（层 0 上限 2m，其余 m——M_max0 约定）
        for lc in (0..=level.min(self.max_level)).rev() {
            let w = self.search_layer(
                &self.vectors[id],
                &eps,
                self.params.ef_construction.max(m),
                lc,
            );
            // 批 AK（ADR-AK1）：邻居选择 = 论文 Alg 4 启发式（keep_pruned
            // 缺省开）——候选 w 已按 (d², id) 升序（search_layer 返回序，
            // 调用方契约）；批 AH 朴素 top-M 升级替换
            let sel = select_neighbors_heuristic(&self.vectors, &w, m, self.params.keep_pruned);
            for n in sel {
                self.links[id][lc].push(n);
                self.links[n][lc].push(id);
                let cap = if lc == 0 { 2 * m } else { m };
                if self.links[n][lc].len() > cap {
                    self.shrink_to(n, lc, cap);
                }
            }
            // 下一层入口 = 本层候选集（论文 ep ← W）
            eps = w.iter().map(|d| d.id).collect();
        }
        if level > self.max_level {
            self.max_level = level;
            self.entry = Some(id);
        }
    }

    /// 邻接超限收缩（批 AK ADR-AK1：朴素截断 → 论文 Alg 4 启发式收缩——
    /// 以 n 为锚对现有邻接集启发式选 cap 个；keep_pruned=true 时补足至 cap，
    /// 度密度与朴素截断等、成员序为多样性优先）
    fn shrink_to(&mut self, n: usize, lc: usize, cap: usize) {
        let mut cands: Vec<DistId> = std::mem::take(&mut self.links[n][lc])
            .into_iter()
            .map(|other| DistId {
                d2: dist2(&self.vectors[n], &self.vectors[other]),
                id: other,
            })
            .collect();
        cands.sort();
        let kept = select_neighbors_heuristic(&self.vectors, &cands, cap, self.params.keep_pruned);
        self.links[n][lc] = kept;
    }

    /// SEARCH-LAYER（论文 Alg 2）：自入口 eps 在 layer 层扩展 ef 宽度候选集，
    /// 返回按 (d², id) 升序的结果（ef ≥ 1 钳制）
    /// 建图内部通道（无 prefilter、**不走 CSR**——CSR 冻结视图与插入期
    /// 链接中间态不兼容：中途快照陈旧钉版事故——sto165 实证；CSR 失效
    /// 另由 insert/delete 主动清 None 双保险）
    fn search_layer(&self, query: &[f64], eps: &[usize], ef: usize, layer: usize) -> Vec<DistId> {
        self.search_layer_pf(query, eps, ef, layer, None, false)
    }

    /// 批 CE Wave 2b（P2 #13 NaviX prefiltering）：allowed = 节点级谓词
    ///（Some 时 id 不满足谓词 = 参与路由遍历但不进结果集——prefilter 语义，
    /// 与后置过滤的本质差别 = 宽度槽位不被废候选占用，召回不退化）
    fn search_layer_pf(
        &self,
        query: &[f64],
        eps: &[usize],
        ef: usize,
        layer: usize,
        allowed: Option<&dyn Fn(usize) -> bool>,
        use_csr: bool,
    ) -> Vec<DistId> {
        let ef = ef.max(1);
        let mut visited: IdSet = IdSet::default();
        let mut candidates: BinaryHeap<Reverse<DistId>> = BinaryHeap::new(); // 最近优先
        let mut results: BinaryHeap<DistId> = BinaryHeap::new(); // 最远在顶（宽度界）
        for &e in eps {
            // 防御：入口须存在该层（调用方构造恒满足）
            if self.links.get(e).is_some_and(|l| l.len() > layer) && visited.insert(e) {
                let d = DistId {
                    d2: dist2(&self.vectors[e], query),
                    id: e,
                };
                candidates.push(Reverse(d));
                if allowed.is_none_or(|f| f(e)) {
                    results.push(d);
                }
            }
        }
        while results.len() > ef {
            results.pop();
        }
        // 批 CE Wave 2b（P2 #13 CSR lower layer）：层 0 邻接走 CSR 冻结视图
        //（扁平 targets 缓存行友好）；guard 在循环外取一次（构建至多一次）
        let csr_guard;
        let csr = if layer == 0 && use_csr {
            csr_guard = self.csr0_get();
            csr_guard.as_ref()
        } else {
            None
        };
        while let Some(Reverse(c)) = candidates.pop() {
            // 候选集最近点已比结果集最远点更远且宽度已满 → 提前终止
            if results.len() >= ef && c.d2 > results.peek().map_or(f64::INFINITY, |r| r.d2) {
                break;
            }
            // 邻接迭代双形态：CSR（层 0）/ 嵌套 Vec（上层）
            let mut nb_iter: Box<dyn Iterator<Item = usize> + '_> = match csr {
                Some(c0) => {
                    let (lo, hi) = (c0.offsets[c.id] as usize, c0.offsets[c.id + 1] as usize);
                    Box::new(c0.targets[lo..hi].iter().map(|&t| t as usize))
                }
                None => Box::new(self.links[c.id][layer].iter().copied()),
            };
            for nb in &mut nb_iter {
                if visited.insert(nb) {
                    let d = DistId {
                        d2: dist2(&self.vectors[nb], query),
                        id: nb,
                    };
                    // candidates 恒推（路由面）；results 只收合格候选（prefilter）
                    candidates.push(Reverse(d));
                    if allowed.is_none_or(|f| f(nb))
                        && (results.len() < ef
                            || d.d2 < results.peek().map_or(f64::INFINITY, |r| r.d2))
                    {
                        results.push(d);
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }
        results.into_sorted_vec()
    }

    /// 软删除（墓碑，ADR-AH5）：点保留在图中承担路由（连通性保持），结果
    /// 输出面排除；墓碑占用 ef 宽度槽位的召回损耗归续批（压缩/图修复）。
    /// 返回是否状态翻转（重复删/越界 = false）
    pub fn delete(&mut self, id: usize) -> bool {
        *self.csr0.0.write().unwrap_or_else(|e| e.into_inner()) = None; // CSR 失效
        if id < self.deleted.len() && !self.deleted[id] {
            self.deleted[id] = true;
            true
        } else {
            false
        }
    }

    /// 近似 top-k 查询（ef = 参数缺省 ef_search）——(payload, 欧氏距离) 升序
    pub fn search(&self, query: &[f64], k: usize) -> Vec<(&T, f64)> {
        self.search_with_ef(query, k, self.params.ef_search)
    }

    /// 近似 top-k 查询（ef 显式覆写——ef 钳至 ≥ k；k 超存活存量 = 全存活量
    /// 截断，同批 AD k 边界口径）：自顶层贪心下降（ef=1）至层 1，层 0 以
    /// ef 宽度扩展取 top-k；墓碑过滤后输出
    /// 批 CE Wave 2b（P2 #13 NaviX prefiltering 公开面）：allowed = 节点 id
    /// 谓词（如「该节点的字段/标签在过滤集内」）——不合格候选参与路由遍历
    /// 但不占 ef 宽度槽位（召回不退化——与后置过滤的本质差别）
    pub fn search_prefiltered(
        &self,
        query: &[f64],
        k: usize,
        ef: usize,
        allowed: &dyn Fn(usize) -> bool,
    ) -> Vec<(&T, f64)> {
        let Some(ep0) = self.entry else {
            return Vec::new();
        };
        let ef = ef.max(k).max(1);
        let mut eps: Vec<usize> = vec![ep0];
        for lc in (1..=self.max_level).rev() {
            let w = self.search_layer(query, &eps, 1, lc);
            if let Some(nearest) = w.first() {
                eps = vec![nearest.id];
            }
        }
        let w = self.search_layer_pf(query, &eps, ef, 0, Some(allowed), true);
        w.into_iter()
            .filter(|d| !self.deleted[d.id])
            .take(k)
            .map(|d| (&self.payloads[d.id], d.d2.sqrt()))
            .collect()
    }

    pub fn search_with_ef(&self, query: &[f64], k: usize, ef: usize) -> Vec<(&T, f64)> {
        let Some(ep0) = self.entry else {
            return Vec::new();
        };
        let ef = ef.max(k).max(1);
        let mut eps: Vec<usize> = vec![ep0];
        for lc in (1..=self.max_level).rev() {
            let w = self.search_layer(query, &eps, 1, lc);
            if let Some(nearest) = w.first() {
                eps = vec![nearest.id];
            }
        }
        let w = self.search_layer_pf(query, &eps, ef, 0, None, true);
        w.into_iter()
            .filter(|d| !self.deleted[d.id])
            .take(k)
            .map(|d| (&self.payloads[d.id], d.d2.sqrt()))
            .collect()
    }
}

// ============================================================================
// 批 AK（ADR-AK2）：持久化面——手滚二进制 sidecar 格式（零新依赖，
// 不引 serde/bincode；魔数 + 版本 + FNV-1a 校验和，坏输入 fail-closed Err）
// ============================================================================

/// sidecar 文件魔数（独立于 DiskDataset 数据主文件魔数 RENA——索引是
/// 可再生物，不参与 SUPER_FMT_VERSION 断代门控，见 DiskDataset::hnsw_sidecar
/// 裁决注记）
pub const HNSW_FILE_MAGIC: &[u8; 5] = b"RHNSW";
/// sidecar 格式版本（v1：初始形态——参数/世代/层数/邻接表/payload/校验和；
/// **v2（批 CE Wave 2b，P3 #14）**：头部加字段 IRI（变长 UTF-8 + u32 长度
/// 前缀，rena:embedding 缺省）——v1 文件拒开（世代机制重建，不冒充兼容）。
/// 复合向量键 (NodeId, FieldId) 的持久化承载 = 每字段一个 sidecar 文件 +
/// 头部字段自报）
pub const HNSW_FILE_VERSION: u32 = 2;
/// 「无入口点」哨兵（空索引；合法点 id 空间 0..len 恒小于 u64::MAX）
const HNSW_NO_ENTRY: u64 = u64::MAX;

/// FNV-1a 64 校验和（公共领域参数；payload 区完整性——torn 写/位腐
/// fail-closed：import 重算不匹配即 Err）
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 批 AK（ADR-AK2）：payload 二进制编解码契约——泛型 `T` 的持久化面
/// 特化实现（查询承载面 = rena-rdf Term，见下 impl；测试可用 usize 等）。
/// 编码自包含（长度前缀），解码截断/词法非法 → Err（fail-closed）
pub trait HnswPayloadCodec: Sized {
    /// 编码追加至 `out`
    fn hnsw_encode(&self, out: &mut Vec<u8>);
    /// 自 `buf[*pos]` 解码并推进 `pos`；`depth` = 嵌套层级护栏
    /// （Triple 递归臂用，防恶意深嵌栈溢出——上限 64）
    fn hnsw_decode(buf: &[u8], pos: &mut usize, depth: u32) -> Result<Self, String>;
}

/// 批 AK（ADR-AK2）：Term 编解码——tag 前缀 + u32 LE 长度前缀 UTF-8；
/// tag：0 = NamedNode / 1 = BlankNode / 2 = Literal / 3 = Triple（递归）
impl HnswPayloadCodec for rena_rdf::term::Term {
    fn hnsw_encode(&self, out: &mut Vec<u8>) {
        use rena_rdf::term::{BaseDir, Term};
        fn put_str(s: &str, out: &mut Vec<u8>) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        match self {
            Term::NamedNode(nn) => {
                out.push(0);
                put_str(&nn.0, out);
            }
            Term::BlankNode(b) => {
                out.push(1);
                put_str(b, out);
            }
            Term::Literal(l) => {
                out.push(2);
                put_str(&l.lexical, out);
                match &l.datatype {
                    None => out.push(0),
                    Some(d) => {
                        out.push(1);
                        put_str(&d.0, out);
                    }
                }
                match &l.lang {
                    None => out.push(0),
                    Some(s) => {
                        out.push(1);
                        put_str(s, out);
                    }
                }
                match &l.dir {
                    None => out.push(0),
                    Some(BaseDir::Ltr) => out.push(1),
                    Some(BaseDir::Rtl) => out.push(2),
                }
            }
            Term::Triple(t) => {
                out.push(3);
                t.s.hnsw_encode(out);
                put_str(&t.p.0, out);
                t.o.hnsw_encode(out);
            }
        }
    }

    fn hnsw_decode(buf: &[u8], pos: &mut usize, depth: u32) -> Result<Self, String> {
        use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
        if depth > 64 {
            return Err("payload Triple 嵌套深度超限（>64）".into());
        }
        let take = |pos: &mut usize, n: usize, what: &str| -> Result<&[u8], String> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| format!("payload {what} 长度溢出"))?;
            if end > buf.len() {
                return Err(format!("payload {what} 截断（需 {n} 字节）"));
            }
            let s = &buf[*pos..end];
            *pos = end;
            Ok(s)
        };
        let u32le = |pos: &mut usize, what: &str| -> Result<u32, String> {
            let b = take(pos, 4, what)?;
            Ok(u32::from_le_bytes(b.try_into().unwrap()))
        };
        let get_str = |pos: &mut usize, what: &str| -> Result<String, String> {
            let n = u32le(pos, what)? as usize;
            let b = take(pos, n, what)?;
            std::str::from_utf8(b)
                .map(|s| s.to_string())
                .map_err(|_| format!("payload {what} 非 UTF-8"))
        };
        let tag = take(pos, 1, "tag")?[0];
        match tag {
            0 => Ok(Term::NamedNode(NamedNode(get_str(pos, "iri")?))),
            1 => Ok(Term::BlankNode(get_str(pos, "bnode")?)),
            2 => {
                let lexical = get_str(pos, "literal lexical")?;
                let datatype = match take(pos, 1, "datatype 标记")?[0] {
                    0 => None,
                    1 => Some(NamedNode(get_str(pos, "datatype iri")?)),
                    _ => return Err("payload datatype 标记非法".into()),
                };
                let lang = match take(pos, 1, "lang 标记")?[0] {
                    0 => None,
                    1 => Some(get_str(pos, "lang")?),
                    _ => return Err("payload lang 标记非法".into()),
                };
                let dir = match take(pos, 1, "dir 标记")?[0] {
                    0 => None,
                    1 => Some(BaseDir::Ltr),
                    2 => Some(BaseDir::Rtl),
                    _ => return Err("payload dir 标记非法".into()),
                };
                Ok(Term::Literal(Literal {
                    lexical,
                    datatype,
                    lang,
                    dir,
                }))
            }
            3 => {
                let s = Term::hnsw_decode(buf, pos, depth + 1)?;
                let p = get_str(pos, "triple 谓语")?;
                let o = Term::hnsw_decode(buf, pos, depth + 1)?;
                Ok(Term::Triple(std::sync::Arc::new(
                    rena_rdf::triple_term::TripleTerm {
                        s: Box::new(s),
                        p: NamedNode(p),
                        o: Box::new(o),
                    },
                )))
            }
            _ => Err(format!("payload tag 非法：{tag}")),
        }
    }
}

/// 批 AK（ADR-AK2）：usize 编解码（测试面便利 impl）
impl HnswPayloadCodec for usize {
    fn hnsw_encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(*self as u64).to_le_bytes());
    }
    fn hnsw_decode(buf: &[u8], pos: &mut usize, _depth: u32) -> Result<Self, String> {
        if *pos + 8 > buf.len() {
            return Err("payload usize 截断".into());
        }
        let b: [u8; 8] = buf[*pos..*pos + 8].try_into().unwrap();
        *pos += 8;
        Ok(u64::from_le_bytes(b) as usize)
    }
}

/// 二进制格式（v1，全 little-endian；**确定性**：同索引导出字节序逐字节确定）：
/// ```text
/// magic "RHNSW"（5B） | version u32 | generation u64
/// | m u32 | ef_construction u32 | ef_search u32 | keep_pruned u8（0/1）
/// | seed u64 | rng_state u64
/// | dim u32 | 点数 len u64 | entry u64（u64::MAX = 无） | max_level u64
/// 逐点（id 升序）：
///   dim × f64（LE，位级往返） | deleted u8（0/1）
///   | 层数 u32 | 逐层 [度 u32 + 度 × id u32]
///   | payload_len u32 + payload 字节（HnswPayloadCodec）
/// 尾部：FNV-1a 64 校验和 u64（覆盖其前全部字节）
/// ```
impl<T: HnswPayloadCodec> HnswIndex<T> {
    /// 导出为 sidecar 字节流（含 rng 终态与 generation——roundtrip 后续插
    /// 入序列与从未导出等价，STO-100 PartialEq 逐字等价锚）
    pub fn export_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(HNSW_FILE_MAGIC);
        out.extend_from_slice(&HNSW_FILE_VERSION.to_le_bytes());
        // v2：字段 IRI（u32 长度前缀 + UTF-8）
        let fb = self.field.as_bytes();
        out.extend_from_slice(&(fb.len() as u32).to_le_bytes());
        out.extend_from_slice(fb);
        out.extend_from_slice(&self.generation.to_le_bytes());
        let p = self.params;
        out.extend_from_slice(&(p.m as u32).to_le_bytes());
        out.extend_from_slice(&(p.ef_construction as u32).to_le_bytes());
        out.extend_from_slice(&(p.ef_search as u32).to_le_bytes());
        out.push(p.keep_pruned as u8);
        out.extend_from_slice(&p.seed.to_le_bytes());
        out.extend_from_slice(&self.rng.state.to_le_bytes());
        let dim = self.dim() as u32;
        out.extend_from_slice(&dim.to_le_bytes());
        let n = self.vectors.len();
        out.extend_from_slice(&(n as u64).to_le_bytes());
        out.extend_from_slice(
            &match self.entry {
                Some(e) => e as u64,
                None => HNSW_NO_ENTRY,
            }
            .to_le_bytes(),
        );
        out.extend_from_slice(&(self.max_level as u64).to_le_bytes());
        for id in 0..n {
            for f in &self.vectors[id] {
                out.extend_from_slice(&f.to_le_bytes());
            }
            out.push(self.deleted[id] as u8);
            out.extend_from_slice(&(self.links[id].len() as u32).to_le_bytes());
            for layer in &self.links[id] {
                out.extend_from_slice(&(layer.len() as u32).to_le_bytes());
                for &nb in layer {
                    out.extend_from_slice(&(nb as u32).to_le_bytes());
                }
            }
            let mut pbuf = Vec::new();
            self.payloads[id].hnsw_encode(&mut pbuf);
            out.extend_from_slice(&(pbuf.len() as u32).to_le_bytes());
            out.extend_from_slice(&pbuf);
        }
        let h = fnv1a64(&out);
        out.extend_from_slice(&h.to_le_bytes());
        out
    }

    /// 自 sidecar 字节流导入——**fail-closed**：坏魔数/坏版本/截断/校验和
    /// 不匹配/结构不一致（id 越界、层数超 max_level+1、deleted 标记非法、
    /// 尾部残余字节）→ Err；参数按构造契约下限钳制（与 new 同款）
    pub fn import_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut pos = 0usize;
        let magic = take_n(bytes, &mut pos, 5, "魔数")?;
        if magic != HNSW_FILE_MAGIC {
            return Err(format!(
                "HNSW sidecar 魔数不匹配：{:?}（期望 {:?}）",
                magic, HNSW_FILE_MAGIC
            ));
        }
        let rd_u32 = |pos: &mut usize, what: &str| -> Result<u32, String> {
            let b = take_n(bytes, pos, 4, what)?;
            Ok(u32::from_le_bytes(b.try_into().unwrap()))
        };
        let rd_u64 = |pos: &mut usize, what: &str| -> Result<u64, String> {
            let b = take_n(bytes, pos, 8, what)?;
            Ok(u64::from_le_bytes(b.try_into().unwrap()))
        };
        let version = rd_u32(&mut pos, "版本")?;
        if version != HNSW_FILE_VERSION {
            // v1 文件：拒开（批 CE Wave 2b——头部布局变更，重建走调用方
            // 世代机制；不静默按新布局误读）
            return Err(format!(
                "HNSW sidecar 版本不支持：{version}（期望 {HNSW_FILE_VERSION}）"
            ));
        }
        // v2：字段 IRI（u32 长度前缀 + UTF-8）
        let flen = rd_u32(&mut pos, "字段长度")? as usize;
        let fbytes = take_n(bytes, &mut pos, flen, "字段 IRI")?;
        let field = String::from_utf8(fbytes.to_vec())
            .map_err(|_| "HNSW sidecar 字段 IRI 非 UTF-8".to_string())?;
        let generation = rd_u64(&mut pos, "世代")?;
        let m = rd_u32(&mut pos, "m")? as usize;
        let ef_construction = rd_u32(&mut pos, "ef_construction")? as usize;
        let ef_search = rd_u32(&mut pos, "ef_search")? as usize;
        let keep_pruned = take_n(bytes, &mut pos, 1, "keep_pruned 标记")?[0];
        if keep_pruned > 1 {
            return Err(format!("HNSW sidecar keep_pruned 标记非法：{keep_pruned}"));
        }
        let seed = rd_u64(&mut pos, "seed")?;
        let rng_state = rd_u64(&mut pos, "rng_state")?;
        let dim = rd_u32(&mut pos, "维度")? as usize;
        let n = rd_u64(&mut pos, "点数")? as usize;
        if n > u32::MAX as usize {
            return Err(format!("HNSW sidecar 点数超 u32 编码域：{n}"));
        }
        let entry_raw = rd_u64(&mut pos, "入口")?;
        let max_level = rd_u64(&mut pos, "max_level")? as usize;
        let entry = if entry_raw == HNSW_NO_ENTRY {
            None
        } else {
            let e = entry_raw as usize;
            if e >= n {
                return Err(format!("HNSW sidecar 入口 id 越界：{e} ≥ 点数 {n}"));
            }
            Some(e)
        };
        // 空索引：入口必须缺席哨兵；max_level 须为 0（结构性一致）
        if n == 0 {
            if entry.is_some() {
                return Err("HNSW sidecar 空索引却携带入口点".into());
            }
            if max_level != 0 {
                return Err("HNSW sidecar 空索引却 max_level ≠ 0".into());
            }
        }
        let mut vectors = Vec::with_capacity(n);
        let mut payloads = Vec::with_capacity(n);
        let mut links = Vec::with_capacity(n);
        let mut deleted = Vec::with_capacity(n);
        for id in 0..n {
            let mut v = Vec::with_capacity(dim);
            for _ in 0..dim {
                let b = take_n(bytes, &mut pos, 8, "向量分量")?;
                v.push(f64::from_le_bytes(b.try_into().unwrap()));
            }
            let dflag = take_n(bytes, &mut pos, 1, "墓碑标记")?[0];
            if dflag > 1 {
                return Err(format!("HNSW sidecar 墓碑标记非法：{dflag}"));
            }
            let levels = rd_u32(&mut pos, "层数")? as usize;
            if levels == 0 {
                return Err(format!("HNSW sidecar 点 {id} 层数为 0（合法层高 ≥ 1）"));
            }
            if levels > max_level + 1 {
                return Err(format!(
                    "HNSW sidecar 点 {id} 层数 {levels} 超 max_level+1（{}）",
                    max_level + 1
                ));
            }
            let mut point_links = Vec::with_capacity(levels);
            for _ in 0..levels {
                let deg = rd_u32(&mut pos, "邻接度")? as usize;
                let mut layer = Vec::with_capacity(deg);
                for _ in 0..deg {
                    let nb = rd_u32(&mut pos, "邻居 id")? as usize;
                    if nb >= n {
                        return Err(format!(
                            "HNSW sidecar 点 {id} 邻居 id 越界：{nb} ≥ 点数 {n}"
                        ));
                    }
                    layer.push(nb);
                }
                point_links.push(layer);
            }
            let plen = rd_u32(&mut pos, "payload 长度")? as usize;
            let pend = pos
                .checked_add(plen)
                .ok_or_else(|| "payload 长度溢出".to_string())?;
            if pend > bytes.len() {
                return Err(format!("payload 截断（需 {plen} 字节）"));
            }
            let payload = T::hnsw_decode(bytes, &mut pos, 0)
                .map_err(|e| format!("点 {id} payload 解码失败：{e}"))?;
            if pos != pend {
                return Err(format!(
                    "点 {id} payload 消耗字节与长度前缀不符（{pos} ≠ {pend}）"
                ));
            }
            vectors.push(v);
            deleted.push(dflag == 1);
            links.push(point_links);
            payloads.push(payload);
        }
        // 入口点层数须达顶层（结构性一致——插入路径恒满足）
        if let Some(e) = entry {
            if links[e].len() != max_level + 1 {
                return Err(format!(
                    "HNSW sidecar 入口点层数 {} ≠ max_level+1（{}）",
                    links[e].len(),
                    max_level + 1
                ));
            }
        }
        // 校验和：其后恰余 8 字节且匹配
        let body_end = bytes.len() - 8;
        if pos != body_end {
            return Err(format!(
                "HNSW sidecar 结构区长度不符（解析至 {pos}，校验和应在 {body_end}）"
            ));
        }
        let stored = u64::from_le_bytes(bytes[body_end..].try_into().unwrap());
        let actual = fnv1a64(&bytes[..body_end]);
        if stored != actual {
            return Err("HNSW sidecar 校验和不匹配（位腐/torn 写）".into());
        }
        Ok(Self {
            // 与 new() 同款下限钳制契约
            params: HnswParams {
                m: m.max(2),
                ef_construction: ef_construction.max(1),
                ef_search: ef_search.max(1),
                seed,
                keep_pruned: keep_pruned == 1,
            },
            vectors,
            payloads,
            links,
            deleted,
            entry,
            max_level,
            rng: SplitMix64 { state: rng_state },
            generation,
            field,
            csr0: Csr0Cache::default(),
        })
    }
}

/// 批 AK（ADR-AK2）：import 读取 helper（无闭包借用冲突的定长切片推进）
fn take_n<'a>(bytes: &'a [u8], pos: &mut usize, n: usize, what: &str) -> Result<&'a [u8], String> {
    let end = pos
        .checked_add(n)
        .ok_or_else(|| format!("{what} 长度溢出"))?;
    if end > bytes.len() {
        return Err(format!(
            "{what} 截断（需 {n} 字节，余 {}）",
            bytes.len() - *pos
        ));
    }
    let s = &bytes[*pos..end];
    *pos = end;
    Ok(s)
}
