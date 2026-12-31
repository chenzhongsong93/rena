//! SPO/POS/OSP 三视图与冷热分层薄委托（深查02§4.2.1 + `#154`）

use super::{load_rec24_pages, write_rec24_pages_iter, Rec24};
use crate::cold::tiered_triple::{
    FrozenTripleRun, TieredDefaultIdScanCursor, TieredDefaultObjectPredSubjectCursor,
    TieredDefaultPredObjPairCursor, TieredDefaultPredObjectRangeCursor,
    TieredDefaultSubjectPredObjectCursor, TieredTripleCore,
};
use crate::error::StorageError;
use crate::page::PageStore;

pub(crate) type DefaultPredObjectRangeCursor = TieredDefaultPredObjectRangeCursor;
pub(crate) type DefaultSubjectPredObjectCursor = TieredDefaultSubjectPredObjectCursor;
pub(crate) type DefaultObjectPredSubjectCursor = TieredDefaultObjectPredSubjectCursor;
pub(crate) type DefaultPredObjPairCursor = TieredDefaultPredObjPairCursor;
pub(crate) type DefaultIdScanCursor = TieredDefaultIdScanCursor;

/// 物理三索引：同一份三元组按三种键序各存一份（冷段 `0..=4` + 热层 `im::OrdSet` + 热墓碑）
#[derive(Default, Clone)]
pub struct TripleIndex {
    pub(crate) core: TieredTripleCore,
}

impl TripleIndex {
    #[doc(hidden)]
    pub fn install_cold_runs(&mut self, runs: Vec<FrozenTripleRun>) {
        self.core.install_cold_runs(runs);
    }

    #[doc(hidden)]
    pub fn try_insert(&mut self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_insert(s, p, o)
    }

    /// 插入三元组；已存在返回 false（幂等无副作用）。
    pub fn insert(&mut self, s: u64, p: u32, o: u64) -> bool {
        self.core
            .try_insert(s, p, o)
            .expect("sync TripleIndex::insert encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_remove(&mut self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_remove(s, p, o)
    }

    /// 删除三元组；不存在返回 false。
    pub fn remove(&mut self, s: u64, p: u32, o: u64) -> bool {
        self.core
            .try_remove(s, p, o)
            .expect("sync TripleIndex::remove encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_scan(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        self.core.try_scan(s, p, o)
    }

    pub fn scan(&self, s: Option<u64>, p: Option<u32>, o: Option<u64>) -> Vec<(u64, u32, u64)> {
        self.core
            .try_scan(s, p, o)
            .expect("sync TripleIndex::scan encountered corrupted cold segment")
    }

    pub(crate) fn try_scan_iter(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> impl Iterator<Item = Result<(u64, u32, u64), StorageError>> + 'static {
        self.core.open_id_scan_cursor(s, p, o)
    }

    /// Streaming non-materializing variant of [`TripleIndex::scan`].
    pub fn scan_iter<'a>(
        &'a self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Box<dyn Iterator<Item = (u64, u32, u64)> + 'a> {
        Box::new(
            self.core.open_id_scan_cursor(s, p, o).map(|r| {
                r.expect("sync TripleIndex::scan_iter encountered corrupted cold segment")
            }),
        )
    }

    /// 默认图三元组总数（O(1)）
    pub fn len(&self) -> usize {
        self.core.len()
    }

    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    #[cfg_attr(not(feature = "generation-gc-foundation"), allow(dead_code))]
    pub(crate) fn contains(&self, s: u64, p: u32, o: u64) -> bool {
        self.core
            .try_contains(s, p, o)
            .expect("sync TripleIndex::contains encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_contains(&self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_contains(s, p, o)
    }

    #[doc(hidden)]
    pub fn try_count(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError> {
        self.core.try_count(s, p, o)
    }

    pub(crate) fn try_for_each_object_id(
        &self,
        s: u64,
        p: u32,
        f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_object_id(s, p, f)
    }

    pub(crate) fn try_for_each_pred_object_id(
        &self,
        s: u64,
        f: impl FnMut(u32, u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_pred_object_id(s, f)
    }

    pub(crate) fn try_for_each_subject_id(
        &self,
        p: u32,
        o: u64,
        f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_subject_id(p, o, f)
    }

    #[doc(hidden)]
    pub fn try_count_pred_up_to(&self, p: u32, limit: usize) -> Result<usize, StorageError> {
        self.core.try_count_pred_up_to(p, limit)
    }

    #[doc(hidden)]
    pub fn try_count_subject_up_to(&self, s: u64, limit: usize) -> Result<usize, StorageError> {
        self.core.try_count_subject_up_to(s, limit)
    }

    pub(crate) fn try_iter_osp(
        &self,
    ) -> impl Iterator<Item = Result<Rec24, StorageError>> + 'static {
        self.core.try_iter_osp()
    }

    pub(crate) fn try_iter_spo(
        &self,
    ) -> impl Iterator<Item = Result<Rec24, StorageError>> + 'static {
        self.core.try_iter_spo()
    }

    #[doc(hidden)]
    pub fn try_apply_batch(
        &mut self,
        ops: &[(bool, u64, u32, u64)],
        all_unique_new_inserts: bool,
    ) -> Result<(), StorageError> {
        self.core.try_apply_batch(ops, all_unique_new_inserts)
    }

    #[cfg(feature = "generation-gc-foundation")]
    #[doc(hidden)]
    pub fn visit_raw_candidates<E: From<StorageError>>(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        visit: impl FnMut((u64, u32, u64), bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.core.visit_raw_candidates(s, p, o, visit)
    }

    #[cfg(feature = "generation-gc-foundation")]
    #[doc(hidden)]
    pub fn visit_raw_candidates_after<E: From<StorageError>>(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        after: Option<(u64, u32, u64)>,
        visit: impl FnMut((u64, u32, u64), bool) -> Result<std::ops::ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        self.core.visit_raw_candidates_after(s, p, o, after, visit)
    }

    /// POS 视图原始记录（键序 (p_ord, o, s)）
    pub fn pos_view(&self) -> Vec<Rec24> {
        self.core
            .try_pos_view()
            .expect("sync TripleIndex::pos_view encountered corrupted cold segment")
    }

    /// OSP 视图原始记录（键序 (o, s, p_ord)）
    pub fn osp_view(&self) -> Vec<Rec24> {
        self.core
            .try_osp_view()
            .expect("sync TripleIndex::osp_view encountered corrupted cold segment")
    }

    /// SPO 视图页序列化（整体重写），返回页数
    pub fn write_spo_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        write_rec24_pages_iter(self.core.try_iter_spo(), ps)
    }

    /// POS 视图页序列化（整体重写），返回页数
    pub fn write_pos_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        write_rec24_pages_iter(self.core.try_iter_pos(), ps)
    }

    /// OSP 视图页序列化（整体重写），返回页数
    pub fn write_osp_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        write_rec24_pages_iter(self.core.try_iter_osp(), ps)
    }

    /// 从 SPO 页加载并重建三视图
    pub fn load_spo_pages(ps: &PageStore, n: u32) -> Result<Self, StorageError> {
        let spo = load_rec24_pages(ps, n)?;
        let mut ix = Self::default();
        for r in &spo {
            let p = u32::try_from(r.b).map_err(|_| {
                StorageError::Corruption(format!("spo predicate ordinal exceeds u32: {}", r.b))
            })?;
            ix.try_insert(r.a, p, r.c)?;
        }
        Ok(ix)
    }

    #[doc(hidden)]
    pub fn try_has_pred_object_in_range(
        &self,
        p: u32,
        o_lo: u64,
        o_hi: u64,
    ) -> Result<bool, StorageError> {
        self.core.try_has_pred_object_in_range(p, o_lo, o_hi)
    }

    #[doc(hidden)]
    pub fn open_pred_object_range_cursor(
        &self,
        p: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> DefaultPredObjectRangeCursor {
        self.core
            .open_pred_object_range_cursor(p, ranges, descending)
    }

    #[doc(hidden)]
    pub fn open_subject_pred_object_cursor(
        &self,
        s: u64,
        p: u32,
    ) -> DefaultSubjectPredObjectCursor {
        self.core.open_subject_pred_object_cursor(s, p)
    }

    #[doc(hidden)]
    pub fn open_object_pred_subject_cursor(
        &self,
        p: u32,
        o: u64,
    ) -> DefaultObjectPredSubjectCursor {
        self.core.open_object_pred_subject_cursor(p, o)
    }

    #[doc(hidden)]
    pub fn open_subject_pred_object_pair_cursor(&self, s: u64) -> DefaultPredObjPairCursor {
        self.core.open_subject_pred_object_pair_cursor(s)
    }

    #[doc(hidden)]
    pub fn try_group_count_by_pred_object(
        &self,
        p: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        self.core.try_group_count_by_pred_object(p, max_groups)
    }

    #[doc(hidden)]
    pub fn open_id_scan_cursor(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> DefaultIdScanCursor {
        self.core.open_id_scan_cursor(s, p, o)
    }
}
