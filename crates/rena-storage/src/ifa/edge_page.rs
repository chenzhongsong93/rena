//! Edge Page：超点单边查询补丁（深查02§4.2.4，Galaxybase 式）。
//! 度数 >50 的节点邻接从 IFA 链表迁移到 Edge Page（阈值切换在 T4；本模块是独立数据结构）：
//! - Edge 记录 34B 按 EdgeKey(subject, direction, predicateIdx, object, edgeIdx) 排序连续写页
//! - VertexOffset 表：每个 (subject, direction, predicateIdx) 边组一条 28B 条目，
//!   内存有序 Vec 二分定位组 → 只读目标页 + overflow 链，单边点查 O(log 组数 + 组内页数)，不全扫
//! - 4KB 页 = 120 条边/页；单组跨页即 overflow（v1 连续页布局：组内记录全局序号连续，
//!   下一页即链的下一节；overflow_next 字段为 v2 非连续 overflow 页的显式链指针预留）
//!
//! v1 简化（已登记 Self-Review）：insert_edge 进内存 pending，flush 整体排序重写全部页 +
//! 重建 VertexOffset 表（与 index/mod.rs 页序列化的整体重写范式一致）；重开加载 / 增量插入
//! 留 T6 装配——T4 迁移路径总是"收集全量边 → insert → flush"的整体重建。
//! 内存双份成本：pending 是全量边集的内存权威副本（flush 不清空），即全量边在内存
//! pending 与磁盘页双份常驻——整体重写范式依赖全量在内存，v2 增量化后此成本消除。
//!
//! 崩溃责任归属：v1 的 flush 是 truncate-first 直写正式路径，中间崩溃会留下 edges/vo 不同步的半态。
//! 批 A T5 起页序列化只写 checkpoint 的 `.tmp` 影子文件（影子写满+sync 后原子 rename 覆盖正式），
//! 正式文件永远是某一代完整快照。T4/T6 装配时 Edge Page 的 flush 同样只作用于影子文件，
//! 本模块的 create 直写正式路径仅为独立测试用（tests/edge_page.rs），装配路径由 DiskDataset 的影子写接管。

use crate::error::StorageError;
use crate::index::{Direction, EdgeKey, EdgeRec, EDGE_RECORDS_PER_PAGE, EDGE_RECORD_SIZE};
use crate::page::{PageStore, PAGE_HEADER_SIZE, PAGE_SIZE};
use std::path::Path;

/// VertexOffset 条目大小：subject(8)+direction(1)+predicateIdx(4)+offset(4)+count(4)
/// +overflowNext(4) = 25B → 28B 对齐（3B padding）
const VO_ENTRY_SIZE: usize = 28;

/// VertexOffset 条目：定位一个 (subject, direction, predicateIdx) 边组的页范围。
/// 派生 Ord 按字段声明序——vo_table 保持有序，二分定位按 (subject, direction, predicateIdx) 前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct VertexOffsetEntry {
    subject: u64,
    direction: Direction,
    predicate_idx: u32,
    /// 组首条记录的全局记录序号（跨页连续编号；页号 = offset / EDGE_RECORDS_PER_PAGE）
    offset: u32,
    /// 组内记录数
    count: u32,
    /// overflow 链：组跨页时第二页页号（0 = 不跨页）。v1 连续页布局下 scan 按全局序号
    /// 换算页号沿连续页前进，本字段仅供校验/观测；v2 非连续 overflow 页时升格为显式链指针
    overflow_next: u32,
}

impl VertexOffsetEntry {
    fn to_bytes(self) -> [u8; VO_ENTRY_SIZE] {
        let mut out = [0u8; VO_ENTRY_SIZE];
        out[..8].copy_from_slice(&self.subject.to_le_bytes());
        out[8] = self.direction as u8;
        out[9..13].copy_from_slice(&self.predicate_idx.to_le_bytes());
        out[13..17].copy_from_slice(&self.offset.to_le_bytes());
        out[17..21].copy_from_slice(&self.count.to_le_bytes());
        out[21..25].copy_from_slice(&self.overflow_next.to_le_bytes());
        // out[25..28] = padding（0）
        out
    }

    /// 线路字节 → 条目（to_bytes 的对偶；direction 字节非法 → None，调用方走错误分层）
    fn from_bytes(b: &[u8]) -> Option<Self> {
        let direction = match b[8] {
            0 => Direction::Out,
            1 => Direction::In,
            _ => return None,
        };
        Some(Self {
            subject: u64::from_le_bytes(b[..8].try_into().ok()?),
            direction,
            predicate_idx: u32::from_le_bytes(b[9..13].try_into().ok()?),
            offset: u32::from_le_bytes(b[13..17].try_into().ok()?),
            count: u32::from_le_bytes(b[17..21].try_into().ok()?),
            overflow_next: u32::from_le_bytes(b[21..25].try_into().ok()?),
        })
    }
}

/// Edge Page 存储：Edge 记录页文件 + VertexOffset 表页文件 + 内存索引
pub struct EdgePageStore {
    /// Edge 记录页（主区；组跨页即 overflow，v1 连续页布局）
    edges: PageStore,
    /// VertexOffset 表页（落盘格式；查找走内存 vo_table）
    offsets: PageStore,
    /// 内存 VertexOffset 索引（有序，partition_point 二分）
    vo_table: Vec<VertexOffsetEntry>,
    /// v1 全量边集的内存权威副本（flush 不清空，整体重写依赖全量在内存）
    pending: Vec<EdgeRec>,
}

impl EdgePageStore {
    pub(crate) fn open_readonly(
        edges_path: &Path,
        vot_path: &Path,
        expected_edges: u32,
        expected_vot: u32,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            edges: PageStore::open_readonly_optional(edges_path, expected_edges)?,
            offsets: PageStore::open_readonly_optional(vot_path, expected_vot)?,
            vo_table: Vec::new(),
            pending: Vec::new(),
        })
    }
    /// 创建（或打开）Edge Page 存储。path 为 Edge 页文件路径，
    /// VertexOffset 表落同主名 .vot 文件。
    /// 注意：重开已有文件时 vo_table/pending 从空开始。重开加载已被 T6 方案 b 取消：
    /// 装配路径查询不走 Edge Page（内存 out 表统一），vo_table 无需重建；
    /// vo_table 仅为独立路径 EdgePageStore 的查询加速（flush 时重建）。
    pub fn create(path: &Path) -> Result<Self, StorageError> {
        Self::create_with_vot(path, &path.with_extension("vot"))
    }

    /// 显式双路径创建（T6 装配：DiskDataset 文件布局 edge_page.dat + vertex_offset.dat，
    /// 与 create 的同主名 .vot 约定不同，故独立入口）
    pub fn create_with_vot(edges_path: &Path, vot_path: &Path) -> Result<Self, StorageError> {
        Ok(Self {
            edges: PageStore::create_or_open(edges_path)?,
            offsets: PageStore::create_or_open(vot_path)?,
            vo_table: Vec::new(),
            pending: Vec::new(),
        })
    }

    /// 插入一条 Edge（进内存全量副本 pending，flush 时排序落盘 + 重建 VertexOffset 表；
    /// pending 是全量权威副本而非 drain 缓冲——flush 后仍常驻内存）
    pub fn insert_edge(&mut self, key: EdgeKey) -> Result<(), StorageError> {
        self.pending.push(EdgeRec::new(key, 0));
        Ok(())
    }

    /// 删除一条 Edge（从内存全量副本 pending 移除；须再 flush 使磁盘页重建生效）。
    /// pending 是全量权威副本，remove 即改副本。返回 true = 确实删掉（幂等：不存在返回 false）
    pub fn remove_edge(&mut self, key: EdgeKey) -> Result<bool, StorageError> {
        let rec = EdgeRec::new(key, 0);
        let before = self.pending.len();
        self.pending.retain(|r| *r != rec);
        Ok(self.pending.len() != before)
    }

    /// flush：pending 排序去重 → 按 EdgeKey 序连续写 Edge 页 → 重建 VertexOffset 表 → 双文件 sync。
    /// 幂等：同 key 重复 insert 去重后不产生双胞胎记录。
    pub fn flush(&mut self) -> Result<(), StorageError> {
        self.pending.sort();
        self.pending.dedup();
        let (_, _, vo) = Self::write_sorted_pages(&self.pending, &self.edges, &self.offsets)?;
        self.vo_table = vo;
        Ok(())
    }

    /// 装配路径序列化（T6，DiskDataset checkpoint 影子写）：边集排序去重 → 写指定 PageStore。
    /// 与 flush 共用 write_sorted_pages 核心；调用方持 tmp 影子句柄，rename 由调用方完成
    /// （本函数不 touch 自身文件句柄）。返回 (edge 页数, vot 页数)
    pub fn write_pages_to(
        edges: &[EdgeRec],
        edges_ps: &PageStore,
        vot_ps: &PageStore,
    ) -> Result<(u32, u32), StorageError> {
        let mut sorted = edges.to_vec();
        sorted.sort();
        sorted.dedup();
        let (ce, cv, _) = Self::write_sorted_pages(&sorted, edges_ps, vot_ps)?;
        Ok((ce, cv))
    }

    /// 已排序去重边集 → Edge 页 + VertexOffset 页写盘（flush 与装配路径共用的序列化核心）。
    /// 返回 (edge 页数, vot 页数, 重建的 vo_table)
    fn write_sorted_pages(
        sorted: &[EdgeRec],
        edges_ps: &PageStore,
        vot_ps: &PageStore,
    ) -> Result<(u32, u32, Vec<VertexOffsetEntry>), StorageError> {
        edges_ps.truncate_pages(0)?;
        let mut vo_table: Vec<VertexOffsetEntry> = Vec::new();
        let mut body = Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE);
        let mut page_id = 0u64;
        let mut edge_pages = 0u32;
        let mut cur_group: Option<(u64, Direction, u32)> = None;
        for (idx, rec) in sorted.iter().enumerate() {
            let global_idx = idx as u32; // 全局记录序号（跨页连续编号）
            let k = rec.key();
            let g = (k.subject(), k.direction(), k.predicate_idx());
            if cur_group != Some(g) {
                // 开新组：组起点 = 当前全局序号
                cur_group = Some(g);
                vo_table.push(VertexOffsetEntry {
                    subject: g.0,
                    direction: g.1,
                    predicate_idx: g.2,
                    offset: global_idx,
                    count: 0,
                    overflow_next: 0,
                });
            }
            body.extend_from_slice(&rec.to_bytes());
            // 刚开/延续的组必为 vo_table 最后一项
            if let Some(e) = vo_table.last_mut() {
                e.count += 1;
            }
            if body.len() == EDGE_RECORDS_PER_PAGE * EDGE_RECORD_SIZE {
                edges_ps.write_page(page_id, &body)?;
                page_id += 1;
                edge_pages += 1;
                body.clear();
            }
        }
        if !body.is_empty() {
            edges_ps.write_page(page_id, &body)?;
            edge_pages += 1;
        }
        // 收尾：按组的全局序号范围回填 overflow_next（组跨页 → 第二页页号，0 = 不跨页）
        let rpp = EDGE_RECORDS_PER_PAGE as u32;
        for e in &mut vo_table {
            let start_page = e.offset / rpp;
            let end_page = (e.offset + e.count - 1) / rpp; // count ≥ 1，无下溢
            if end_page > start_page {
                e.overflow_next = start_page + 1;
            }
        }
        edges_ps.sync()?;
        let vot_pages = Self::write_vo_pages(&vo_table, vot_ps)?;
        Ok((edge_pages, vot_pages, vo_table))
    }

    /// 装配路径恢复（T6）：vot 页 → 稠密节点 TermId 集（direction=Out 的 subject 主体集）。
    /// 方案 b 下 dense_nodes 标记的唯一持久化载体即 vot——open 时由此回填 IfaSnapshot
    pub fn load_dense_subjects(&self, vot_pages: u32) -> Result<Vec<u64>, StorageError> {
        let mut subjects = std::collections::BTreeSet::new();
        for pid in 0..vot_pages as u64 {
            let page = self.offsets.read_page(pid)?;
            for chunk in page[PAGE_HEADER_SIZE..].chunks_exact(VO_ENTRY_SIZE) {
                // 页尾零填充跳过（subject=0 非法 TermId，对齐 load_rec48_pages 范式）
                if chunk.iter().all(|&b| b == 0) {
                    continue;
                }
                let entry = VertexOffsetEntry::from_bytes(chunk).ok_or_else(|| {
                    // vot 是稠密节点标记的唯一持久化载体：条目损坏即"稠密标记与
                    // Edge Page 页状态分歧"，语义上属 IfaMigration 而非通用 Corruption
                    StorageError::IfaMigration("vot 条目 direction 字节非法".into())
                })?;
                if entry.direction == Direction::Out {
                    subjects.insert(entry.subject);
                }
            }
        }
        Ok(subjects.into_iter().collect())
    }

    /// 影子写提交（T6 装配路径 checkpoint）：tmp 影子 rename 覆盖正式文件 + 重开句柄
    /// （崩溃窗口论证同 disk.rs checkpoint 注释：正式文件永远是某一代完整快照）
    pub fn replace_with_shadow(
        &self,
        tmp_edges: &Path,
        tmp_vot: &Path,
        official_edges: &Path,
        official_vot: &Path,
    ) -> Result<(), StorageError> {
        self.edges.replace_with(tmp_edges, official_edges)?;
        self.offsets.replace_with(tmp_vot, official_vot)?;
        Ok(())
    }

    /// Edge 页文件当前页数（装配路径 open 的"按文件实际页数"核对用）
    pub fn edge_page_count(&self) -> Result<u32, StorageError> {
        Ok(self.edges.page_count()? as u32)
    }

    /// vot 页文件当前页数（同上）
    pub fn vot_page_count(&self) -> Result<u32, StorageError> {
        Ok(self.offsets.page_count()? as u32)
    }

    /// 扫描 (subject, direction[, predicate]) 范围的边；predicate = None 时跨谓语全扫该节点的边
    pub fn scan_edges(
        &self,
        subject: u64,
        direction: Direction,
        predicate: Option<u32>,
    ) -> Result<Vec<EdgeRec>, StorageError> {
        Ok(self.scan_edges_counted(subject, direction, predicate)?.0)
    }

    /// 带访问页计数的扫描（STO-030 单边点查不退化断言用）：
    /// VertexOffset 二分定位组范围 → 只读目标页 + overflow 链，不全扫。
    /// 返回 (边列表, 实际读取页数)。
    pub fn scan_edges_counted(
        &self,
        subject: u64,
        direction: Direction,
        predicate: Option<u32>,
    ) -> Result<(Vec<EdgeRec>, usize), StorageError> {
        // 二分定位 (subject, direction, predicate) 前缀范围：
        // 尾字段 lo 补 0 / hi 补 MAX（与 range_rec48 哨兵约定一致）
        let lo = VertexOffsetEntry {
            subject,
            direction,
            predicate_idx: predicate.unwrap_or(0),
            offset: 0,
            count: 0,
            overflow_next: 0,
        };
        let hi = VertexOffsetEntry {
            subject,
            direction,
            predicate_idx: predicate.unwrap_or(u32::MAX),
            offset: u32::MAX,
            count: u32::MAX,
            overflow_next: u32::MAX,
        };
        let start = self.vo_table.partition_point(|e| *e < lo);
        let end = self.vo_table.partition_point(|e| *e <= hi);

        let mut out = Vec::new();
        let mut pages_visited = 0usize;
        let rpp = EDGE_RECORDS_PER_PAGE as u32;
        for entry in &self.vo_table[start..end] {
            let mut page_id = (entry.offset / rpp) as u64;
            let mut rec_off = (entry.offset % rpp) as usize;
            let mut remaining = entry.count as usize;
            while remaining > 0 {
                let page = self.edges.read_page(page_id)?;
                pages_visited += 1;
                let chunk = &page[PAGE_HEADER_SIZE..];
                let take = remaining.min(EDGE_RECORDS_PER_PAGE - rec_off);
                for i in 0..take {
                    let off = (rec_off + i) * EDGE_RECORD_SIZE;
                    out.push(EdgeRec::from_bytes(&chunk[off..off + EDGE_RECORD_SIZE]));
                }
                remaining -= take;
                rec_off = 0;
                page_id += 1; // overflow 链前进：v1 连续页布局，下一页即链的下一节
            }
        }
        Ok((out, pages_visited))
    }

    /// VertexOffset 表落盘（整体重写，与 write_rec48_pages 同构；
    /// 先判容量再追加，防 body 超页体）。返回页数
    fn write_vo_pages(vo_table: &[VertexOffsetEntry], ps: &PageStore) -> Result<u32, StorageError> {
        ps.truncate_pages(0)?;
        let mut body = Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE);
        let mut page_id = 0u64;
        let mut pages = 0u32;
        for entry in vo_table {
            if body.len() + VO_ENTRY_SIZE > PAGE_SIZE - PAGE_HEADER_SIZE {
                ps.write_page(page_id, &body)?;
                page_id += 1;
                pages += 1;
                body.clear();
            }
            body.extend_from_slice(&entry.to_bytes());
        }
        if !body.is_empty() {
            ps.write_page(page_id, &body)?;
            pages += 1;
        }
        ps.sync()?;
        Ok(pages)
    }

    /// `#192` 流式校验 `edge_page` 与 `vertex_offset`（4 KiB 栈缓冲逐页校验 CRC、条目方向及偏移界，算得 `vot_digest`）
    pub(crate) fn validate_edge_and_vot_stores_streaming(
        &self,
        expected_edge_pages: u32,
        expected_vot_pages: u32,
    ) -> Result<u64, StorageError> {
        let mut buf = [0u8; PAGE_SIZE];
        let max_edge_recs =
            u64::from(expected_edge_pages).saturating_mul(EDGE_RECORDS_PER_PAGE as u64);
        for pid in 0..u64::from(expected_edge_pages) {
            self.edges.read_page_into(pid, &mut buf)?;
        }
        let mut crc_hasher = crc32fast::Hasher::new();
        let mut fnv: u64 = 0xcbf2_9ce4_8422_2325;
        for pid in 0..u64::from(expected_vot_pages) {
            self.offsets.read_page_into(pid, &mut buf)?;
            crc_hasher.update(&buf);
            for c in buf.chunks_exact(8) {
                fnv ^= u64::from_le_bytes(c.try_into().unwrap());
                fnv = fnv.wrapping_mul(0x0100_0000_01b3);
            }
            for chunk in buf[PAGE_HEADER_SIZE..].chunks_exact(VO_ENTRY_SIZE) {
                if chunk.iter().all(|&b| b == 0) {
                    continue;
                }
                let e = VertexOffsetEntry::from_bytes(chunk).ok_or_else(|| {
                    StorageError::IfaMigration("vot 条目 direction 字节非法".into())
                })?;
                if e.subject == 0
                    || e.count == 0
                    || u64::from(e.offset).saturating_add(u64::from(e.count)) > max_edge_recs
                {
                    return Err(StorageError::IfaMigration(
                        "vot 条目偏移越界或计数为 0".into(),
                    ));
                }
            }
        }
        let fnv_fold32 = ((fnv >> 32) ^ fnv) as u32;
        Ok((u64::from(fnv_fold32) << 32) | u64::from(crc_hasher.finalize()))
    }

    /// `#192` 4 KiB 零额外堆分配流式迭代 `vertex_offset` 去重 `Direction::Out` 稠密主体
    pub(crate) fn vot_subject_iter(ps: &PageStore, vot_pages: u32) -> VotSubjectIter<'_> {
        VotSubjectIter {
            ps,
            pid: 0,
            end_pid: u64::from(vot_pages),
            buf: [0u8; PAGE_SIZE],
            slot: VOT_ENTRIES_PER_PAGE,
            last_s: None,
            done: false,
        }
    }

    /// `#192` 4 KiB 流式扫描 `vertex_offset` 去重输出 `Direction::Out` 稠密主体
    pub(crate) fn stream_dense_subjects_from_vot(
        ps: &PageStore,
        vot_pages: u32,
        mut on_subject: impl FnMut(u64) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        for res in Self::vot_subject_iter(ps, vot_pages) {
            on_subject(res?)?;
        }
        Ok(())
    }

    pub(crate) fn offsets_store(&self) -> &PageStore {
        &self.offsets
    }

    /// `#192` 零 `Vec<EdgeRec>` / 零 `vo_table` 堆流式写出 `edge_page` 与 `vertex_offset` 并返回 `(edge_pages, vot_pages, vot_digest)`
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn write_streaming_pages_to(
        edges_ps: &PageStore,
        vot_ps: &PageStore,
        mut next_edge: impl FnMut() -> Result<Option<(u64, u32, u64)>, StorageError>,
    ) -> Result<(u32, u32, u64), StorageError> {
        edges_ps.truncate_pages(0)?;
        vot_ps.truncate_pages(0)?;
        let (mut edge_body, mut vot_body) = (
            Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE),
            Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE),
        );
        let (mut edge_pid, mut edge_pages, mut vot_pid, mut vot_pages) = (0u64, 0u32, 0u64, 0u32);
        let mut global_idx = 0u32;
        let mut cur_group: Option<(u64, u32, u32, u32)> = None;
        let mut prev_spo: Option<(u64, u32, u64)> = None;
        let rpp = EDGE_RECORDS_PER_PAGE as u32;
        let flush_vo_entry = |entry: VertexOffsetEntry,
                              vb: &mut Vec<u8>,
                              vpid: &mut u64,
                              vpages: &mut u32|
         -> Result<(), StorageError> {
            if vb.len() + VO_ENTRY_SIZE > PAGE_SIZE - PAGE_HEADER_SIZE {
                vot_ps.write_page(*vpid, vb)?;
                *vpid += 1;
                *vpages += 1;
                vb.clear();
            }
            vb.extend_from_slice(&entry.to_bytes());
            Ok(())
        };
        while let Some((s, p, o)) = next_edge()? {
            if prev_spo == Some((s, p, o)) {
                continue;
            }
            prev_spo = Some((s, p, o));
            if let Some((gs, gp, goff, gcnt)) = cur_group {
                if gs != s || gp != p {
                    let start_page = goff / rpp;
                    let end_page = (goff + gcnt - 1) / rpp;
                    let ov = if end_page > start_page {
                        start_page + 1
                    } else {
                        0
                    };
                    flush_vo_entry(
                        VertexOffsetEntry {
                            subject: gs,
                            direction: Direction::Out,
                            predicate_idx: gp,
                            offset: goff,
                            count: gcnt,
                            overflow_next: ov,
                        },
                        &mut vot_body,
                        &mut vot_pid,
                        &mut vot_pages,
                    )?;
                    cur_group = Some((s, p, global_idx, 0));
                }
            } else {
                cur_group = Some((s, p, global_idx, 0));
            }
            if let Some(ref mut grp) = cur_group {
                grp.3 += 1;
            }
            edge_body.extend_from_slice(
                &EdgeRec::new(EdgeKey::new(s, Direction::Out, p, o, 0), 0).to_bytes(),
            );
            global_idx = global_idx.checked_add(1).ok_or_else(|| {
                StorageError::IfaMigration("edge_page record count exceeds u32".into())
            })?;
            if edge_body.len() == EDGE_RECORDS_PER_PAGE * EDGE_RECORD_SIZE {
                edges_ps.write_page(edge_pid, &edge_body)?;
                edge_pid += 1;
                edge_pages += 1;
                edge_body.clear();
            }
        }
        if let Some((gs, gp, goff, gcnt)) = cur_group {
            let start_page = goff / rpp;
            let end_page = (goff + gcnt - 1) / rpp;
            let ov = if end_page > start_page {
                start_page + 1
            } else {
                0
            };
            flush_vo_entry(
                VertexOffsetEntry {
                    subject: gs,
                    direction: Direction::Out,
                    predicate_idx: gp,
                    offset: goff,
                    count: gcnt,
                    overflow_next: ov,
                },
                &mut vot_body,
                &mut vot_pid,
                &mut vot_pages,
            )?;
        }
        if !edge_body.is_empty() {
            edges_ps.write_page(edge_pid, &edge_body)?;
            edge_pages += 1;
        }
        if !vot_body.is_empty() {
            vot_ps.write_page(vot_pid, &vot_body)?;
            vot_pages += 1;
        }
        edges_ps.sync()?;
        vot_ps.sync()?;
        #[cfg(not(target_arch = "wasm32"))]
        let vot_digest = crate::cold::lifecycle::compute_page_store_digest(vot_ps, vot_pages)?;
        #[cfg(target_arch = "wasm32")]
        let vot_digest = 0u64;
        Ok((edge_pages, vot_pages, vot_digest))
    }
}

pub(crate) const VOT_ENTRIES_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / VO_ENTRY_SIZE;

pub(crate) struct VotSubjectIter<'a> {
    ps: &'a PageStore,
    pid: u64,
    end_pid: u64,
    buf: [u8; PAGE_SIZE],
    slot: usize,
    last_s: Option<u64>,
    done: bool,
}

impl Iterator for VotSubjectIter<'_> {
    type Item = Result<u64, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            while self.slot < VOT_ENTRIES_PER_PAGE {
                let off = PAGE_HEADER_SIZE + self.slot * VO_ENTRY_SIZE;
                self.slot += 1;
                let chunk = &self.buf[off..off + VO_ENTRY_SIZE];
                if chunk.iter().all(|&b| b == 0) {
                    continue;
                }
                let Some(e) = VertexOffsetEntry::from_bytes(chunk) else {
                    self.done = true;
                    return Some(Err(StorageError::IfaMigration(
                        "vot 条目 direction 字节非法".into(),
                    )));
                };
                if e.direction == Direction::Out && self.last_s != Some(e.subject) {
                    self.last_s = Some(e.subject);
                    return Some(Ok(e.subject));
                }
            }
            if self.pid >= self.end_pid {
                self.done = true;
                return None;
            }
            if let Err(err) = self.ps.read_page_into(self.pid, &mut self.buf) {
                self.done = true;
                return Some(Err(err));
            }
            self.pid += 1;
            self.slot = 0;
        }
    }
}
