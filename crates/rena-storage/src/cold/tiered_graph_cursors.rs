//! `#154` 命名图冷热分层核心 `'static + Send` 游标打开与候选访问实现

use super::*;
#[cfg(feature = "generation-gc-foundation")]
use crate::cold::merge::visit_tiered_range_after;
#[cfg(feature = "generation-gc-foundation")]
use std::ops::ControlFlow;

impl TieredGraphCore {
    pub fn open_pred_object_range_cursor(
        &self,
        g: u64,
        p: u32,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> TieredNamedPredObjectRangeCursor {
        TieredPredObjectRangeCursor::new(
            self.cold_runs_slice()
                .iter()
                .map(|r| r.gpos.clone())
                .collect(),
            self.gpos.clone(),
            self.hot_del_gpos.clone(),
            g,
            p as u64,
            ranges,
            descending,
        )
    }

    pub fn open_subject_pred_object_cursor(
        &self,
        g: u64,
        s: u64,
        p: u32,
    ) -> TieredNamedSubjectPredObjectCursor {
        let (lo, hi) = (
            Rec32::new(g, s, p as u64, 0),
            Rec32::new(g, s, p as u64, u64::MAX),
        );
        TieredColCCursor(TieredRangeIter::new(
            self.iter_cold(SecPick32::Gspo, lo, hi, false),
            self.gspo.clone(),
            self.hot_del_gspo.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_object_pred_subject_cursor(
        &self,
        g: u64,
        p: u32,
        o: u64,
    ) -> TieredNamedObjectPredSubjectCursor {
        let (lo, hi) = (
            Rec32::new(g, p as u64, o, 0),
            Rec32::new(g, p as u64, o, u64::MAX),
        );
        TieredColCCursor(TieredRangeIter::new(
            self.iter_cold(SecPick32::Gpos, lo, hi, false),
            self.gpos.clone(),
            self.hot_del_gpos.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_subject_pred_object_pair_cursor(
        &self,
        g: u64,
        s: u64,
    ) -> TieredNamedPredObjPairCursor {
        let (lo, hi) = (Rec32::new(g, s, 0, 0), Rec32::new(g, s, u64::MAX, u64::MAX));
        TieredPredObjPairCursor::new(TieredRangeIter::new(
            self.iter_cold(SecPick32::Gspo, lo, hi, false),
            self.gspo.clone(),
            self.hot_del_gspo.clone(),
            lo,
            hi,
            false,
        ))
    }

    pub fn open_id_scan_cursor(
        &self,
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
    ) -> TieredNamedIdScanCursor {
        if let (Some(s), Some(p), Some(o)) = (s, p, o) {
            return TieredIdScanCursor::point(match self.try_contains(g, s, p, o) {
                Ok(true) => Some(Ok((s, p, o))),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            });
        }
        let (kind, sec, hot_ins, hot_del, lo, hi) = match (s, p, o) {
            (Some(s), Some(p), None) => (
                IdScanKind::Primary,
                SecPick32::Gspo,
                &self.gspo,
                &self.hot_del_gspo,
                Rec32::new(g, s, p as u64, 0),
                Rec32::new(g, s, p as u64, u64::MAX),
            ),
            (Some(s), None, Some(o)) => (
                IdScanKind::ObjFirst,
                SecPick32::Gosp,
                &self.gosp,
                &self.hot_del_gosp,
                Rec32::new(g, o, s, 0),
                Rec32::new(g, o, s, u64::MAX),
            ),
            (Some(s), None, None) => (
                IdScanKind::Primary,
                SecPick32::Gspo,
                &self.gspo,
                &self.hot_del_gspo,
                Rec32::new(g, s, 0, 0),
                Rec32::new(g, s, u64::MAX, u64::MAX),
            ),
            (None, Some(p), o) => (
                IdScanKind::PredFirst,
                SecPick32::Gpos,
                &self.gpos,
                &self.hot_del_gpos,
                Rec32::new(g, p as u64, o.unwrap_or(0), 0),
                Rec32::new(g, p as u64, o.unwrap_or(u64::MAX), u64::MAX),
            ),
            (None, None, Some(o)) => (
                IdScanKind::ObjFirst,
                SecPick32::Gosp,
                &self.gosp,
                &self.hot_del_gosp,
                Rec32::new(g, o, 0, 0),
                Rec32::new(g, o, u64::MAX, u64::MAX),
            ),
            (None, None, None) => (
                IdScanKind::Primary,
                SecPick32::Gspo,
                &self.gspo,
                &self.hot_del_gspo,
                Rec32::new(g, 0, 0, 0),
                Rec32::new(g, u64::MAX, u64::MAX, u64::MAX),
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
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        mut visit: impl FnMut((u64, u32, u64), bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit_raw_candidates_after(
            g,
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
        g: u64,
        s: Option<u64>,
        p: Option<u32>,
        o: Option<u64>,
        after: Option<(u64, u32, u64)>,
        mut visit: impl FnMut((u64, u32, u64), bool) -> Result<ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        let runs = self.cold_runs_slice();
        match (s, o) {
            (Some(s), _) => {
                let c = if p.is_some() { o } else { None };
                visit_tiered_range_after(
                    runs.iter().map(|r| r.gspo.clone()),
                    self.gspo.clone(),
                    self.hot_del_gspo.clone(),
                    Rec32::new(g, s, p.map_or(0, u64::from), c.unwrap_or(0)),
                    Rec32::new(g, s, p.map_or(u64::MAX, u64::from), c.unwrap_or(u64::MAX)),
                    after.map(|(s, p, o)| Rec32::new(g, s, p as u64, o)),
                    |r| visit((r.a, r.b as u32, r.c), o.is_none_or(|val| r.c == val)),
                )
            }
            (None, Some(o)) => visit_tiered_range_after(
                runs.iter().map(|r| r.gosp.clone()),
                self.gosp.clone(),
                self.hot_del_gosp.clone(),
                Rec32::new(g, o, 0, 0),
                Rec32::new(g, o, u64::MAX, u64::MAX),
                after.map(|(s, p, o)| Rec32::new(g, o, s, p as u64)),
                |r| {
                    visit(
                        (r.b, r.c as u32, r.a),
                        p.is_none_or(|val| r.c == val as u64),
                    )
                },
            ),
            (None, None) if p.is_some() => {
                let p = p.unwrap() as u64;
                visit_tiered_range_after(
                    runs.iter().map(|r| r.gpos.clone()),
                    self.gpos.clone(),
                    self.hot_del_gpos.clone(),
                    Rec32::new(g, p, 0, 0),
                    Rec32::new(g, p, u64::MAX, u64::MAX),
                    after.map(|(s, p, o)| Rec32::new(g, p as u64, o, s)),
                    |r| visit((r.c, r.a as u32, r.b), true),
                )
            }
            (None, None) => visit_tiered_range_after(
                runs.iter().map(|r| r.gspo.clone()),
                self.gspo.clone(),
                self.hot_del_gspo.clone(),
                Rec32::new(g, 0, 0, 0),
                Rec32::new(g, u64::MAX, u64::MAX, u64::MAX),
                after.map(|(s, p, o)| Rec32::new(g, s, p as u64, o)),
                |r| visit((r.a, r.b as u32, r.c), true),
            ),
        }
    }
}
