#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` `IfaBacking::Tiered` 流式校验、检查点序列化与外部超点归并守卫

use crate::cold::ColdReadMode;
use crate::error::StorageError;
#[cfg(not(target_arch = "wasm32"))]
use crate::ifa::dense_cold::{
    max_rds_seq_in_dir, runtime_rds_paths, try_mount_checkpoint_rds, write_rds_from_sorted_subjects,
};
use crate::ifa::dense_cold::{ColdDenseSubjects, DenseColdCursor};
use crate::ifa::edge_page::EdgePageStore;
#[cfg(not(target_arch = "wasm32"))]
use crate::ifa::in_merge::{merge_ps_runs_bounded, spill_sorted_ps_run, TempRunFilesGuard};
use crate::ifa::{IfaStore, EDGE_PAGE_THRESHOLD};
use crate::index::triple::TripleIndex;
use crate::index::{
    write_rec48_pages_iter, Direction, EdgeKey, EdgeRec, Rec48, IFA_RECORDS_PER_PAGE,
    IFA_RECORD_SIZE,
};
use crate::page::{PageStore, PAGE_HEADER_SIZE, PAGE_SIZE};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const IFA_IN_INMEM_GROUP_CAP: usize = 65_536;
const RUNTIME_RDS_SPILL_THRESHOLD: usize = 16_384;

/// 有序合并 `dense_hot` 与 `dense_cold` 主体游标（严格升序、无重复）
pub(crate) struct SortedDenseCursor {
    hot: std::vec::IntoIter<u64>,
    cold: Option<DenseColdCursor>,
    next_h: Option<u64>,
    next_c: Option<u64>,
}

impl SortedDenseCursor {
    pub(crate) fn new(
        dense_hot: &im::OrdSet<u64>,
        dense_cold: Option<&Arc<ColdDenseSubjects>>,
    ) -> Result<Self, StorageError> {
        let hot_vec: Vec<u64> = dense_hot.iter().copied().collect();
        let mut hot = hot_vec.into_iter();
        let next_h = hot.next();
        let mut cold = dense_cold.map(ColdDenseSubjects::try_iter);
        let next_c = match cold.as_mut() {
            Some(c) => c.next_subject()?,
            None => None,
        };
        Ok(Self {
            hot,
            cold,
            next_h,
            next_c,
        })
    }

    pub(crate) fn next_subject(&mut self) -> Result<Option<u64>, StorageError> {
        match (self.next_h, self.next_c) {
            (None, None) => Ok(None),
            (Some(h), None) => {
                self.next_h = self.hot.next();
                Ok(Some(h))
            }
            (None, Some(c)) => {
                self.next_c = self.cold.as_mut().expect("cold").next_subject()?;
                Ok(Some(c))
            }
            (Some(h), Some(c)) => match h.cmp(&c) {
                Ordering::Less => {
                    self.next_h = self.hot.next();
                    Ok(Some(h))
                }
                Ordering::Greater => {
                    self.next_c = self.cold.as_mut().expect("cold").next_subject()?;
                    Ok(Some(c))
                }
                Ordering::Equal => {
                    self.next_h = self.hot.next();
                    self.next_c = self.cold.as_mut().expect("cold").next_subject()?;
                    Ok(Some(h))
                }
            },
        }
    }
}

/// 消费 `default_ix.try_iter_spo()` 流式写出 `ifa_out.dat`（0 额外 `RecSet` 堆）
pub(crate) fn write_streaming_ifa_out(
    ix: &TripleIndex,
    ps: &PageStore,
) -> Result<u32, StorageError> {
    write_rec48_pages_iter(
        ix.try_iter_spo().map(|r| {
            let r = r?;
            let p = u32::try_from(r.b).map_err(|_| {
                StorageError::Corruption("spo predicate ordinal exceeds u32".into())
            })?;
            Ok(Rec48::new(r.a, p, r.c, None, None, 0))
        }),
        ps,
    )
}

/// 按 `OSP` 连续 `o` 分组并稳定有序（`(o, p, s)`）流式写出 `ifa_in.dat`：
/// 普通入度在内存小缓冲区直接排序写出，超节点（`> 65_536` 边）切有界临时 run 并经 `TempRunFilesGuard` RAII 清理后有界扇入 K 路归并。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn write_streaming_ifa_in(
    ix: &TripleIndex,
    ps: &PageStore,
    scratch_dir: &Path,
) -> Result<u32, StorageError> {
    ps.truncate_pages(0)?;
    let (mut pages, mut body) = (0u32, Vec::with_capacity(PAGE_SIZE - PAGE_HEADER_SIZE));
    let page_bytes = IFA_RECORDS_PER_PAGE * IFA_RECORD_SIZE;
    let mut push_rec = |rec: Rec48| -> Result<(), StorageError> {
        body.extend_from_slice(&rec.to_bytes());
        if body.len() == page_bytes {
            ps.write_page(pages as u64, &body)?;
            pages += 1;
            body.clear();
        }
        Ok(())
    };

    let mut osp = ix.try_iter_osp();
    let mut pending = osp.next().transpose()?;
    while let Some(first) = pending.take() {
        let cur_o = first.a;
        let mut guard = TempRunFilesGuard(Vec::new());
        let mut run_paths: Vec<PathBuf> = Vec::new();
        let mut group_buf: Vec<(u32, u64)> = vec![(
            u32::try_from(first.c)
                .map_err(|_| StorageError::Corruption("osp p exceeds u32".into()))?,
            first.b,
        )];
        while let Some(next_r) = osp.next().transpose()? {
            if next_r.a != cur_o {
                pending = Some(next_r);
                break;
            }
            group_buf.push((
                u32::try_from(next_r.c)
                    .map_err(|_| StorageError::Corruption("osp p exceeds u32".into()))?,
                next_r.b,
            ));
            if group_buf.len() > IFA_IN_INMEM_GROUP_CAP {
                let overflow_pair = group_buf.pop();
                let run_p = spill_sorted_ps_run(scratch_dir, &mut guard, &mut group_buf)?;
                run_paths.push(run_p);
                if let Some(ov) = overflow_pair {
                    group_buf.push(ov);
                }
            }
        }
        if run_paths.is_empty() {
            group_buf.sort_unstable();
            for (p, s) in group_buf {
                push_rec(Rec48::new(cur_o, p, s, None, None, 0))?;
            }
        } else {
            if !group_buf.is_empty() {
                let run_p = spill_sorted_ps_run(scratch_dir, &mut guard, &mut group_buf)?;
                run_paths.push(run_p);
            }
            drop(group_buf);
            merge_ps_runs_bounded(scratch_dir, &mut guard, run_paths, |p, s| {
                push_rec(Rec48::new(cur_o, p, s, None, None, 0))
            })?;
        }
    }
    if !body.is_empty() {
        ps.write_page(pages as u64, &body)?;
        pages += 1;
    }
    Ok(pages)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn write_streaming_ifa_in(
    ix: &TripleIndex,
    ps: &PageStore,
    _scratch_dir: &Path,
) -> Result<u32, StorageError> {
    let mut all: Vec<Rec48> = Vec::new();
    for r in ix.try_iter_osp() {
        let r = r?;
        let p =
            u32::try_from(r.c).map_err(|_| StorageError::Corruption("osp p exceeds u32".into()))?;
        all.push(Rec48::new(r.a, p, r.b, None, None, 0));
    }
    all.sort_unstable();
    write_rec48_pages_iter(all.into_iter().map(Ok), ps)
}

/// `#194` O(1) 流式扫描 `default_ix.try_iter_spo()` 产出出度 `>= 51` 的稠密主语
pub(crate) struct DenseSubjectsFromSpoIter<I> {
    iter: I,
    cur_s: Option<u64>,
    cur_cnt: usize,
    emitted: bool,
}

impl<I> DenseSubjectsFromSpoIter<I> {
    pub(crate) fn new(iter: I) -> Self {
        Self {
            iter,
            cur_s: None,
            cur_cnt: 0,
            emitted: false,
        }
    }
}

impl<I: Iterator<Item = Result<crate::index::Rec24, StorageError>>> Iterator
    for DenseSubjectsFromSpoIter<I>
{
    type Item = Result<u64, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.iter.next()? {
                Err(e) => return Some(Err(e)),
                Ok(rec) => {
                    if self.cur_s == Some(rec.a) {
                        self.cur_cnt += 1;
                        if !self.emitted && self.cur_cnt == EDGE_PAGE_THRESHOLD + 1 {
                            self.emitted = true;
                            return Some(Ok(rec.a));
                        }
                    } else {
                        self.cur_s = Some(rec.a);
                        self.cur_cnt = 1;
                        self.emitted = false;
                    }
                }
            }
        }
    }
}

type RdsPendingPaths = (u64, PathBuf, PathBuf);
pub(crate) type DenseTmpSummary = (u32, u32, PathBuf, PathBuf, Option<RdsPendingPaths>);
pub(crate) type LoadedTieredDense = (
    im::OrdSet<u64>,
    Option<Arc<ColdDenseSubjects>>,
    Option<PathBuf>,
);

/// 检查点流式写 `edge_page.dat.tmp` + `vertex_offset.dat.tmp` + 伴生 `.rds.tmp`（零全量 `Vec`）
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_streaming_dense_and_rds_tmp(
    dir: &Path,
    default_ix: &TripleIndex,
    dense_hot: &im::OrdSet<u64>,
    dense_cold: Option<&Arc<ColdDenseSubjects>>,
    cold_tier_enabled: bool,
    tenant: u32,
    gen: u64,
    rds_seq: u64,
) -> Result<DenseTmpSummary, StorageError> {
    let tmp_e = dir.join(format!("{}.tmp", crate::ifa::EDGE_PAGE_DAT));
    let tmp_v = dir.join(format!("{}.tmp", crate::ifa::VERTEX_OFFSET_DAT));
    let te = PageStore::create_or_open(&tmp_e)?;
    let tv = PageStore::create_or_open(&tmp_v)?;
    let is_empty_dense =
        dense_hot.is_empty() && dense_cold.as_ref().is_none_or(|c| c.subject_count() == 0);
    if is_empty_dense {
        te.truncate_pages(0)?;
        te.sync()?;
        tv.truncate_pages(0)?;
        tv.sync()?;
        return Ok((0, 0, tmp_e, tmp_v, None));
    }
    let mut dc = SortedDenseCursor::new(dense_hot, dense_cold)?;
    let mut target = dc.next_subject()?;
    let mut spo = default_ix.try_iter_spo();
    let (ce, cv, vot_digest) = EdgePageStore::write_streaming_pages_to(&te, &tv, || {
        while let Some(_ts) = target {
            match spo.next().transpose()? {
                None => {
                    target = None;
                    break;
                }
                Some(rec) => {
                    while let Some(cur_t) = target {
                        if cur_t < rec.a {
                            target = dc.next_subject()?;
                        } else {
                            break;
                        }
                    }
                    if target == Some(rec.a) {
                        let p = u32::try_from(rec.b)
                            .map_err(|_| StorageError::Corruption("spo p exceeds u32".into()))?;
                        return Ok(Some((rec.a, p, rec.c)));
                    }
                }
            }
        }
        Ok(None)
    })?;
    drop(te);
    let pending_rds = if cold_tier_enabled && cv > 0 {
        let (tmp_rds, final_rds) = crate::ifa::dense_cold::checkpoint_rds_paths(dir, gen, rds_seq);
        write_rds_from_sorted_subjects(
            &tmp_rds,
            None,
            true,
            true,
            tenant,
            gen,
            cv,
            vot_digest,
            EdgePageStore::vot_subject_iter(&tv, cv),
        )?;
        Some((rds_seq, tmp_rds, final_rds))
    } else {
        None
    };
    drop(tv);
    Ok((ce, cv, tmp_e, tmp_v, pending_rds))
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_streaming_dense_and_rds_tmp(
    dir: &Path,
    default_ix: &TripleIndex,
    dense_hot: &im::OrdSet<u64>,
    dense_cold: Option<&Arc<ColdDenseSubjects>>,
    _cold: bool,
    _tenant: u32,
    _gen: u64,
    _seq: u64,
) -> Result<(u32, u32, PathBuf, PathBuf, Option<(u64, PathBuf, PathBuf)>), StorageError> {
    let edges = build_dense_edge_recs(default_ix, dense_hot, dense_cold)?;
    let (tmp_e, tmp_v) = (
        dir.join("edge_page.dat.tmp"),
        dir.join("vertex_offset.dat.tmp"),
    );
    let (te, tv) = (
        PageStore::create_or_open(&tmp_e)?,
        PageStore::create_or_open(&tmp_v)?,
    );
    let (ce, cv) = EdgePageStore::write_pages_to(&edges, &te, &tv)?;
    Ok((ce, cv, tmp_e, tmp_v, None))
}

/// 构建稠密节点 `EdgeRec`（仅供 `wasm32` / fallback 使用）
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn build_dense_edge_recs(
    default_ix: &TripleIndex,
    dense_hot: &im::OrdSet<u64>,
    dense_cold: Option<&Arc<ColdDenseSubjects>>,
) -> Result<Vec<EdgeRec>, StorageError> {
    let mut edges = Vec::new();
    let mut cur = SortedDenseCursor::new(dense_hot, dense_cold)?;
    while let Some(s) = cur.next_subject()? {
        default_ix.try_for_each_pred_object_id(s, |p, o| {
            edges.push(EdgeRec::new(EdgeKey::new(s, Direction::Out, p, o, 0), 0));
        })?;
    }
    Ok(edges)
}

/// `open_internal` 4 KiB 流式检验 `ifa_out` / `edge_page` / `vertex_offset`、加载或挂载 `.rds`，并在不一致时由 `SPO` 流式重算稠密主体
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_tiered_ifa_streaming(
    dir: &Path,
    tenant: u32,
    gen: u64,
    default_ix: &TripleIndex,
    ifa_out: &PageStore,
    ifa_out_pages: u32,
    ifa_store: &IfaStore,
    exp_edge_pages: u32,
    exp_vot_pages: u32,
    gate_a_mid_rename: bool,
    allow_cold_mount: bool,
    cold_tier_enabled: bool,
    effective_read_only: bool,
    read_mode: ColdReadMode,
    ifa_cache_max_bytes: usize,
) -> Result<LoadedTieredDense, StorageError> {
    let mut buf = [0u8; PAGE_SIZE];
    let mut ifa_edges = 0usize;
    for pid in 0..u64::from(ifa_out_pages) {
        ifa_out.read_page_into(pid, &mut buf)?;
        for chunk in buf[PAGE_HEADER_SIZE..].chunks_exact(IFA_RECORD_SIZE) {
            let rec = Rec48::from_bytes(chunk);
            if rec.subject == 0 && rec.predicate == 0 && rec.object == 0 {
                continue;
            }
            if !gate_a_mid_rename
                && !default_ix.try_contains(rec.subject, rec.predicate, rec.object)?
            {
                return Err(StorageError::Corruption(
                    "ifa_out 包含权威 spo 索引中不存在的幽灵边".into(),
                ));
            }
            ifa_edges += 1;
        }
    }
    let vot_digest = ifa_store.validate_streaming(exp_edge_pages, exp_vot_pages)?;
    #[cfg(target_arch = "wasm32")]
    let _ = (tenant, gen, allow_cold_mount, vot_digest);
    if ifa_edges == default_ix.len() {
        #[cfg(not(target_arch = "wasm32"))]
        if allow_cold_mount && exp_vot_pages > 0 && cold_tier_enabled {
            if let Some(rds) = try_mount_checkpoint_rds(
                dir,
                tenant,
                gen,
                exp_vot_pages,
                vot_digest,
                read_mode,
                ifa_cache_max_bytes,
            ) {
                let p = rds.handle.path.clone();
                return Ok((im::OrdSet::new(), Some(rds), Some(p)));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !effective_read_only
            && cold_tier_enabled
            && (exp_vot_pages as usize).saturating_mul(crate::ifa::edge_page::VOT_ENTRIES_PER_PAGE)
                > RUNTIME_RDS_SPILL_THRESHOLD
        {
            let seq = max_rds_seq_in_dir(dir) + 1;
            let (tmp_p, fin_p) = runtime_rds_paths(dir, seq);
            write_rds_from_sorted_subjects(
                &tmp_p,
                Some(&fin_p),
                false,
                false,
                0,
                0,
                0,
                0,
                EdgePageStore::vot_subject_iter(ifa_store.offsets_store(), exp_vot_pages),
            )?;
            let rds = ColdDenseSubjects::open_file(
                &fin_p,
                read_mode,
                ifa_cache_max_bytes,
                false,
                0,
                seq,
                true,
            )?;
            return Ok((im::OrdSet::new(), Some(Arc::new(rds)), Some(fin_p)));
        }
        let mut subs = BTreeSet::new();
        EdgePageStore::stream_dense_subjects_from_vot(
            ifa_store.offsets_store(),
            exp_vot_pages,
            |s| {
                subs.insert(s);
                Ok(())
            },
        )?;
        return pack_loaded_dense(
            dir,
            subs,
            effective_read_only,
            cold_tier_enabled,
            read_mode,
            ifa_cache_max_bytes,
        );
    }
    tracing::warn!(
        dir = %dir.display(), ifa_edges, default_triples = default_ix.len(),
        "磁盘 IFA 邻接边数与权威 SPO 索引不一致，流式按主语由 default_ix 重算稠密标记"
    );
    let mut subs = BTreeSet::new();
    for s in DenseSubjectsFromSpoIter::new(default_ix.try_iter_spo()) {
        subs.insert(s?);
    }
    pack_loaded_dense(
        dir,
        subs,
        effective_read_only,
        cold_tier_enabled,
        read_mode,
        ifa_cache_max_bytes,
    )
}

fn pack_loaded_dense(
    dir: &Path,
    subs: BTreeSet<u64>,
    effective_read_only: bool,
    cold_tier_enabled: bool,
    read_mode: ColdReadMode,
    ifa_cache_max_bytes: usize,
) -> Result<LoadedTieredDense, StorageError> {
    #[cfg(not(target_arch = "wasm32"))]
    if subs.len() > RUNTIME_RDS_SPILL_THRESHOLD && !effective_read_only && cold_tier_enabled {
        let seq = max_rds_seq_in_dir(dir) + 1;
        let (tmp_p, fin_p) = runtime_rds_paths(dir, seq);
        write_rds_from_sorted_subjects(
            &tmp_p,
            Some(&fin_p),
            false,
            false,
            0,
            0,
            0,
            0,
            subs.into_iter().map(Ok),
        )?;
        let rds = ColdDenseSubjects::open_file(
            &fin_p,
            read_mode,
            ifa_cache_max_bytes,
            false,
            0,
            seq,
            true,
        )?;
        return Ok((im::OrdSet::new(), Some(Arc::new(rds)), Some(fin_p)));
    }
    let _ = (
        dir,
        effective_read_only,
        cold_tier_enabled,
        read_mode,
        ifa_cache_max_bytes,
    );
    let mut set = im::OrdSet::new();
    for s in subs {
        set.insert(s);
    }
    Ok((set, None, None))
}
