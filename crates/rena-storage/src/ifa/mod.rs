//! IFA 邻接表：谓语分组双向链（深查02§4.2.4，系统架构§5.2）。
//! 出边表按 (subject, predicate, object) 排序，入边表按 (object, predicate, subject) 排序
//! （入边复用 Rec48 结构，object 占 subject 字段位、原 subject 占 object 字段位）。
//! RecSet=im::OrdSet：Clone O(1) 结构共享，进 Snapshot 后 MVCC 一致性免费（ADR-B1）。
//!
//! T6 装配拆分（ADR-B1：Snapshot 要求 Clone，EdgePageStore 持 PageStore(Mutex<File>) 不可 Clone）：
//! - [`IfaSnapshot`]：out/inn/dense_nodes 全 im::OrdSet，Clone O(1) 结构共享，进 MVCC Snapshot
//! - [`IfaStore`]：Edge Page 落盘侧（EdgePageStore 文件句柄 + checkpoint 序列化 / open 恢复入口），
//!   DiskDataset 持有，不进 Snapshot
//! - [`IfaIndex`]：两者复合（T1-T5 独立测试路径 API 保留；装配路径不再使用本结构）
//!
//! 方案 b（T6 裁决）：稠密节点边**保留在 IfaSnapshot.out（内存）**，dense_nodes 仅
//! "已落盘 Edge Page"标记，Edge Page 是纯落盘格式（checkpoint 影子写从快照稠密子集
//! 整体重建）。查询统一走内存 out 表（含稠密节点），dense_nodes 只是落盘/观测标记。
//! 方案 b 对 T4 四个 Important 的清偿：
//! - Important 2（幂等判定读磁盘而非 pending）：insert_out 幂等走内存 recset_insert，无磁盘面
//! - Important 3（remove_out flush 失败 out/in 镜像分歧）：remove_out 纯内存双表原子，无 flush 面
//! - Important 4（neighbors_out 稠密臂静默吞错）：查询统一内存路径，无 IO 错误面可吞
//! - Important 1（批量 O(N²) 写放大）：装配路径 commit 零 Edge Page IO，
//!   序列化推迟到 checkpoint 统一影子写（比"commit 收尾 flush"更彻底）
//!
//! T4 阈值切换：出度 > EDGE_PAGE_THRESHOLD(50) 的节点标记 dense_nodes（方案 b：只标记，
//! 边不从 out 移除）；只做单向迁移，降度不反向。
//! 入边不切 Edge Page 的裁决：Edge Page 只存出边视角（入边表已用 Rec48 对称承载，
//! 反查 O(1) 结构共享）；入边超点（如 rdf:type hub）的 Edge Page 化留 v2，
//! 只需对称复用 EdgePageStore（direction=In）。

use crate::error::StorageError;
use crate::ifa::dense_cold::ColdDenseSubjects;
use crate::ifa::edge_page::EdgePageStore;
use crate::index::triple::TripleIndex;
use crate::index::{
    load_rec48_pages, range_rec48, recset_insert, recset_remove, write_rec48_pages, EdgeKey,
    EdgeRec, Rec48, RecSet, DEFAULT_GRAPH,
};
use crate::page::PageStore;
use crate::wal::QuadRec;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

pub mod dense_cold;
pub mod edge_page;
pub mod in_merge;
pub mod index;
pub mod rds_format;
pub mod tiered;
pub mod walk;

pub use index::IfaIndex;

/// 边方向的唯一权威定义在 index/mod.rs（EdgeKey 线路格式依赖其判别式值 Out=0/In=1），
/// 此处 re-export 保持 ifa::Direction 路径可用（T1 前置声明收敛，T3 统一）
pub use crate::index::Direction;

/// IFA 切换 Edge Page 的度数阈值（对齐 Neo4j 稠密阈值 50，深查02§4.2.4）：
/// 出度 > 50（第 51 条）触发迁移；只做单向迁移，降度不反向
pub const EDGE_PAGE_THRESHOLD: usize = 50;

/// 装配路径 Edge Page 文件名（与 disk.rs INDEX_FILES 对齐）
pub(crate) const EDGE_PAGE_DAT: &str = "edge_page.dat";
/// 装配路径 VertexOffset 表文件名（同上）
pub(crate) const VERTEX_OFFSET_DAT: &str = "vertex_offset.dat";

/// 已切换到 Edge Page 的节点集合（TermId）
type DenseNodeSet = im::OrdSet<u64>;

/// `#192` IFA 邻接存储后端：`Owned` 保留独立测试双 `RecSet<Rec48>`，
/// `Tiered` 直接复用权威 `default_ix: TripleIndex`（零重复双 `Rec48` 堆拷贝）。
#[derive(Clone)]
enum IfaBacking {
    Owned {
        out: RecSet<Rec48>,
        inn: RecSet<Rec48>,
    },
    Tiered(TripleIndex),
}

impl Default for IfaBacking {
    fn default() -> Self {
        Self::Owned {
            out: RecSet::new(),
            inn: RecSet::new(),
        }
    }
}

/// IFA 邻接快照（进 MVCC Snapshot）：装配路径以 `Tiered(TripleIndex)` +
/// `dense_hot`/`dense_cold`（`RDS v1`）承载，Clone O(1) 结构共享且零重复堆副本；
/// 独立路径 `IfaIndex` 保留 `Owned` 双 `Rec48` 表。
#[derive(Default, Clone)]
pub struct IfaSnapshot {
    backing: IfaBacking,
    dense_hot: DenseNodeSet,
    dense_cold: Option<Arc<ColdDenseSubjects>>,
}

impl IfaSnapshot {
    /// 构造装配路径零重复堆 IFA 快照（直接共享权威 `default_ix` + 冷/热稠密主体集）
    pub fn new_tiered(
        default_ix: TripleIndex,
        dense_hot: im::OrdSet<u64>,
        dense_cold: Option<Arc<ColdDenseSubjects>>,
    ) -> Self {
        Self {
            backing: IfaBacking::Tiered(default_ix),
            dense_hot,
            dense_cold,
        }
    }

    pub(crate) fn sync_tiered_index(&mut self, default_ix: &TripleIndex) {
        if let IfaBacking::Tiered(ref mut ix) = self.backing {
            *ix = default_ix.clone();
        }
    }

    pub(crate) fn replace_dense_baseline(
        &mut self,
        dense_hot: im::OrdSet<u64>,
        dense_cold: Option<Arc<ColdDenseSubjects>>,
    ) {
        self.dense_hot = dense_hot;
        self.dense_cold = dense_cold;
    }

    pub fn is_tiered(&self) -> bool {
        matches!(self.backing, IfaBacking::Tiered(_))
    }
    pub fn hot_rec_len(&self) -> usize {
        match &self.backing {
            IfaBacking::Owned { out, inn } => out.len() + inn.len(),
            IfaBacking::Tiered(_) => 0,
        }
    }
    pub fn dense_hot_len(&self) -> usize {
        self.dense_hot.len()
    }
    pub fn dense_cold_len(&self) -> usize {
        self.dense_cold
            .as_ref()
            .map_or(0, |c| c.subject_count() as usize)
    }
    pub fn dense_cold(&self) -> Option<&Arc<ColdDenseSubjects>> {
        self.dense_cold.as_ref()
    }
    pub(crate) fn dense_hot(&self) -> &DenseNodeSet {
        &self.dense_hot
    }
    pub fn dense_len(&self) -> usize {
        self.dense_hot_len() + self.dense_cold_len()
    }

    /// 插入出边 (s,p,o)，同时维护入边镜像 (o,p,s)；返回 true = 新插入（幂等）。
    /// 含 50/51 阈值切换：出度 > EDGE_PAGE_THRESHOLD（第 51 条）→ 标记 dense_hot。
    pub fn insert_out(&mut self, s: u64, p: u32, o: u64) -> bool {
        match &mut self.backing {
            IfaBacking::Owned { out, inn } => {
                if !recset_insert(out, Rec48::new(s, p, o, None, None, 0)) {
                    return false;
                }
                recset_insert(inn, Rec48::new(o, p, s, None, None, 0));
            }
            IfaBacking::Tiered(ix) => {
                if !ix.insert(s, p, o) {
                    return false;
                }
            }
        }
        if !self.try_is_edge_page(s).unwrap_or(false) && self.out_degree(s) > EDGE_PAGE_THRESHOLD {
            self.dense_hot.insert(s);
        }
        true
    }

    /// 删除出边 (s,p,o) 及入边镜像；返回 true = 确实删掉（重复删除幂等 false）。
    /// 降度不反向：dense_hot/dense_cold 标记保留（单向迁移裁决）
    pub fn remove_out(&mut self, s: u64, p: u32, o: u64) -> bool {
        match &mut self.backing {
            IfaBacking::Owned { out, inn } => {
                if !recset_remove(out, &Rec48::new(s, p, o, None, None, 0)) {
                    return false;
                }
                recset_remove(inn, &Rec48::new(o, p, s, None, None, 0));
                true
            }
            IfaBacking::Tiered(ix) => ix.remove(s, p, o),
        }
    }

    /// 可传错出边邻居查询：subject 必绑，predicate 可选（None = 跨谓语全部出边）
    pub fn try_neighbors_out(&self, s: u64, p: Option<u32>) -> Result<Vec<u64>, StorageError> {
        match &self.backing {
            IfaBacking::Owned { out, .. } => Ok(range_rec48(out, s, p, None)
                .into_iter()
                .map(|r| r.object)
                .collect()),
            IfaBacking::Tiered(ix) => {
                let mut v = Vec::new();
                match p {
                    Some(pred) => ix.try_for_each_object_id(s, pred, |o| v.push(o))?,
                    None => ix.try_for_each_pred_object_id(s, |_, o| v.push(o))?,
                }
                Ok(v)
            }
        }
    }

    /// 出边邻居：subject 必绑，predicate 可选（None = 跨谓语全部出边）。
    pub fn neighbors_out(&self, s: u64, p: Option<u32>) -> Vec<u64> {
        self.try_neighbors_out(s, p)
            .expect("sync IfaSnapshot::neighbors_out encountered corrupted cold segment")
    }

    /// 可传错入边邻居查询（反查谁指向我）：object 必绑，predicate 可选
    pub fn try_neighbors_in(&self, o: u64, p: Option<u32>) -> Result<Vec<u64>, StorageError> {
        match &self.backing {
            IfaBacking::Owned { inn, .. } => Ok(range_rec48(inn, o, p, None)
                .into_iter()
                .map(|r| r.object)
                .collect()),
            IfaBacking::Tiered(ix) => {
                if let Some(pred) = p {
                    let mut v = Vec::new();
                    ix.try_for_each_subject_id(pred, o, |s| v.push(s))?;
                    Ok(v)
                } else {
                    let mut pairs: Vec<(u32, u64)> = Vec::new();
                    for r in ix.try_scan_iter(None, None, Some(o)) {
                        let (s, pred, _) = r?;
                        pairs.push((pred, s));
                    }
                    pairs.sort_unstable();
                    Ok(pairs.into_iter().map(|(_, s)| s).collect())
                }
            }
        }
    }

    /// 入边邻居（反查谁指向我）：object 必绑，predicate 可选
    pub fn neighbors_in(&self, o: u64, p: Option<u32>) -> Vec<u64> {
        self.try_neighbors_in(o, p)
            .expect("sync IfaSnapshot::neighbors_in encountered corrupted cold segment")
    }

    /// 出度（跨谓语全部出边数）
    pub fn out_degree(&self, s: u64) -> usize {
        match &self.backing {
            IfaBacking::Owned { out, .. } => range_rec48(out, s, None, None).len(),
            IfaBacking::Tiered(ix) => ix
                .try_count(Some(s), None, None)
                .expect("sync IfaSnapshot::out_degree encountered corrupted cold segment"),
        }
    }

    /// 入度（跨谓语全部入边数）
    pub fn in_degree(&self, o: u64) -> usize {
        match &self.backing {
            IfaBacking::Owned { inn, .. } => range_rec48(inn, o, None, None).len(),
            IfaBacking::Tiered(ix) => ix
                .try_count(None, None, Some(o))
                .expect("sync IfaSnapshot::in_degree encountered corrupted cold segment"),
        }
    }

    /// 可传错稠密节点判定（`dense_hot` ∪ `dense_cold`）
    pub fn try_is_edge_page(&self, s: u64) -> Result<bool, StorageError> {
        if self.dense_hot.contains(&s) {
            return Ok(true);
        }
        match &self.dense_cold {
            Some(c) => c.try_contains(s),
            None => Ok(false),
        }
    }

    /// 节点是否已切换到 Edge Page
    pub fn is_edge_page(&self, s: u64) -> bool {
        self.try_is_edge_page(s)
            .expect("sync IfaSnapshot::is_edge_page encountered corrupted cold segment")
    }

    /// open 恢复：回填 dense_hot 标记
    pub fn mark_dense(&mut self, s: u64) {
        self.dense_hot.insert(s);
    }

    /// 稠密节点出边 → EdgeRec 序列（独立/fallback 路径；原生装配检查点已改走流式写法）
    pub fn dense_edge_recs(&self) -> Vec<EdgeRec> {
        if let IfaBacking::Tiered(ix) = &self.backing {
            return tiered::build_dense_edge_recs(ix, &self.dense_hot, self.dense_cold.as_ref())
                .expect("dense_edge_recs encountered corrupted cold segment");
        }
        let mut edges = Vec::new();
        for &s in self.dense_hot.iter() {
            for r in self.out_edges(s) {
                edges.push(EdgeRec::new(
                    EdgeKey::new(s, Direction::Out, r.predicate, r.object, 0),
                    0,
                ));
            }
        }
        edges
    }

    /// 节点全部出边记录（Rec48 序列；(predicate, object) 升序）
    pub(crate) fn out_edges(&self, s: u64) -> Vec<Rec48> {
        match &self.backing {
            IfaBacking::Owned { out, .. } => range_rec48(out, s, None, None),
            IfaBacking::Tiered(ix) => {
                let mut edges = Vec::new();
                ix.try_for_each_pred_object_id(s, |p, o| {
                    edges.push(Rec48::new(s, p, o, None, None, 0));
                })
                .expect("sync IfaSnapshot::out_edges encountered corrupted cold segment");
                edges
            }
        }
    }

    /// 出边表 → 页序列化（整体重写）。返回页数
    pub fn write_out_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        match &self.backing {
            IfaBacking::Owned { out, .. } => write_rec48_pages(out, ps),
            IfaBacking::Tiered(ix) => tiered::write_streaming_ifa_out(ix, ps),
        }
    }

    /// 入边表 → 页序列化（整体重写）。返回页数
    pub fn write_in_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        match &self.backing {
            IfaBacking::Owned { inn, .. } => write_rec48_pages(inn, ps),
            IfaBacking::Tiered(ix) => tiered::write_streaming_ifa_in(ix, ps, &std::env::temp_dir()),
        }
    }

    /// 页 → 出边表加载，并由出边重建入边镜像（双表一致性由构造保证）。
    /// 注意：不恢复 dense_nodes——稠密标记由 vot 主体集单独恢复（mark_dense）
    pub fn load_out_pages(ps: &PageStore, n: u32) -> Result<Self, StorageError> {
        let loaded = load_rec48_pages(ps, n)?;
        let mut ix = Self::default();
        if let IfaBacking::Owned { ref mut out, .. } = ix.backing {
            for r in &loaded {
                out.insert(Rec48::new(r.subject, r.predicate, r.object, None, None, 0));
            }
        }
        ix.rebuild_in_from_out();
        Ok(ix)
    }

    /// 页 → 入边表加载（裸记录集，T3 Edge Page 用）
    pub fn load_in_pages(ps: &PageStore, n: u32) -> Result<RecSet<Rec48>, StorageError> {
        load_rec48_pages(ps, n)
    }

    /// 由出边表全量重建入边镜像
    fn rebuild_in_from_out(&mut self) {
        if let IfaBacking::Owned {
            ref out,
            ref mut inn,
        } = self.backing
        {
            inn.clear();
            for r in out {
                inn.insert(Rec48::new(r.object, r.predicate, r.subject, None, None, 0));
            }
        }
    }

    /// 批量插入 apply（对接 WAL InsertBatch 回放 + commit_apply）。
    pub fn apply_insert_batch(&mut self, qs: &[QuadRec]) {
        for &(g, s, p, o) in qs {
            if g == DEFAULT_GRAPH {
                self.insert_out(s, p, o);
            }
        }
    }

    /// 批量删除 apply（对接 WAL RemoveBatch 回放 + commit_apply）
    pub fn apply_remove_batch(&mut self, qs: &[QuadRec]) {
        for &(g, s, p, o) in qs {
            if g == DEFAULT_GRAPH {
                self.remove_out(s, p, o);
            }
        }
    }

    /// 出边总数（O(1)，用于打开时与 `default_ix.len()` 校核防半残 IFA，C3）
    pub fn out_len(&self) -> usize {
        match &self.backing {
            IfaBacking::Owned { out, .. } => out.len(),
            IfaBacking::Tiered(ix) => ix.len(),
        }
    }

    /// `actual == counts` 等校验后：核对 `ifa_out ⊆ spo` 无幽灵边（`V6-B05` / `V7-F01`）
    #[allow(dead_code)]
    pub(crate) fn all_out_in_spo(&self, mut contains: impl FnMut(u64, u32, u64) -> bool) -> bool {
        match &self.backing {
            IfaBacking::Owned { out, .. } => out
                .iter()
                .all(|r| contains(r.subject, r.predicate, r.object)),
            IfaBacking::Tiered(ix) => ix
                .try_iter_spo()
                .all(|r| r.is_ok_and(|x| contains(x.a, x.b as u32, x.c))),
        }
    }

    /// 由权威 SPO 索引全量自愈重建 IFA 出/入边与稠密标记
    pub fn rebuild_from_spo(iter: impl Iterator<Item = crate::index::Rec24>) -> Self {
        let mut ifa = Self::default();
        for rec in iter {
            ifa.insert_out(rec.a, rec.b as u32, rec.c);
        }
        ifa
    }

    /// 是否包含出边 (s, p, o)（存在性判定，对接 DiskTx::visible）
    pub fn contains_out(&self, s: u64, p: u32, o: u64) -> bool {
        match &self.backing {
            IfaBacking::Owned { out, .. } => !range_rec48(out, s, Some(p), Some(o)).is_empty(),
            IfaBacking::Tiered(ix) => ix
                .try_contains(s, p, o)
                .expect("sync IfaSnapshot::contains_out encountered corrupted cold segment"),
        }
    }
}

/// `#192` 共享默认图 + IFA 同步应用入口：全写/重放/rebase 路径共用同一语义，零重复循环
pub(crate) fn apply_default_ix_ops_with_ifa(
    default_ix: &mut TripleIndex,
    ifa: &mut IfaSnapshot,
    enable_ifa: bool,
    ops: &[(bool, u64, u32, u64)],
    all_unique_new_inserts: bool,
) -> Result<(), StorageError> {
    if ops.is_empty() {
        return Ok(());
    }
    default_ix
        .core
        .try_apply_batch(ops, all_unique_new_inserts)?;
    if !enable_ifa {
        return Ok(());
    }
    if ifa.is_tiered() {
        ifa.sync_tiered_index(default_ix);
        let mut checked = HashSet::new();
        for &(is_insert, s, _, _) in ops {
            if !is_insert || ifa.dense_hot.contains(&s) || !checked.insert(s) {
                continue;
            }
            if !ifa.try_is_edge_page(s)?
                && default_ix.try_count_subject_up_to(s, EDGE_PAGE_THRESHOLD + 1)?
                    > EDGE_PAGE_THRESHOLD
            {
                ifa.dense_hot.insert(s);
            }
        }
    } else {
        for &(is_insert, s, p, o) in ops {
            if is_insert {
                ifa.insert_out(s, p, o);
            } else {
                ifa.remove_out(s, p, o);
            }
        }
    }
    Ok(())
}

/// IFA 落盘侧组件（不进 Snapshot）：Edge Page 文件句柄 + checkpoint 序列化 / open 恢复入口。
/// EdgePageStore 持 PageStore(Mutex<File>) 不可 Clone——这是 T6 拆分的根因（ADR-B1）。
///
/// 装配路径（DiskDataset）下本结构 EdgePageStore 的内存态（pending/vo_table）不维护：
/// 方案 b 查询权威是 IfaSnapshot.out，Edge Page 只作落盘格式——checkpoint 从快照
/// 稠密子集整体重建（write_pages_to），open 只读 vot 主体集恢复稠密标记。
pub struct IfaStore {
    pub(super) edge: EdgePageStore,
}

impl IfaStore {
    pub(crate) fn open_dat_readonly(
        dir: &Path,
        expected_edges: u32,
        expected_vot: u32,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            edge: EdgePageStore::open_readonly(
                &dir.join(EDGE_PAGE_DAT),
                &dir.join(VERTEX_OFFSET_DAT),
                expected_edges,
                expected_vot,
            )?,
        })
    }
    /// 装配路径打开（DiskDataset 文件布局：edge_page.dat + vertex_offset.dat）
    pub(crate) fn open_dat(dir: &Path) -> Result<Self, StorageError> {
        Ok(Self {
            edge: EdgePageStore::create_with_vot(
                &dir.join(EDGE_PAGE_DAT),
                &dir.join(VERTEX_OFFSET_DAT),
            )?,
        })
    }

    /// Edge 页文件当前页数（open 的"按文件实际页数"核对用）
    pub(crate) fn edge_page_count(&self) -> Result<u32, StorageError> {
        self.edge.edge_page_count()
    }

    pub(crate) fn validate_streaming(
        &self,
        exp_edge_pages: u32,
        exp_vot_pages: u32,
    ) -> Result<u64, StorageError> {
        self.edge
            .validate_edge_and_vot_stores_streaming(exp_edge_pages, exp_vot_pages)
    }
    pub(crate) fn offsets_store(&self) -> &PageStore {
        self.edge.offsets_store()
    }
    pub(crate) fn vot_page_count(&self) -> Result<u32, StorageError> {
        self.edge.vot_page_count()
    }

    /// checkpoint 第一阶段：先把 `edge_page.dat.tmp` 与 `vertex_offset.dat.tmp` 写满并 sync，
    /// 返回 `(edge_pages, vot_pages, tmp_e, tmp_v)`；必须早于 `76B ckpt.intent` 落盘完成（Major-1）。
    pub(crate) fn prepare_shadow_tmp(
        &self,
        dir: &Path,
        edges: &[EdgeRec],
    ) -> Result<(u32, u32, std::path::PathBuf, std::path::PathBuf), StorageError> {
        let tmp_e = dir.join(format!("{EDGE_PAGE_DAT}.tmp"));
        let tmp_v = dir.join(format!("{VERTEX_OFFSET_DAT}.tmp"));
        let te = PageStore::create_or_open(&tmp_e)?;
        let tv = PageStore::create_or_open(&tmp_v)?;
        // write_pages_to 内部已双文件 sync（write_sorted_pages + write_vo_pages 收尾）
        let (ce, cv) = EdgePageStore::write_pages_to(edges, &te, &tv)?;
        drop(te);
        drop(tv);
        Ok((ce, cv, tmp_e, tmp_v))
    }

    /// checkpoint 第二阶段：在 `ckpt.intent` 已 durable 后原子替换正式文件，早于写新 superblock 槽位。
    pub(crate) fn replace_shadow_pages(
        &self,
        dir: &Path,
        tmp_e: &Path,
        tmp_v: &Path,
    ) -> Result<(), StorageError> {
        self.edge.replace_with_shadow(
            tmp_e,
            tmp_v,
            &dir.join(EDGE_PAGE_DAT),
            &dir.join(VERTEX_OFFSET_DAT),
        )
    }

    /// checkpoint 影子写：稠密边集 → tmp 写满+sync → rename 覆盖正式（两文件同批），
    /// 返回 (edge 页数, vot 页数)。崩溃窗口论证同 disk.rs checkpoint 注释：
    /// rename 全部完成后才写 superblock 新槽，tmp 残留 open 时清理
    #[allow(dead_code)]
    pub(crate) fn shadow_write_pages(
        &self,
        dir: &Path,
        edges: &[EdgeRec],
    ) -> Result<(u32, u32), StorageError> {
        let (ce, cv, tmp_e, tmp_v) = self.prepare_shadow_tmp(dir, edges)?;
        self.replace_shadow_pages(dir, &tmp_e, &tmp_v)?;
        Ok((ce, cv))
    }
}
