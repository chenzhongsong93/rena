//! `#154` 命名图冷热分层三索引核心状态与全部 `'static + Send` 可传错游标委托（含 O(log G) 图计数）

use crate::cold::cursors::{
    IdScanKind, TieredColCCursor, TieredIdScanCursor, TieredPredObjPairCursor,
    TieredPredObjectRangeCursor,
};
use crate::cold::merge::{contains_tiered, count_tiered_range, TieredRangeIter};
use crate::cold::region::ColdSegmentHandle;
use crate::cold::view::{ColdRangeIter, ColdSection32};
use crate::error::StorageError;
use crate::index::{recset_insert, recset_remove, Rec32, RecSet};
use std::collections::BTreeMap;
use std::sync::Arc;

#[path = "tiered_graph_cursors.rs"]
mod cursors_ext;

pub type TieredNamedPredObjectRangeCursor = TieredPredObjectRangeCursor<Rec32>;
pub type TieredNamedSubjectPredObjectCursor = TieredColCCursor<Rec32>;
pub type TieredNamedObjectPredSubjectCursor = TieredColCCursor<Rec32>;
pub type TieredNamedPredObjPairCursor = TieredPredObjPairCursor<Rec32>;
pub type TieredNamedIdScanCursor = TieredIdScanCursor<Rec32>;

#[derive(Clone)]
pub struct FrozenGraphRun {
    pub handle: Arc<ColdSegmentHandle>,
    pub gspo: ColdSection32,
    pub gosp: ColdSection32,
    pub gpos: ColdSection32,
    pub cold_len: usize,
}

#[derive(Default, Clone)]
pub struct TieredGraphCore {
    pub(crate) gspo: RecSet<Rec32>,
    pub(crate) gosp: RecSet<Rec32>,
    pub(crate) gpos: RecSet<Rec32>,
    pub(crate) hot_del_gspo: RecSet<Rec32>,
    pub(crate) hot_del_gosp: RecSet<Rec32>,
    pub(crate) hot_del_gpos: RecSet<Rec32>,
    pub(crate) cold_runs: Option<Arc<[FrozenGraphRun]>>,
    pub(crate) cold_total_len: usize,
    pub(crate) graph_counts: im::OrdMap<u64, usize>,
}

#[derive(Clone, Copy)]
enum SecPick32 {
    Gspo,
    Gosp,
    Gpos,
}

impl SecPick32 {
    fn pick(self, run: &FrozenGraphRun) -> &ColdSection32 {
        match self {
            Self::Gspo => &run.gspo,
            Self::Gosp => &run.gosp,
            Self::Gpos => &run.gpos,
        }
    }
}

fn adjust_graph_count(counts: &mut im::OrdMap<u64, usize>, g: u64, add: bool) {
    if add {
        let cur = counts.get(&g).copied().unwrap_or(0);
        counts.insert(g, cur + 1);
    } else if let Some(cur) = counts.get(&g).copied() {
        if cur <= 1 {
            counts.remove(&g);
        } else {
            counts.insert(g, cur - 1);
        }
    }
}

impl TieredGraphCore {
    fn iter_cold(
        &self,
        which: SecPick32,
        lo: Rec32,
        hi: Rec32,
        desc: bool,
    ) -> Vec<ColdRangeIter<Rec32>> {
        let Some(runs) = &self.cold_runs else {
            return Vec::new();
        };
        runs.iter()
            .map(|r| which.pick(r).iter_range(lo, hi, desc))
            .collect()
    }

    pub fn total_len(&self) -> usize {
        self.cold_total_len + self.gspo.len() - self.hot_del_gspo.len()
    }

    pub fn is_empty(&self) -> bool {
        self.total_len() == 0
    }

    pub fn cold_runs_slice(&self) -> &[FrozenGraphRun] {
        self.cold_runs.as_deref().unwrap_or(&[])
    }

    pub fn install_cold_runs(
        &mut self,
        runs: Vec<FrozenGraphRun>,
        cold_graph_counts: BTreeMap<u64, usize>,
    ) {
        if runs.is_empty() {
            self.cold_runs = None;
            self.cold_total_len = 0;
        } else {
            self.cold_total_len = runs.iter().map(|r| r.cold_len).sum();
            self.cold_runs = Some(runs.into());
        }
        let mut merged = im::OrdMap::new();
        for (g, cnt) in cold_graph_counts {
            if cnt > 0 {
                merged.insert(g, cnt);
            }
        }
        for r in &self.gspo {
            let cur = merged.get(&r.g).copied().unwrap_or(0);
            merged.insert(r.g, cur + 1);
        }
        for r in &self.hot_del_gspo {
            adjust_graph_count(&mut merged, r.g, false);
        }
        self.graph_counts = merged;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn replace_cold_and_hot(
        &mut self,
        runs: Vec<FrozenGraphRun>,
        cold_graph_counts: BTreeMap<u64, usize>,
        gspo: RecSet<Rec32>,
        gosp: RecSet<Rec32>,
        gpos: RecSet<Rec32>,
        hot_del_gspo: RecSet<Rec32>,
        hot_del_gosp: RecSet<Rec32>,
        hot_del_gpos: RecSet<Rec32>,
    ) {
        self.gspo = gspo;
        self.gosp = gosp;
        self.gpos = gpos;
        self.hot_del_gspo = hot_del_gspo;
        self.hot_del_gosp = hot_del_gosp;
        self.hot_del_gpos = hot_del_gpos;
        self.install_cold_runs(runs, cold_graph_counts);
    }

    pub fn graph_nonempty(&self, g: u64) -> bool {
        self.graph_counts.get(&g).copied().unwrap_or(0) > 0
    }

    pub fn named_graphs(&self) -> Vec<u64> {
        self.graph_counts.keys().copied().collect()
    }

    pub fn try_insert(&mut self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        let (r_gspo, r_gosp, r_gpos) = (
            Rec32::new(g, s, p as u64, o),
            Rec32::new(g, o, s, p as u64),
            Rec32::new(g, p as u64, o, s),
        );
        if self.gspo.contains(&r_gspo) {
            return Ok(false);
        }
        if recset_remove(&mut self.hot_del_gspo, &r_gspo) {
            recset_remove(&mut self.hot_del_gosp, &r_gosp);
            recset_remove(&mut self.hot_del_gpos, &r_gpos);
            adjust_graph_count(&mut self.graph_counts, g, true);
            return Ok(true);
        }
        for r in self.cold_runs_slice() {
            if r.gspo.contains(&r_gspo)? {
                return Ok(false);
            }
        }
        recset_insert(&mut self.gspo, r_gspo);
        recset_insert(&mut self.gosp, r_gosp);
        recset_insert(&mut self.gpos, r_gpos);
        adjust_graph_count(&mut self.graph_counts, g, true);
        Ok(true)
    }

    pub fn try_remove(&mut self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        let (r_gspo, r_gosp, r_gpos) = (
            Rec32::new(g, s, p as u64, o),
            Rec32::new(g, o, s, p as u64),
            Rec32::new(g, p as u64, o, s),
        );
        if recset_remove(&mut self.gspo, &r_gspo) {
            recset_remove(&mut self.gosp, &r_gosp);
            recset_remove(&mut self.gpos, &r_gpos);
            adjust_graph_count(&mut self.graph_counts, g, false);
            return Ok(true);
        }
        if self.hot_del_gspo.contains(&r_gspo) {
            return Ok(false);
        }
        let mut in_cold = false;
        for r in self.cold_runs_slice() {
            if r.gspo.contains(&r_gspo)? {
                in_cold = true;
                break;
            }
        }
        if !in_cold {
            return Ok(false);
        }
        recset_insert(&mut self.hot_del_gspo, r_gspo);
        recset_insert(&mut self.hot_del_gosp, r_gosp);
        recset_insert(&mut self.hot_del_gpos, r_gpos);
        adjust_graph_count(&mut self.graph_counts, g, false);
        Ok(true)
    }

    pub fn try_apply_batch(
        &mut self,
        ops: &[(bool, u64, u64, u32, u64)],
        all_unique_new_inserts: bool,
    ) -> Result<(), StorageError> {
        if !all_unique_new_inserts
            || ops.len() < 1024
            || self.cold_runs.is_some()
            || !self.hot_del_gspo.is_empty()
        {
            for &(is_insert, g, s, p, o) in ops {
                if is_insert {
                    self.try_insert(g, s, p, o)?;
                } else {
                    self.try_remove(g, s, p, o)?;
                }
            }
            return Ok(());
        }
        for &(_, g, _, _, _) in ops {
            adjust_graph_count(&mut self.graph_counts, g, true);
        }
        let (gspo, gosp, gpos) = (&mut self.gspo, &mut self.gosp, &mut self.gpos);
        std::thread::scope(|scope| {
            let h_gosp = scope.spawn(|| {
                let mut v: Vec<Rec32> = ops
                    .iter()
                    .map(|&(_, g, s, p, o)| Rec32::new(g, o, s, p as u64))
                    .collect();
                v.sort_unstable();
                for r in v {
                    gosp.insert(r);
                }
            });
            let h_gpos = scope.spawn(|| {
                let mut v: Vec<Rec32> = ops
                    .iter()
                    .map(|&(_, g, s, p, o)| Rec32::new(g, p as u64, o, s))
                    .collect();
                v.sort_unstable();
                for r in v {
                    gpos.insert(r);
                }
            });
            let mut v: Vec<Rec32> = ops
                .iter()
                .map(|&(_, g, s, p, o)| Rec32::new(g, s, p as u64, o))
                .collect();
            v.sort_unstable();
            for r in v {
                gspo.insert(r);
            }
            h_gosp.join().expect("gosp worker thread");
            h_gpos.join().expect("gpos worker thread");
        });
        Ok(())
    }

    pub fn try_contains(&self, g: u64, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        contains_tiered(
            self.cold_runs_slice().iter().map(|r| &r.gspo),
            &self.gspo,
            &self.hot_del_gspo,
            &Rec32::new(g, s, p as u64, o),
        )
    }

    pub fn try_count_graph(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError> {
        let runs = self.cold_runs_slice();
        match (s, p, o) {
            (Some(s), Some(p), Some(o)) => Ok(usize::from(self.try_contains(g, s, p, o)?)),
            (Some(s), Some(p), None) => count_tiered_range(
                runs.iter().map(|r| &r.gspo),
                &self.gspo,
                &self.hot_del_gspo,
                Rec32::new(g, s, p as u64, 0),
                Rec32::new(g, s, p as u64, u64::MAX),
            ),
            (Some(s), None, Some(o)) => count_tiered_range(
                runs.iter().map(|r| &r.gosp),
                &self.gosp,
                &self.hot_del_gosp,
                Rec32::new(g, o, s, 0),
                Rec32::new(g, o, s, u64::MAX),
            ),
            (Some(s), None, None) => count_tiered_range(
                runs.iter().map(|r| &r.gspo),
                &self.gspo,
                &self.hot_del_gspo,
                Rec32::new(g, s, 0, 0),
                Rec32::new(g, s, u64::MAX, u64::MAX),
            ),
            (None, Some(p), o) => count_tiered_range(
                runs.iter().map(|r| &r.gpos),
                &self.gpos,
                &self.hot_del_gpos,
                Rec32::new(g, p as u64, o.unwrap_or(0), 0),
                Rec32::new(g, p as u64, o.unwrap_or(u64::MAX), u64::MAX),
            ),
            (None, None, Some(o)) => count_tiered_range(
                runs.iter().map(|r| &r.gosp),
                &self.gosp,
                &self.hot_del_gosp,
                Rec32::new(g, o, 0, 0),
                Rec32::new(g, o, u64::MAX, u64::MAX),
            ),
            (None, None, None) => Ok(self.graph_counts.get(&g).copied().unwrap_or(0)),
        }
    }

    pub fn try_count_pred_up_to(
        &self,
        g: u64,
        p: u32,
        limit: usize,
    ) -> Result<usize, StorageError> {
        let (lo, hi) = (
            Rec32::new(g, p as u64, 0, 0),
            Rec32::new(g, p as u64, u64::MAX, u64::MAX),
        );
        if self.cold_runs.is_none() && self.hot_del_gpos.is_empty() {
            return Ok(self.gpos.range(lo..=hi).take(limit).count());
        }
        let mut n = 0usize;
        for res in TieredRangeIter::new(
            self.iter_cold(SecPick32::Gpos, lo, hi, false),
            self.gpos.clone(),
            self.hot_del_gpos.clone(),
            lo,
            hi,
            false,
        )
        .take(limit)
        {
            res?;
            n += 1;
        }
        Ok(n)
    }

    pub fn try_has_pred_object_in_range(
        &self,
        g: u64,
        p: u32,
        o_lo: u64,
        o_hi: u64,
    ) -> Result<bool, StorageError> {
        if o_lo > o_hi {
            return Ok(false);
        }
        let (lo, hi) = (
            Rec32::new(g, p as u64, o_lo, 0),
            Rec32::new(g, p as u64, o_hi, u64::MAX),
        );
        if self.gpos.range(lo..=hi).next().is_some() {
            return Ok(true);
        }
        if self.cold_runs.is_none() {
            return Ok(false);
        }
        match TieredRangeIter::new(
            self.iter_cold(SecPick32::Gpos, lo, hi, false),
            self.gpos.clone(),
            self.hot_del_gpos.clone(),
            lo,
            hi,
            false,
        )
        .next()
        {
            None => Ok(false),
            Some(Ok(_)) => Ok(true),
            Some(Err(e)) => Err(e),
        }
    }

    fn iter_full(
        &self,
        which: SecPick32,
        hot: &RecSet<Rec32>,
        del: &RecSet<Rec32>,
    ) -> TieredRangeIter<Rec32> {
        let (lo, hi) = (
            Rec32::new(0, 0, 0, 0),
            Rec32::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
        );
        TieredRangeIter::new(
            self.iter_cold(which, lo, hi, false),
            hot.clone(),
            del.clone(),
            lo,
            hi,
            false,
        )
    }

    pub fn try_iter_gspo(&self) -> TieredRangeIter<Rec32> {
        self.iter_full(SecPick32::Gspo, &self.gspo, &self.hot_del_gspo)
    }
    pub fn try_iter_gosp(&self) -> TieredRangeIter<Rec32> {
        self.iter_full(SecPick32::Gosp, &self.gosp, &self.hot_del_gosp)
    }
    pub fn try_iter_gpos(&self) -> TieredRangeIter<Rec32> {
        self.iter_full(SecPick32::Gpos, &self.gpos, &self.hot_del_gpos)
    }

    pub fn try_gosp_view(&self, g: u64) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        let (lo, hi) = (
            Rec32::new(g, 0, 0, 0),
            Rec32::new(g, u64::MAX, u64::MAX, u64::MAX),
        );
        TieredRangeIter::new(
            self.iter_cold(SecPick32::Gosp, lo, hi, false),
            self.gosp.clone(),
            self.hot_del_gosp.clone(),
            lo,
            hi,
            false,
        )
        .map(|res| {
            let r = res?;
            let p = u32::try_from(r.c)
                .map_err(|_| StorageError::Corruption("gosp pred overflow".into()))?;
            Ok((r.b, p, r.a))
        })
        .collect()
    }

    pub fn try_for_each_object_id(
        &self,
        g: u64,
        s: u64,
        p: u32,
        mut f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (
            Rec32::new(g, s, p as u64, 0),
            Rec32::new(g, s, p as u64, u64::MAX),
        );
        let runs = self.cold_runs_slice();
        if runs.is_empty() && self.hot_del_gspo.is_empty() {
            for r in self.gspo.range(lo..=hi) {
                f(r.c);
            }
            return Ok(());
        }
        if runs.len() == 1
            && self.gspo.range(lo..=hi).next().is_none()
            && self.hot_del_gspo.range(lo..=hi).next().is_none()
        {
            return runs[0].gspo.for_each_in_range(lo, hi, |r| f(r.c));
        }
        for r in self.open_subject_pred_object_cursor(g, s, p) {
            f(r?);
        }
        Ok(())
    }

    pub fn try_for_each_pred_object_id(
        &self,
        g: u64,
        s: u64,
        mut f: impl FnMut(u32, u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (Rec32::new(g, s, 0, 0), Rec32::new(g, s, u64::MAX, u64::MAX));
        let runs = self.cold_runs_slice();
        let emit_checked = |r: &Rec32, overflow: &mut bool, cb: &mut dyn FnMut(u32, u64)| {
            if *overflow {
                return;
            }
            match u32::try_from(r.b) {
                Ok(p) => cb(p, r.c),
                Err(_) => *overflow = true,
            }
        };
        if runs.is_empty() && self.hot_del_gspo.is_empty() {
            let mut overflow = false;
            for r in self.gspo.range(lo..=hi) {
                emit_checked(r, &mut overflow, &mut f);
                if overflow {
                    return Err(StorageError::Corruption(
                        "predicate ordinal overflow u32".into(),
                    ));
                }
            }
            return Ok(());
        }
        if runs.len() == 1
            && self.gspo.range(lo..=hi).next().is_none()
            && self.hot_del_gspo.range(lo..=hi).next().is_none()
        {
            let mut overflow = false;
            runs[0]
                .gspo
                .for_each_in_range(lo, hi, |r| emit_checked(&r, &mut overflow, &mut f))?;
            if overflow {
                return Err(StorageError::Corruption(
                    "predicate ordinal overflow u32".into(),
                ));
            }
            return Ok(());
        }
        for r in self.open_subject_pred_object_pair_cursor(g, s) {
            let (p, o) = r?;
            f(p, o);
        }
        Ok(())
    }

    pub fn try_for_each_subject_id(
        &self,
        g: u64,
        p: u32,
        o: u64,
        mut f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (
            Rec32::new(g, p as u64, o, 0),
            Rec32::new(g, p as u64, o, u64::MAX),
        );
        let runs = self.cold_runs_slice();
        if runs.is_empty() && self.hot_del_gpos.is_empty() {
            for r in self.gpos.range(lo..=hi) {
                f(r.c);
            }
            return Ok(());
        }
        if runs.len() == 1
            && self.gpos.range(lo..=hi).next().is_none()
            && self.hot_del_gpos.range(lo..=hi).next().is_none()
        {
            return runs[0].gpos.for_each_in_range(lo, hi, |r| f(r.c));
        }
        for r in self.open_object_pred_subject_cursor(g, p, o) {
            f(r?);
        }
        Ok(())
    }

    pub fn try_scan_graph(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        self.open_id_scan_cursor(g, s, p, o).collect()
    }

    pub fn try_scan_graph_counted(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<(crate::cold::ColdScanRows, usize), StorageError> {
        let rows = self.try_scan_graph(g, s, p, o)?;
        let n = rows.len();
        Ok((rows, n))
    }

    pub fn try_group_count_by_pred_object(
        &self,
        g: u64,
        p: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        crate::cold::group_count::group_count_tiered(
            self.cold_runs_slice().iter().map(|r| &r.gpos),
            &self.gpos,
            &self.hot_del_gpos,
            g,
            p,
            max_groups,
        )
    }

    pub fn try_scan_all_named(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        let mut all = Vec::new();
        for g in self.named_graphs() {
            all.extend(self.try_scan_graph(g, s, p, o)?);
        }
        Ok(all)
    }
}
