//! 物理索引公共层：24B/32B 记录 + RecSet 别名（ADR-A4：T6 单行切换 im-rc）
//!
//! 三索引字段序：SPO(a=s, b=p_ord, c=o) / POS(a=p_ord, b=o, c=s) / OSP(a=o, b=s, c=p_ord)。
//! 页序列化整体重写（先 truncate 再顺序写满页），页尾零填充读取时跳过。
//! 崩溃责任归属（批 A T5 审查修复 C1 后）：truncate-first 只作用于 checkpoint 的
//! `.tmp` 影子文件，正式索引文件只在影子写满+sync 后被原子 rename 覆盖，
//! 因此正式文件永远是某一代完整快照，不存在"truncate 后写一半"的中间态；
//! 影子路径仍由 WAL（增量）+ checkpoint（全量重写后落盘）兜底，与 Node 表同策略。

pub mod graph;
pub mod triple;

use crate::error::StorageError;
use crate::page::{PageStore, PAGE_HEADER_SIZE, PAGE_SIZE};

/// 三元组索引记录大小（3 × u64）
pub const INDEX_RECORD_SIZE: usize = 24;
/// 图索引记录大小（4 × u64）
pub const GRAPH_RECORD_SIZE: usize = 32;
/// IFA 邻接记录大小（48B 对齐，深查02§4.2.4）
pub const IFA_RECORD_SIZE: usize = 48;
/// 每页三元组记录数：(4096-16)/24 = 170
pub const RECORDS_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / INDEX_RECORD_SIZE;
/// 每页图记录数：(4096-16)/32 = 127
pub const GRAPH_RECORDS_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / GRAPH_RECORD_SIZE;
/// 每页 IFA 记录数：(4096-16)/48 = 85
pub const IFA_RECORDS_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / IFA_RECORD_SIZE;

/// 24B 键记录。三索引字段序：SPO(a=s,b=p_ord,c=o) / POS(a=p_ord,b=o,c=s) / OSP(a=o,b=s,c=p_ord)
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rec24 {
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

/// 32B 图键记录。GSPO(g,s,p_ord,o) / GOSP(g,o,s,p_ord)（T4 使用）
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rec32 {
    pub g: u64,
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

/// 命名图哨兵：合法 TermId type_tag ≤ 4，u64::MAX 永不相撞（ADR-A2）
pub const DEFAULT_GRAPH: u64 = u64::MAX;

/// Rec48 in_use 活跃标志（墓碑为 0，v1 恒 REC48_IN_USE）
pub(crate) const REC48_IN_USE: u8 = 1;

/// 48B IFA 邻接记录（谓语分组双向链，深查02§4.2.4）。
/// 出边表按 (subject, predicate, object) 排序；入边表复用同结构，
/// 以 object 占 subject 字段位实现 (object, predicate, subject) 排序。
/// prev/next/next_prop_id 为链表指针占位（T1 仅承载字段，链维护由后续 Task 填充）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rec48 {
    pub subject: u64,
    pub predicate: u32,
    pub object: u64,
    pub prev: u64,
    pub next: u64,
    pub next_prop_id: u64,
    pub in_use: u8,
}

impl Rec48 {
    pub fn new(
        subject: u64,
        predicate: u32,
        object: u64,
        prev: Option<u64>,
        next: Option<u64>,
        next_prop_id: u64,
    ) -> Self {
        Self {
            subject,
            predicate,
            object,
            prev: prev.unwrap_or(0),
            next: next.unwrap_or(0),
            next_prop_id,
            in_use: REC48_IN_USE,
        }
    }

    /// 序列化为 48B：inUse(1)|subject(8)|predicate(4)|object(8)|prev(8)|next(8)|nextPropId(8)，尾 3B 零填充
    pub fn to_bytes(&self) -> [u8; IFA_RECORD_SIZE] {
        let mut out = [0u8; IFA_RECORD_SIZE];
        out[0] = self.in_use;
        out[1..9].copy_from_slice(&self.subject.to_le_bytes());
        out[9..13].copy_from_slice(&self.predicate.to_le_bytes());
        out[13..21].copy_from_slice(&self.object.to_le_bytes());
        out[21..29].copy_from_slice(&self.prev.to_le_bytes());
        out[29..37].copy_from_slice(&self.next.to_le_bytes());
        out[37..45].copy_from_slice(&self.next_prop_id.to_le_bytes());
        out
    }

    /// 从 48B 切片反序列化（长度不足会 panic，调用侧用 chunks_exact 保证）
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            in_use: b[0],
            subject: u64::from_le_bytes(b[1..9].try_into().unwrap()),
            predicate: u32::from_le_bytes(b[9..13].try_into().unwrap()),
            object: u64::from_le_bytes(b[13..21].try_into().unwrap()),
            prev: u64::from_le_bytes(b[21..29].try_into().unwrap()),
            next: u64::from_le_bytes(b[29..37].try_into().unwrap()),
            next_prop_id: u64::from_le_bytes(b[37..45].try_into().unwrap()),
        }
    }
}

impl Rec24 {
    pub fn new(a: u64, b: u64, c: u64) -> Self {
        Self { a, b, c }
    }

    /// 序列化为 24B（三个 u64 小端）
    pub fn to_bytes(&self) -> [u8; 24] {
        let mut out = [0u8; INDEX_RECORD_SIZE];
        out[..8].copy_from_slice(&self.a.to_le_bytes());
        out[8..16].copy_from_slice(&self.b.to_le_bytes());
        out[16..].copy_from_slice(&self.c.to_le_bytes());
        out
    }

    /// 从 24B 切片反序列化（长度不足会 panic，调用侧用 chunks_exact 保证）
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            a: u64::from_le_bytes(b[..8].try_into().unwrap()),
            b: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            c: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        }
    }
}

impl Rec32 {
    pub fn new(g: u64, a: u64, b: u64, c: u64) -> Self {
        Self { g, a, b, c }
    }

    /// 序列化为 32B（g|a|b|c 四个 u64 小端）
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; GRAPH_RECORD_SIZE];
        out[..8].copy_from_slice(&self.g.to_le_bytes());
        out[8..16].copy_from_slice(&self.a.to_le_bytes());
        out[16..24].copy_from_slice(&self.b.to_le_bytes());
        out[24..].copy_from_slice(&self.c.to_le_bytes());
        out
    }

    /// 从 32B 切片反序列化
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            g: u64::from_le_bytes(b[..8].try_into().unwrap()),
            a: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            b: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            c: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        }
    }
}

/// RecSet 别名（ADR-A4 切换面隔离）：T3~T5 = BTreeSet；T6 起 = im::OrdSet
/// （结构共享持久集，clone O(1)——MVCC Snapshot 整体派生 Clone 的成本由此压平。
/// 选 im 而非 im-rc：快照需随 Arc<DiskDataset> 跨线程，im-rc 为 Rc 单线程变体）
pub(crate) type RecSet<T> = im::OrdSet<T>;

/// RecSet 插入 helper；返回 true = 新插入（幂等语义同 BTreeSet::insert）
/// 注意 im 15 语义差异：OrdSet::update 只原位替换已存在键、缺失时不插入
/// （实测验证），此处必须显式 contains + insert
pub(crate) fn recset_insert<T: Ord + Clone>(set: &mut RecSet<T>, v: T) -> bool {
    if set.contains(&v) {
        return false;
    }
    set.insert(v);
    true
}

/// RecSet 删除 helper；返回 true = 确实删掉（幂等语义同 BTreeSet::remove）
pub(crate) fn recset_remove<T: Ord + Clone>(set: &mut RecSet<T>, v: &T) -> bool {
    set.remove(v).is_some()
}

fn write_rec_pages_iter<K>(
    iter: impl Iterator<Item = Result<K, StorageError>>,
    per_page: usize,
    rec_size: usize,
    encode: impl Fn(&K, &mut Vec<u8>),
    ps: &PageStore,
) -> Result<u32, StorageError> {
    ps.truncate_pages(0)?;
    let mut pages = 0u32;
    let mut body = Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE);
    let page_bytes = per_page * rec_size;
    for rec_res in iter {
        let rec = rec_res?;
        encode(&rec, &mut body);
        if body.len() == page_bytes {
            ps.write_page(pages as u64, &body)?;
            pages += 1;
            body.clear();
        }
    }
    if !body.is_empty() {
        ps.write_page(pages as u64, &body)?;
        pages += 1;
    }
    Ok(pages)
}

pub(crate) fn write_rec32_pages_iter(
    iter: impl Iterator<Item = Result<Rec32, StorageError>>,
    ps: &PageStore,
) -> Result<u32, StorageError> {
    write_rec_pages_iter(
        iter,
        GRAPH_RECORDS_PER_PAGE,
        GRAPH_RECORD_SIZE,
        |r, buf| buf.extend_from_slice(&r.to_bytes()),
        ps,
    )
}

pub(crate) fn write_rec24_pages_iter(
    iter: impl Iterator<Item = Result<Rec24, StorageError>>,
    ps: &PageStore,
) -> Result<u32, StorageError> {
    write_rec_pages_iter(
        iter,
        RECORDS_PER_PAGE,
        INDEX_RECORD_SIZE,
        |r, buf| buf.extend_from_slice(&r.to_bytes()),
        ps,
    )
}

pub(crate) fn write_rec48_pages_iter(
    iter: impl Iterator<Item = Result<Rec48, StorageError>>,
    ps: &PageStore,
) -> Result<u32, StorageError> {
    write_rec_pages_iter(
        iter,
        IFA_RECORDS_PER_PAGE,
        IFA_RECORD_SIZE,
        |r, buf| buf.extend_from_slice(&r.to_bytes()),
        ps,
    )
}

/// 页 → 有序图记录集：逐页 chunks_exact(32) 解码，全零记录视为页尾零填充跳过
pub(crate) fn load_rec32_pages(
    ps: &PageStore,
    page_count: u32,
) -> Result<RecSet<Rec32>, StorageError> {
    let mut set = RecSet::new();
    for pid in 0..page_count as u64 {
        let page = ps.read_page(pid)?;
        for chunk in page[PAGE_HEADER_SIZE..].chunks_exact(GRAPH_RECORD_SIZE) {
            let rec = Rec32::from_bytes(chunk);
            if rec
                == (Rec32 {
                    g: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                })
            {
                continue; // 页尾零填充跳过
            }
            set.insert(rec);
        }
    }
    Ok(set)
}

/// 页 → 有序记录集：逐页 chunks_exact(24) 解码，全零记录视为页尾零填充跳过
/// （约定合法记录 a 非零——TermId ordinal 从 1 起分配，T2 已对齐）
pub(crate) fn load_rec24_pages(
    ps: &PageStore,
    page_count: u32,
) -> Result<RecSet<Rec24>, StorageError> {
    let mut set = RecSet::new();
    for pid in 0..page_count as u64 {
        let page = ps.read_page(pid)?;
        for chunk in page[PAGE_HEADER_SIZE..].chunks_exact(INDEX_RECORD_SIZE) {
            let rec = Rec24::from_bytes(chunk);
            if rec == (Rec24 { a: 0, b: 0, c: 0 }) {
                continue; // 页尾零填充跳过
            }
            set.insert(rec);
        }
    }
    Ok(set)
}

/// Rec48 前缀范围扫描：subject 必绑，predicate/object 可选（lo 补 0、hi 补 MAX）。
/// 与 range_rec24 同构——Ord 派生按字段声明序（subject→predicate→object→…），前缀扫描依赖此排序
/// 前置条件：predicate 为 None 时 object 必须也为 None，否则 hi 的 object 上界失效
pub(crate) fn range_rec48(
    set: &RecSet<Rec48>,
    subject: u64,
    predicate: Option<u32>,
    object: Option<u64>,
) -> Vec<Rec48> {
    let lo = Rec48 {
        subject,
        predicate: predicate.unwrap_or(0),
        object: object.unwrap_or(0),
        prev: 0,
        next: 0,
        next_prop_id: 0,
        in_use: 0, // 未绑定尾字段 lo 补 0（墓碑/未来取值不被漏扫）
    };
    let hi = Rec48 {
        subject,
        predicate: predicate.unwrap_or(u32::MAX),
        object: object.unwrap_or(u64::MAX),
        prev: u64::MAX,
        next: u64::MAX,
        next_prop_id: u64::MAX,
        in_use: u8::MAX, // 未绑定尾字段 hi 补 MAX
    };
    set.range(lo..=hi).copied().collect()
}

/// 有序 IFA 记录集 → 页序列化（满 85 条一页，不满一页写尾页）；整体重写：先 truncate 再写。返回页数
/// 崩溃责任归属同 write_rec32_pages：批 A T5 起页序列化只写 checkpoint 的 .tmp 影子文件
pub(crate) fn write_rec48_pages(set: &RecSet<Rec48>, ps: &PageStore) -> Result<u32, StorageError> {
    ps.truncate_pages(0)?;
    let mut pages = 0u32;
    let mut body = Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE);
    for rec in set {
        body.extend_from_slice(&rec.to_bytes());
        if body.len() == IFA_RECORDS_PER_PAGE * IFA_RECORD_SIZE {
            ps.write_page(pages as u64, &body)?;
            pages += 1;
            body.clear();
        }
    }
    if !body.is_empty() {
        ps.write_page(pages as u64, &body)?;
        pages += 1;
    }
    Ok(pages)
}

/// 页 → 有序 IFA 记录集：逐页 chunks_exact(48) 解码，全零记录视为页尾零填充跳过
/// （约定合法记录 subject/object 非零——TermId ordinal 从 1 起分配）
pub(crate) fn load_rec48_pages(
    ps: &PageStore,
    page_count: u32,
) -> Result<RecSet<Rec48>, StorageError> {
    // 整记录全零比较（对齐批 A load_rec24/load_rec32 范式）：
    // 仅字段子集判零会把"subject/object 恰为 0 但链指针非零"的损坏记录误当零填充吞掉
    let zero = Rec48 {
        subject: 0,
        predicate: 0,
        object: 0,
        prev: 0,
        next: 0,
        next_prop_id: 0,
        in_use: 0,
    };
    let mut set = RecSet::new();
    for pid in 0..page_count as u64 {
        let page = ps.read_page(pid)?;
        for chunk in page[PAGE_HEADER_SIZE..].chunks_exact(IFA_RECORD_SIZE) {
            let rec = Rec48::from_bytes(chunk);
            if rec == zero {
                continue; // 页尾零填充跳过
            }
            set.insert(rec);
        }
    }
    Ok(set)
}

/// Edge Page 记录大小（34B = EdgeKey 26B + propPtr 8B，深查02§4.2.4）
pub const EDGE_RECORD_SIZE: usize = 34;
/// EdgeKey 大小：subject(8)+direction(1)+predicateIdx(4)+object(8)+edgeIdx(4) = 25B → 26B（1B padding）
pub const EDGE_KEY_SIZE: usize = 26;
/// 每页 Edge 记录数：(4096-16)/34 = 120（恰好整除，满页无零填充）
pub const EDGE_RECORDS_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / EDGE_RECORD_SIZE;

/// 边方向（线路值 1B：Out=0 / In=1）。IFA 与 Edge Page 共用的唯一权威定义
/// （T1 在 ifa/mod.rs 的前置投机声明于 T3 落地时收敛于此，ifa 侧 re-export）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Direction {
    Out = 0,
    In = 1,
}

/// EdgeKey 26B（Galaxybase 式复合排序键，深查02§4.2.4）。
/// 排序序：(subject, direction, predicateIdx, object, edgeIdx)——
/// VertexOffset 二分定位与 flush 分组写页均依赖此序。
///
/// 实现说明（布局级偏差，已登记 Self-Review）：25B+1B padding 的设计尺寸无法用
/// 自然字段结构体表达（u64 对齐会把 size_of 膨胀到 32B），故以"内存即线路格式"
/// 的字节数组承载；各字段大端存储——字节字典序 == 字段数值序，
/// 派生 Ord 直接给出设计排序序，排序/二分零解码成本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeKey {
    raw: [u8; EDGE_KEY_SIZE],
}

impl EdgeKey {
    pub fn new(
        subject: u64,
        direction: Direction,
        predicate_idx: u32,
        object: u64,
        edge_idx: u32,
    ) -> Self {
        let mut raw = [0u8; EDGE_KEY_SIZE];
        raw[..8].copy_from_slice(&subject.to_be_bytes());
        raw[8] = direction as u8;
        raw[9..13].copy_from_slice(&predicate_idx.to_be_bytes());
        raw[13..21].copy_from_slice(&object.to_be_bytes());
        raw[21..25].copy_from_slice(&edge_idx.to_be_bytes());
        // raw[25] = padding（0）
        Self { raw }
    }

    pub fn subject(&self) -> u64 {
        u64::from_be_bytes(self.raw[..8].try_into().unwrap())
    }

    pub fn direction(&self) -> Direction {
        if self.raw[8] == Direction::In as u8 {
            Direction::In
        } else {
            Direction::Out
        }
    }

    pub fn predicate_idx(&self) -> u32 {
        u32::from_be_bytes(self.raw[9..13].try_into().unwrap())
    }

    pub fn object(&self) -> u64 {
        u64::from_be_bytes(self.raw[13..21].try_into().unwrap())
    }

    pub fn edge_idx(&self) -> u32 {
        u32::from_be_bytes(self.raw[21..25].try_into().unwrap())
    }

    /// 序列化为 26B（内存即线路格式，直接返回）
    pub fn to_bytes(&self) -> [u8; EDGE_KEY_SIZE] {
        self.raw
    }

    /// 从 26B 切片反序列化（长度不足会 panic，调用侧用定长切片保证）
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            raw: b[..EDGE_KEY_SIZE].try_into().unwrap(),
        }
    }
}

/// Edge 记录 34B = EdgeKey(26) + propPtr(8)（深查02§4.2.4）。
/// 与 EdgeKey 同理以字节数组承载：自然布局 size_of 会被对齐膨胀到 40B，
/// 无法达到设计 34B；排序 = EdgeKey 序后接 propPtr 数值序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeRec {
    raw: [u8; EDGE_RECORD_SIZE],
}

impl EdgeRec {
    pub fn new(key: EdgeKey, prop_ptr: u64) -> Self {
        let mut raw = [0u8; EDGE_RECORD_SIZE];
        raw[..EDGE_KEY_SIZE].copy_from_slice(&key.to_bytes());
        raw[EDGE_KEY_SIZE..].copy_from_slice(&prop_ptr.to_be_bytes());
        Self { raw }
    }

    pub fn key(&self) -> EdgeKey {
        EdgeKey::from_bytes(&self.raw[..EDGE_KEY_SIZE])
    }

    pub fn prop_ptr(&self) -> u64 {
        u64::from_be_bytes(self.raw[EDGE_KEY_SIZE..].try_into().unwrap())
    }

    /// 序列化为 34B（内存即线路格式，直接返回）
    pub fn to_bytes(&self) -> [u8; EDGE_RECORD_SIZE] {
        self.raw
    }

    /// 从 34B 切片反序列化（长度不足会 panic，调用侧用 chunks_exact/定长切片保证）
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            raw: b[..EDGE_RECORD_SIZE].try_into().unwrap(),
        }
    }
}
