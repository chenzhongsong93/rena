//! `#154` 默认图冷热分层三索引核心状态与全部 `'static + Send` 可传错游标委托

use crate::cold::cursors::{
    IdScanKind, TieredColCCursor, TieredIdScanCursor, TieredPredObjPairCursor,
    TieredPredObjectRangeCursor,
};
use crate::cold::merge::{contains_tiered, count_tiered_range, TieredRangeIter};
use crate::cold::region::ColdSegmentHandle;
use crate::cold::view::{ColdRangeIter, ColdSection24};
use crate::error::StorageError;
use crate::index::{recset_insert, recset_remove, Rec24, RecSet};
use std::sync::Arc;

#[path = "tiered_triple_cursors.rs"]
mod cursors_ext;

pub type TieredDefaultPredObjectRangeCursor = TieredPredObjectRangeCursor<Rec24>;
pub type TieredDefaultSubjectPredObjectCursor = TieredColCCursor<Rec24>;
pub type TieredDefaultObjectPredSubjectCursor = TieredColCCursor<Rec24>;
pub type TieredDefaultPredObjPairCursor = TieredPredObjPairCursor<Rec24>;
pub type TieredDefaultIdScanCursor = TieredIdScanCursor<Rec24>;

#[derive(Clone)]
pub struct FrozenTripleRun {
    pub handle: Arc<ColdSegmentHandle>,
    pub spo: ColdSection24,
    pub pos: ColdSection24,
    pub osp: ColdSection24,
    pub cold_len: usize,
}

#[derive(Default, Clone)]
pub struct TieredTripleCore {
    pub(crate) spo: RecSet<Rec24>,
    pub(crate) pos: RecSet<Rec24>,
    pub(crate) osp: RecSet<Rec24>,
    pub(crate) hot_del_spo: RecSet<Rec24>,
    pub(crate) hot_del_pos: RecSet<Rec24>,
    pub(crate) hot_del_osp: RecSet<Rec24>,
    pub(crate) cold_runs: Option<Arc<[FrozenTripleRun]>>,
    pub(crate) cold_total_len: usize,
}

#[derive(Clone, Copy)]
enum SecPick24 {
    Spo,
    Pos,
    Osp,
}

impl SecPick24 {
    fn pick(self, run: &FrozenTripleRun) -> &ColdSection24 {
        match self {
            Self::Spo => &run.spo,
            Self::Pos => &run.pos,
            Self::Osp => &run.osp,
        }
    }
}

impl TieredTripleCore {
    fn iter_cold(
        &self,
        which: SecPick24,
        lo: Rec24,
        hi: Rec24,
        desc: bool,
    ) -> Vec<ColdRangeIter<Rec24>> {
        let Some(runs) = &self.cold_runs else {
            return Vec::new();
        };
        runs.iter()
            .map(|r| which.pick(r).iter_range(lo, hi, desc))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.cold_total_len + self.spo.len() - self.hot_del_spo.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn cold_runs_slice(&self) -> &[FrozenTripleRun] {
        self.cold_runs.as_deref().unwrap_or(&[])
    }

    pub fn install_cold_runs(&mut self, runs: Vec<FrozenTripleRun>) {
        if runs.is_empty() {
            self.cold_runs = None;
            self.cold_total_len = 0;
        } else {
            self.cold_total_len = runs.iter().map(|r| r.cold_len).sum();
            self.cold_runs = Some(runs.into());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn replace_cold_and_hot(
        &mut self,
        runs: Vec<FrozenTripleRun>,
        spo: RecSet<Rec24>,
        pos: RecSet<Rec24>,
        osp: RecSet<Rec24>,
        hot_del_spo: RecSet<Rec24>,
        hot_del_pos: RecSet<Rec24>,
        hot_del_osp: RecSet<Rec24>,
    ) {
        self.spo = spo;
        self.pos = pos;
        self.osp = osp;
        self.hot_del_spo = hot_del_spo;
        self.hot_del_pos = hot_del_pos;
        self.hot_del_osp = hot_del_osp;
        self.install_cold_runs(runs);
    }

    pub fn try_insert(&mut self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        let (r_spo, r_pos, r_osp) = (
            Rec24::new(s, p as u64, o),
            Rec24::new(p as u64, o, s),
            Rec24::new(o, s, p as u64),
        );
        if self.spo.contains(&r_spo) {
            return Ok(false);
        }
        if recset_remove(&mut self.hot_del_spo, &r_spo) {
            recset_remove(&mut self.hot_del_pos, &r_pos);
            recset_remove(&mut self.hot_del_osp, &r_osp);
            return Ok(true);
        }
        for r in self.cold_runs_slice() {
            if r.spo.contains(&r_spo)? {
                return Ok(false);
            }
        }
        recset_insert(&mut self.spo, r_spo);
        recset_insert(&mut self.pos, r_pos);
        recset_insert(&mut self.osp, r_osp);
        Ok(true)
    }

    pub fn try_remove(&mut self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        let (r_spo, r_pos, r_osp) = (
            Rec24::new(s, p as u64, o),
            Rec24::new(p as u64, o, s),
            Rec24::new(o, s, p as u64),
        );
        if recset_remove(&mut self.spo, &r_spo) {
            recset_remove(&mut self.pos, &r_pos);
            recset_remove(&mut self.osp, &r_osp);
            return Ok(true);
        }
        if self.hot_del_spo.contains(&r_spo) {
            return Ok(false);
        }
        let mut in_cold = false;
        for r in self.cold_runs_slice() {
            if r.spo.contains(&r_spo)? {
                in_cold = true;
                break;
            }
        }
        if !in_cold {
            return Ok(false);
        }
        recset_insert(&mut self.hot_del_spo, r_spo);
        recset_insert(&mut self.hot_del_pos, r_pos);
        recset_insert(&mut self.hot_del_osp, r_osp);
        Ok(true)
    }

    pub fn try_apply_batch(
        &mut self,
        ops: &[(bool, u64, u32, u64)],
        all_unique_new_inserts: bool,
    ) -> Result<(), StorageError> {
        if !all_unique_new_inserts
            || ops.len() < 1024
            || self.cold_runs.is_some()
            || !self.hot_del_spo.is_empty()
        {
            for &(is_insert, s, p, o) in ops {
                if is_insert {
                    self.try_insert(s, p, o)?;
                } else {
                    self.try_remove(s, p, o)?;
                }
            }
            return Ok(());
        }
        let (spo, pos, osp) = (&mut self.spo, &mut self.pos, &mut self.osp);
        std::thread::scope(|scope| {
            let h_pos = scope.spawn(|| {
                let mut v: Vec<Rec24> = ops
                    .iter()
                    .map(|&(_, s, p, o)| Rec24::new(p as u64, o, s))
                    .collect();
                v.sort_unstable();
                for r in v {
                    pos.insert(r);
                }
            });
            let h_osp = scope.spawn(|| {
                let mut v: Vec<Rec24> = ops
                    .iter()
                    .map(|&(_, s, p, o)| Rec24::new(o, s, p as u64))
                    .collect();
                v.sort_unstable();
                for r in v {
                    osp.insert(r);
                }
            });
            let mut v: Vec<Rec24> = ops
                .iter()
                .map(|&(_, s, p, o)| Rec24::new(s, p as u64, o))
                .collect();
            v.sort_unstable();
            for r in v {
                spo.insert(r);
            }
            h_pos.join().expect("pos worker thread");
            h_osp.join().expect("osp worker thread");
        });
        Ok(())
    }

    pub fn try_contains(&self, s: u64, p: u32, o: u64) -> Result<bool, StorageError> {
        contains_tiered(
            self.cold_runs_slice().iter().map(|r| &r.spo),
            &self.spo,
            &self.hot_del_spo,
            &Rec24::new(s, p as u64, o),
        )
    }

    pub fn try_count(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError> {
        let runs = self.cold_runs_slice();
        match (s, p, o) {
            (Some(s), Some(p), Some(o)) => Ok(usize::from(self.try_contains(s, p, o)?)),
            (Some(s), Some(p), None) => count_tiered_range(
                runs.iter().map(|r| &r.spo),
                &self.spo,
                &self.hot_del_spo,
                Rec24::new(s, p as u64, 0),
                Rec24::new(s, p as u64, u64::MAX),
            ),
            (Some(s), None, Some(o)) => count_tiered_range(
                runs.iter().map(|r| &r.osp),
                &self.osp,
                &self.hot_del_osp,
                Rec24::new(o, s, 0),
                Rec24::new(o, s, u64::MAX),
            ),
            (Some(s), None, None) => count_tiered_range(
                runs.iter().map(|r| &r.spo),
                &self.spo,
                &self.hot_del_spo,
                Rec24::new(s, 0, 0),
                Rec24::new(s, u64::MAX, u64::MAX),
            ),
            (None, Some(p), o) => count_tiered_range(
                runs.iter().map(|r| &r.pos),
                &self.pos,
                &self.hot_del_pos,
                Rec24::new(p as u64, o.unwrap_or(0), 0),
                Rec24::new(p as u64, o.unwrap_or(u64::MAX), u64::MAX),
            ),
            (None, None, Some(o)) => count_tiered_range(
                runs.iter().map(|r| &r.osp),
                &self.osp,
                &self.hot_del_osp,
                Rec24::new(o, 0, 0),
                Rec24::new(o, u64::MAX, u64::MAX),
            ),
            (None, None, None) => Ok(self.len()),
        }
    }

    pub fn try_count_pred_up_to(&self, p: u32, limit: usize) -> Result<usize, StorageError> {
        let lo = Rec24::new(p as u64, 0, 0);
        let hi = Rec24::new(p as u64, u64::MAX, u64::MAX);
        self.count_range_up_to(SecPick24::Pos, &self.pos, &self.hot_del_pos, lo, hi, limit)
    }

    pub fn try_count_subject_up_to(&self, s: u64, limit: usize) -> Result<usize, StorageError> {
        let lo = Rec24::new(s, 0, 0);
        let hi = Rec24::new(s, u64::MAX, u64::MAX);
        self.count_range_up_to(SecPick24::Spo, &self.spo, &self.hot_del_spo, lo, hi, limit)
    }

    fn count_range_up_to(
        &self,
        which: SecPick24,
        hot: &RecSet<Rec24>,
        del: &RecSet<Rec24>,
        lo: Rec24,
        hi: Rec24,
        limit: usize,
    ) -> Result<usize, StorageError> {
        if self.cold_runs.is_none() && del.is_empty() {
            return Ok(hot.range(lo..=hi).take(limit).count());
        }
        let mut n = 0usize;
        for res in TieredRangeIter::new(
            self.iter_cold(which, lo, hi, false),
            hot.clone(),
            del.clone(),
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
        p: u32,
        o_lo: u64,
        o_hi: u64,
    ) -> Result<bool, StorageError> {
        if o_lo > o_hi {
            return Ok(false);
        }
        let (lo, hi) = (
            Rec24::new(p as u64, o_lo, 0),
            Rec24::new(p as u64, o_hi, u64::MAX),
        );
        if self.pos.range(lo..=hi).next().is_some() {
            return Ok(true);
        }
        if self.cold_runs.is_none() {
            return Ok(false);
        }
        match TieredRangeIter::new(
            self.iter_cold(SecPick24::Pos, lo, hi, false),
            self.pos.clone(),
            self.hot_del_pos.clone(),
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
        which: SecPick24,
        hot: &RecSet<Rec24>,
        del: &RecSet<Rec24>,
    ) -> TieredRangeIter<Rec24> {
        let (lo, hi) = (
            Rec24::new(0, 0, 0),
            Rec24::new(u64::MAX, u64::MAX, u64::MAX),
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

    pub fn try_iter_spo(&self) -> TieredRangeIter<Rec24> {
        self.iter_full(SecPick24::Spo, &self.spo, &self.hot_del_spo)
    }
    pub fn try_iter_pos(&self) -> TieredRangeIter<Rec24> {
        self.iter_full(SecPick24::Pos, &self.pos, &self.hot_del_pos)
    }
    pub fn try_iter_osp(&self) -> TieredRangeIter<Rec24> {
        self.iter_full(SecPick24::Osp, &self.osp, &self.hot_del_osp)
    }
    pub fn try_pos_view(&self) -> Result<Vec<Rec24>, StorageError> {
        self.try_iter_pos().collect()
    }
    pub fn try_osp_view(&self) -> Result<Vec<Rec24>, StorageError> {
        self.try_iter_osp().collect()
    }

    pub fn try_for_each_object_id(
        &self,
        s: u64,
        p: u32,
        mut f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (
            Rec24::new(s, p as u64, 0),
            Rec24::new(s, p as u64, u64::MAX),
        );
        let runs = self.cold_runs_slice();
        if runs.is_empty() && self.hot_del_spo.is_empty() {
            for r in self.spo.range(lo..=hi) {
                f(r.c);
            }
            return Ok(());
        }
        if runs.len() == 1
            && self.spo.range(lo..=hi).next().is_none()
            && self.hot_del_spo.range(lo..=hi).next().is_none()
        {
            return runs[0].spo.for_each_in_range(lo, hi, |r| f(r.c));
        }
        for r in self.open_subject_pred_object_cursor(s, p) {
            f(r?);
        }
        Ok(())
    }

    pub fn try_for_each_pred_object_id(
        &self,
        s: u64,
        mut f: impl FnMut(u32, u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (Rec24::new(s, 0, 0), Rec24::new(s, u64::MAX, u64::MAX));
        let runs = self.cold_runs_slice();
        let emit_checked = |r: &Rec24, overflow: &mut bool, cb: &mut dyn FnMut(u32, u64)| {
            if *overflow {
                return;
            }
            match u32::try_from(r.b) {
                Ok(p) => cb(p, r.c),
                Err(_) => *overflow = true,
            }
        };
        if runs.is_empty() && self.hot_del_spo.is_empty() {
            let mut overflow = false;
            for r in self.spo.range(lo..=hi) {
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
            && self.spo.range(lo..=hi).next().is_none()
            && self.hot_del_spo.range(lo..=hi).next().is_none()
        {
            let mut overflow = false;
            runs[0]
                .spo
                .for_each_in_range(lo, hi, |r| emit_checked(&r, &mut overflow, &mut f))?;
            if overflow {
                return Err(StorageError::Corruption(
                    "predicate ordinal overflow u32".into(),
                ));
            }
            return Ok(());
        }
        for r in self.open_subject_pred_object_pair_cursor(s) {
            let (p, o) = r?;
            f(p, o);
        }
        Ok(())
    }

    pub fn try_for_each_subject_id(
        &self,
        p: u32,
        o: u64,
        mut f: impl FnMut(u64),
    ) -> Result<(), StorageError> {
        let (lo, hi) = (
            Rec24::new(p as u64, o, 0),
            Rec24::new(p as u64, o, u64::MAX),
        );
        let runs = self.cold_runs_slice();
        if runs.is_empty() && self.hot_del_pos.is_empty() {
            for r in self.pos.range(lo..=hi) {
                f(r.c);
            }
            return Ok(());
        }
        if runs.len() == 1
            && self.pos.range(lo..=hi).next().is_none()
            && self.hot_del_pos.range(lo..=hi).next().is_none()
        {
            return runs[0].pos.for_each_in_range(lo, hi, |r| f(r.c));
        }
        for r in self.open_object_pred_subject_cursor(p, o) {
            f(r?);
        }
        Ok(())
    }

    pub fn try_scan(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<Vec<(u64, u32, u64)>, StorageError> {
        self.open_id_scan_cursor(s, p, o).collect()
    }

    pub fn try_group_count_by_pred_object(
        &self,
        p: u32,
        max_groups: usize,
    ) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
        crate::cold::group_count::group_count_tiered(
            self.cold_runs_slice().iter().map(|r| &r.pos),
            &self.pos,
            &self.hot_del_pos,
            0,
            p,
            max_groups,
        )
    }

    pub fn try_scan_counted(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> Result<(crate::cold::ColdScanRows, usize), StorageError> {
        let rows = self.try_scan(s, p, o)?;
        let n = rows.len();
        Ok((rows, n))
    }
}
