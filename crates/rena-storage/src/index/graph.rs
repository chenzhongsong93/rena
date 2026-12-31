//! GSPO/GOSP/GPOS graph-first 命名图索引与冷热分层薄委托（系统架构§5.2 + `#154`）

use super::{load_rec32_pages, write_rec32_pages_iter, Rec32};
use crate::cold::tiered_graph::{
    FrozenGraphRun, TieredGraphCore, TieredNamedIdScanCursor, TieredNamedObjectPredSubjectCursor,
    TieredNamedPredObjPairCursor, TieredNamedPredObjectRangeCursor,
    TieredNamedSubjectPredObjectCursor,
};
use crate::error::StorageError;
use crate::page::PageStore;
use std::collections::BTreeMap;

pub(crate) type NamedPredObjectRangeCursor = TieredNamedPredObjectRangeCursor;
pub(crate) type NamedSubjectPredObjectCursor = TieredNamedSubjectPredObjectCursor;
pub(crate) type NamedObjectPredSubjectCursor = TieredNamedObjectPredSubjectCursor;
pub(crate) type NamedPredObjPairCursor = TieredNamedPredObjPairCursor;
pub(crate) type NamedIdScanCursor = TieredNamedIdScanCursor;

/// 命名图三索引：同一份 quad 按 GSPO/GOSP/GPOS 三种键序各存一份（冷段 `0..=4` + 热层 `im::OrdSet` + 热墓碑 + O(log G) 图计数）
#[derive(Default, Clone)]
pub struct GraphIndexes {
    pub(crate) core: TieredGraphCore,
}

impl GraphIndexes {
    #[doc(hidden)]
    pub fn install_cold_runs(
        &mut self,
        runs: Vec<FrozenGraphRun>,
        cold_graph_counts: BTreeMap<u64, usize>,
    ) {
        self.core.install_cold_runs(runs, cold_graph_counts);
    }

    pub fn total_len(&self) -> usize {
        self.core.total_len()
    }

    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    #[doc(hidden)]
    pub fn try_insert(&mut self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_insert(g, s, p, o)
    }

    pub fn insert(&mut self, g: u64, s: u64, p: u32, o: u64) -> bool {
        self.core
            .try_insert(g, s, p, o)
            .expect("sync GraphIndexes::insert encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_remove(&mut self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_remove(g, s, p, o)
    }

    pub fn remove(&mut self, g: u64, s: u64, p: u32, o: u64) -> bool {
        self.core
            .try_remove(g, s, p, o)
            .expect("sync GraphIndexes::remove encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_scan_graph(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        self.core.try_scan_graph(g, s, p, o)
    }

    pub fn scan_graph(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Vec<(u64, u32, u64)> {
        self.core
            .try_scan_graph(g, s, p, o)
            .expect("sync GraphIndexes::scan_graph encountered corrupted cold segment")
    }

    pub(crate) fn try_scan_graph_iter(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> impl Iterator<Item = Result<(u64, u32, u64), StorageError>> + 'static {
        self.core.open_id_scan_cursor(g, s, p, o)
    }

    pub fn scan_graph_iter<'a>(
        &'a self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Box<dyn Iterator<Item = (u64, u32, u64)> + 'a> {
        Box::new(self.core.open_id_scan_cursor(g, s, p, o).map(|r| {
            r.expect("sync GraphIndexes::scan_graph_iter encountered corrupted cold segment")
        }))
    }

    #[doc(hidden)]
    pub fn scan_graph_counted(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> (Vec<(u64, u32, u64)>, usize) {
        self.core
            .try_scan_graph_counted(g, s, p, o)
            .expect("sync GraphIndexes::scan_graph_counted encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_count_graph(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError> {
        self.core.try_count_graph(g, s, p, o)
    }

    pub fn count_graph(&self, g: u64, s: Option<u64>, p: Option<u32>, o: Option<u64>) -> usize {
        self.core
            .try_count_graph(g, s, p, o)
            .expect("sync GraphIndexes::count_graph encountered corrupted cold segment")
    }

    #[doc(hidden)]
    pub fn try_group_count_by_pred_object(
        &self,
        g: u64,
        p: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        self.core.try_group_count_by_pred_object(g, p, max_groups)
    }

    #[doc(hidden)]
    pub fn try_count_pred_up_to(
        &self,
        g: u64,
        p: u32,
        limit: usize,
    ) -> Result<usize, StorageError> {
        self.core.try_count_pred_up_to(g, p, limit)
    }

    #[doc(hidden)]
    pub fn try_contains(&self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        self.core.try_contains(g, s, p, o)
    }

    pub(crate) fn try_for_each_object_id(
        &self,
        g: u64,
        s: u64,
        p: u32,
        f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_object_id(g, s, p, f)
    }

    pub(crate) fn try_for_each_pred_object_id(
        &self,
        g: u64,
        s: u64,
        f: impl FnMut(u32, u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_pred_object_id(g, s, f)
    }

    pub(crate) fn try_for_each_subject_id(
        &self,
        g: u64,
        p: u32,
        o: u64,
        f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        self.core.try_for_each_subject_id(g, p, o, f)
    }

    pub(crate) fn try_iter_gspo(
        &self,
    ) -> impl Iterator<Item = Result<Rec32, StorageError>> + 'static {
        self.core.try_iter_gspo()
    }

    #[doc(hidden)]
    pub fn try_apply_batch(
        &mut self,
        ops: &[(bool, u64, u64, u32, u64)],
        all_unique_new_inserts: bool,
    ) -> Result<(), StorageError> {
        self.core.try_apply_batch(ops, all_unique_new_inserts)
    }

    #[cfg(feature = "generation-gc-foundation")]
    #[doc(hidden)]
    pub fn visit_raw_candidates<E: From<StorageError>>(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        visit: impl FnMut((u64, u32, u64), bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.core.visit_raw_candidates(g, s, p, o, visit)
    }

    #[cfg(feature = "generation-gc-foundation")]
    #[doc(hidden)]
    pub fn visit_raw_candidates_after<E: From<StorageError>>(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        after: Option<(u64, u32, u64)>,
        visit: impl FnMut((u64, u32, u64), bool) -> Result<std::ops::ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        self.core
            .visit_raw_candidates_after(g, s, p, o, after, visit)
    }

    pub fn graph_nonempty(&self, g: u64) -> bool {
        self.core.graph_nonempty(g)
    }

    pub fn gosp_view(&self, g: u64) -> Vec<(u64, u32, u64)> {
        self.core
            .try_gosp_view(g)
            .expect("sync GraphIndexes::gosp_view encountered corrupted cold segment")
    }

    pub fn named_graphs(&self) -> Vec<u64> {
        self.core.named_graphs()
    }

    #[doc(hidden)]
    pub fn scan_all_named_counted(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> (Vec<(u64, u32, u64)>, usize) {
        let all = self.scan_all_named(s, p, o);
        let n = all.len();
        (all, n)
    }

    pub fn scan_all_named(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Vec<(u64, u32, u64)> {
        self.core
            .try_scan_all_named(s, p, o)
            .expect("sync GraphIndexes::scan_all_named encountered corrupted cold segment")
    }

    pub fn write_gspo_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        write_rec32_pages_iter(self.core.try_iter_gspo(), ps)
    }

    pub fn write_gosp_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        write_rec32_pages_iter(self.core.try_iter_gosp(), ps)
    }

    pub fn load_gspo_pages(ps: &PageStore, n: u32) -> Result<Self, StorageError> {
        let gspo = load_rec32_pages(ps, n)?;
        let mut gx = Self::default();
        for r in &gspo {
            let p = u32::try_from(r.b).map_err(|_| {
                StorageError::Corruption(format!("gspo predicate ordinal exceeds u32: {}", r.b))
            })?;
            gx.try_insert(r.g, r.a, p, r.c)?;
        }
        Ok(gx)
    }

    #[doc(hidden)]
    pub fn try_has_pred_object_in_range(
        &self,
        g: u64,
        p: u32,
        o_lo: u64,
        o_hi: u64,
    ) -> Result<bool, StorageError> {
        self.core.try_has_pred_object_in_range(g, p, o_lo, o_hi)
    }

    #[doc(hidden)]
    pub fn open_pred_object_range_cursor(
        &self,
        g: u64,
        p: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> NamedPredObjectRangeCursor {
        self.core
            .open_pred_object_range_cursor(g, p, ranges, descending)
    }

    #[doc(hidden)]
    pub fn open_subject_pred_object_cursor(
        &self,
        g: u64,
        s: u64,
        p: u32,
    ) -> NamedSubjectPredObjectCursor {
        self.core.open_subject_pred_object_cursor(g, s, p)
    }

    #[doc(hidden)]
    pub fn open_object_pred_subject_cursor(
        &self,
        g: u64,
        p: u32,
        o: u64,
    ) -> NamedObjectPredSubjectCursor {
        self.core.open_object_pred_subject_cursor(g, p, o)
    }

    #[doc(hidden)]
    pub fn open_subject_pred_object_pair_cursor(&self, g: u64, s: u64) -> NamedPredObjPairCursor {
        self.core.open_subject_pred_object_pair_cursor(g, s)
    }

    #[doc(hidden)]
    pub fn open_id_scan_cursor(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> NamedIdScanCursor {
        self.core.open_id_scan_cursor(g, s, p, o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpos_range_cursor_preserves_multi_subject_ties_desc_limit2() {
        let mut gx = GraphIndexes::default();
        let g = 100;
        let p = 10;
        gx.insert(g, 1, p, 100);
        gx.insert(g, 2, p, 100);
        gx.insert(g, 3, p, 100);
        gx.insert(g, 9, p, 50);

        let desc_top2: Vec<(u64, u64)> = gx
            .open_pred_object_range_cursor(g, p, vec![(0, 200)], true)
            .take(2)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(desc_top2, vec![(3, 100), (2, 100)]);

        let asc_all: Vec<(u64, u64)> = gx
            .open_pred_object_range_cursor(g, p, vec![(0, 200)], false)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(asc_all, vec![(9, 50), (1, 100), (2, 100), (3, 100)]);

        let mut subs = Vec::new();
        gx.try_for_each_subject_id(g, p, 100, |s| subs.push(s))
            .unwrap();
        assert_eq!(subs, vec![1, 2, 3]);
    }

    #[test]
    fn gpos_chunk64_boundary_and_ordering_pair_verify() {
        let mut gx = GraphIndexes::default();
        let g = 7;
        let p = 5;
        gx.insert(g, 1, p, 9);
        gx.insert(g, 2, p, 3);
        gx.insert(g, 3, p, 3);
        assert_eq!(
            gx.open_pred_object_range_cursor(g, p, vec![(0, 10)], false)
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            vec![(2, 3), (3, 3), (1, 9)]
        );
        assert_eq!(
            gx.open_pred_object_range_cursor(g, p, vec![(0, 10)], true)
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            vec![(1, 9), (3, 3), (2, 3)]
        );

        let mut gx2 = GraphIndexes::default();
        for i in 1u64..=140 {
            gx2.insert(g, i, p, 1000 + i);
        }
        let multi: Vec<(u64, u64)> = gx2
            .open_pred_object_range_cursor(g, p, vec![(1001, 1070), (1100, 1140)], false)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(multi.len(), 70 + 41);
        assert_eq!(multi.first().copied(), Some((1, 1001)));
        assert_eq!(multi.last().copied(), Some((140, 1140)));

        let multi_desc: Vec<(u64, u64)> = gx2
            .open_pred_object_range_cursor(g, p, vec![(1001, 1070), (1100, 1140)], true)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(multi_desc.len(), 70 + 41);
        assert_eq!(multi_desc.first().copied(), Some((140, 1140)));
        assert_eq!(multi_desc.last().copied(), Some((1, 1001)));
    }

    #[cfg(feature = "generation-gc-foundation")]
    #[test]
    fn gpos_visit_raw_candidates_after_resumes_cleanly() {
        let mut gx = GraphIndexes::default();
        let g = 9;
        let p = 4;
        gx.insert(g, 1, p, 9);
        gx.insert(g, 2, p, 3);
        gx.insert(g, 3, p, 3);

        let mut page1 = Vec::new();
        let exhausted1 = gx
            .visit_raw_candidates_after::<StorageError>(g, None, Some(p), None, None, |row, m| {
                assert!(m);
                page1.push(row);
                if page1.len() == 2 {
                    Ok(std::ops::ControlFlow::Break(()))
                } else {
                    Ok(std::ops::ControlFlow::Continue(()))
                }
            })
            .unwrap();
        assert!(!exhausted1);
        assert_eq!(page1, vec![(2, p, 3), (3, p, 3)]);

        let mut page2 = Vec::new();
        let exhausted2 = gx
            .visit_raw_candidates_after::<StorageError>(
                g,
                None,
                Some(p),
                None,
                page1.last().copied(),
                |row, m| {
                    assert!(m);
                    page2.push(row);
                    Ok(std::ops::ControlFlow::Continue(()))
                },
            )
            .unwrap();
        assert!(exhausted2);
        assert_eq!(page2, vec![(1, p, 9)]);
    }
}
