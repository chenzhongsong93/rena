//! `#154` 默认图冷热分层核心 `'static + Send` 游标打开与候选访问实现

use super::*;
#[cfg(feature = "generation-gc-foundation")]
use crate::cold::merge::visit_tiered_range_after;
#[cfg(feature = "generation-gc-foundation")]
use std::ops::ControlFlow;

impl TieredTripleCore {
    pub fn open_pred_object_range_cursor(
        &self,
        p: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> TieredDefaultPredObjectRangeCursor {
        TieredPredObjectRangeCursor::new(
            self.cold_runs_slice()
                .iter()
                .map(|r| r.pos.clone())
                .collect(),
            self.pos.clone(),
            self.hot_del_pos.clone(),
            0,
            p as u64,
            ranges,
            descending,
        )
    }

    pub fn open_subject_pred_object_cursor(
        &self,
        s: u64,
        p: u32,
    ) -> TieredDefaultSubjectPredObjectCursor {
        let (lo, hi) = (
            Rec24::new(s, p as u64, 0),
            Rec24::new(s, p as u64, u64::MAX),
        );
        TieredColCCursor(TieredRangeIter::new(
            self.iter_cold(SecPick24::Spo, lo, hi, false),
            self.spo.clone(),
            self.hot_del_spo.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_object_pred_subject_cursor(
        &self,
        p: u32,
        o: u64,
    ) -> TieredDefaultObjectPredSubjectCursor {
        let (lo, hi) = (
            Rec24::new(p as u64, o, 0),
            Rec24::new(p as u64, o, u64::MAX),
        );
        TieredColCCursor(TieredRangeIter::new(
            self.iter_cold(SecPick24::Pos, lo, hi, false),
            self.pos.clone(),
            self.hot_del_pos.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_subject_pred_object_pair_cursor(&self, s: u64) -> TieredDefaultPredObjPairCursor {
        let (lo, hi) = (Rec24::new(s, 0, 0), Rec24::new(s, u64::MAX, u64::MAX));
        TieredPredObjPairCursor::new(TieredRangeIter::new(
            self.iter_cold(SecPick24::Spo, lo, hi, false),
            self.spo.clone(),
            self.hot_del_spo.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_id_scan_cursor(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> TieredDefaultIdScanCursor {
        if let (Some(s), Some(p), Some(o)) = (s, p, o) {
            return TieredIdScanCursor::point(match self.try_contains(s, p, o) {
                Ok(true) => Some(Ok((s, p, o))),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            });
        }
        let (kind, sec, hot_ins, hot_del, lo, hi) = match (s, p, o) {
            (Some(s), Some(p), None) => (
                IdScanKind::Primary,
                SecPick24::Spo,
                &self.spo,
                &self.hot_del_spo,
                Rec24::new(s, p as u64, 0),
                Rec24::new(s, p as u64, u64::MAX),
            ),
            (Some(s), None, Some(o)) => (
                IdScanKind::ObjFirst,
                SecPick24::Osp,
                &self.osp,
                &self.hot_del_osp,
                Rec24::new(o, s, 0),
                Rec24::new(o, s, u64::MAX),
            ),
            (Some(s), None, None) => (
                IdScanKind::Primary,
                SecPick24::Spo,
                &self.spo,
                &self.hot_del_spo,
                Rec24::new(s, 0, 0),
                Rec24::new(s, u64::MAX, u64::MAX),
            ),
            (None, Some(p), o) => (
                IdScanKind::PredFirst,
                SecPick24::Pos,
                &self.pos,
                &self.hot_del_pos,
                Rec24::new(p as u64, o.unwrap_or(0), 0),
                Rec24::new(p as u64, o.unwrap_or(u64::MAX), u64::MAX),
            ),
            (None, None, Some(o)) => (
                IdScanKind::ObjFirst,
                SecPick24::Osp,
                &self.osp,
                &self.hot_del_osp,
                Rec24::new(o, 0, 0),
                Rec24::new(o, u64::MAX, u64::MAX),
            ),
            (None, None, None) => (
                IdScanKind::Primary,
                SecPick24::Spo,
                &self.spo,
                &self.hot_del_spo,
                Rec24::new(0, 0, 0),
                Rec24::new(u64::MAX, u64::MAX, u64::MAX),
            ),
            (Some(_), Some(_), Some(_)) => unreachable!(),
        };
        TieredIdScanCursor::range(
            kind,
            TieredRangeIter::new(
                self.iter_cold(sec, lo, hi, false),
                hot_ins.clone(),
                hot_del.clone(),
                lo,
                hi,
                false,
            ),
        )
    }

    #[cfg(feature = "generation-gc-foundation")]
    pub fn visit_raw_candidates<E: From<StorageError>>(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        mut visit: impl FnMut((u64, u32, u64), bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit_raw_candidates_after(
            s,
            p,
            o,
            None,
            |row, matches| -> Result<ControlFlow<()>, E> {
                visit(row, matches)?;
                Ok(ControlFlow::Continue(()))
            },
        )?;
        Ok(())
    }

    #[cfg(feature = "generation-gc-foundation")]
    pub fn visit_raw_candidates_after<E: From<StorageError>>(
        &self,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        after: Option<(u64, u32, u64)>,
        mut visit: impl FnMut((u64, u32, u64), bool) -> Result<ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        let runs = self.cold_runs_slice();
        match (s, p, o) {
            (Some(s), p, o) => {
                let lo = Rec24::new(
                    s,
                    p.map_or(0, u64::from),
                    if p.is_some() { o.unwrap_or(0) } else { 0 },
                );
                let hi = Rec24::new(
                    s,
                    p.map_or(u64::MAX, u64::from),
                    if p.is_some() {
                        o.unwrap_or(u64::MAX)
                    } else {
                        u64::MAX
                    },
                );
                visit_tiered_range_after(
                    runs.iter().map(|r| r.spo.clone()),
                    self.spo.clone(),
                    self.hot_del_spo.clone(),
                    lo,
                    hi,
                    after.map(|(s, p, o)| Rec24::new(s, p as u64, o)),
                    |r| visit((r.a, r.b as u32, r.c), o.is_none_or(|val| r.c == val)),
                )
            }
            (None, Some(p), o) => visit_tiered_range_after(
                runs.iter().map(|r| r.pos.clone()),
                self.pos.clone(),
                self.hot_del_pos.clone(),
                Rec24::new(p as u64, o.unwrap_or(0), 0),
                Rec24::new(p as u64, o.unwrap_or(u64::MAX), u64::MAX),
                after.map(|(s, p, o)| Rec24::new(p as u64, o, s)),
                |r| visit((r.c, r.a as u32, r.b), true),
            ),
            (None, None, Some(o)) => visit_tiered_range_after(
                runs.iter().map(|r| r.osp.clone()),
                self.osp.clone(),
                self.hot_del_osp.clone(),
                Rec24::new(o, 0, 0),
                Rec24::new(o, u64::MAX, u64::MAX),
                after.map(|(s, p, o)| Rec24::new(o, s, p as u64)),
                |r| visit((r.b, r.c as u32, r.a), true),
            ),
            (None, None, None) => visit_tiered_range_after(
                runs.iter().map(|r| r.spo.clone()),
                self.spo.clone(),
                self.hot_del_spo.clone(),
                Rec24::new(0, 0, 0),
                Rec24::new(u64::MAX, u64::MAX, u64::MAX),
                after.map(|(s, p, o)| Rec24::new(s, p as u64, o)),
                |r| visit((r.a, r.b as u32, r.c), true),
            ),
        }
    }
}
