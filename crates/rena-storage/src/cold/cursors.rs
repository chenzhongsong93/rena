//! `#154` 跨默认图（`Rec24`）与命名图（`Rec32`）共享泛型 `'static + Send` 可传错游标实现

use crate::cold::merge::{normalize_inclusive_ranges, TieredRangeIter};
use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdScanKind {
    /// Primaries: `SPO` / `GSPO` -> `(a, b as u32, c)`
    Primary = 0,
    /// Predicate-led: `POS` / `GPOS` -> `(c, a as u32, b)`
    PredFirst = 1,
    /// Object-led: `OSP` / `GOSP` -> `(b, c as u32, a)`
    ObjFirst = 2,
}

impl IdScanKind {
    pub(crate) fn from_u8(v: u8) -> Result<Self, StorageError> {
        match v {
            0 => Ok(Self::Primary),
            1 => Ok(Self::PredFirst),
            2 => Ok(Self::ObjFirst),
            _ => Err(StorageError::Corruption(format!("invalid IdScanKind {v}"))),
        }
    }
}

pub struct TieredPredObjectRangeCursor<K: ColdRecordKey> {
    cold_secs: Vec<ColdSection<K>>,
    hot_ins: RecSet<K>,
    hot_del: RecSet<K>,
    g: u64,
    p_ord: u64,
    ranges: Vec<(u64, u64)>,
    range_idx: usize,
    descending: bool,
    active: Option<TieredRangeIter<K>>,
    errored: bool,
}

impl<K: ColdRecordKey> TieredPredObjectRangeCursor<K> {
    pub(crate) fn new(
        cold_secs: Vec<ColdSection<K>>,
        hot_ins: RecSet<K>,
        hot_del: RecSet<K>,
        g: u64,
        p_ord: u64,
        ranges: Vec<(u64, u64)>,
        descending: bool,
    ) -> Self {
        Self {
            cold_secs,
            hot_ins,
            hot_del,
            g,
            p_ord,
            ranges: normalize_inclusive_ranges(ranges, descending),
            range_idx: 0,
            descending,
            active: None,
            errored: false,
        }
    }
}

impl<K: ColdRecordKey> Iterator for TieredPredObjectRangeCursor<K> {
    type Item = Result<(u64, u64), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.errored {
            return None;
        }
        loop {
            if let Some(it) = &mut self.active {
                match it.next() {
                    Some(Ok(r)) => {
                        let [_, _, b, c] = r.to_k4();
                        return Some(Ok((c, b)));
                    }
                    Some(Err(e)) => {
                        self.errored = true;
                        return Some(Err(e));
                    }
                    None => self.active = None,
                }
            }
            let &(lo, hi) = self.ranges.get(self.range_idx)?;
            self.range_idx += 1;
            let lo_k = K::from_gabc(self.g, self.p_ord, lo, 0);
            let hi_k = K::from_gabc(self.g, self.p_ord, hi, u64::MAX);
            let cold_iters = self
                .cold_secs
                .iter()
                .map(|s| s.iter_range(lo_k, hi_k, self.descending))
                .collect();
            self.active = Some(TieredRangeIter::new(
                cold_iters,
                self.hot_ins.clone(),
                self.hot_del.clone(),
                lo_k,
                hi_k,
                self.descending,
            ));
        }
    }
}

pub struct TieredColCCursor<K: ColdRecordKey>(pub(crate) TieredRangeIter<K>);

impl<K: ColdRecordKey> Iterator for TieredColCCursor<K> {
    type Item = Result<u64, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|res| res.map(|r| r.to_k4()[3]))
    }
}

pub struct TieredPredObjPairCursor<K: ColdRecordKey> {
    iter: TieredRangeIter<K>,
    errored: bool,
}

impl<K: ColdRecordKey> TieredPredObjPairCursor<K> {
    pub(crate) fn new(iter: TieredRangeIter<K>) -> Self {
        Self {
            iter,
            errored: false,
        }
    }
}

impl<K: ColdRecordKey> Iterator for TieredPredObjPairCursor<K> {
    type Item = Result<(u32, u64), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.errored {
            return None;
        }
        match self.iter.next()? {
            Ok(r) => {
                let [_, _, b, c] = r.to_k4();
                match u32::try_from(b) {
                    Ok(p) => Some(Ok((p, c))),
                    Err(_) => {
                        self.errored = true;
                        Some(Err(StorageError::Corruption(format!(
                            "predicate ordinal {b} overflow u32"
                        ))))
                    }
                }
            }
            Err(e) => {
                self.errored = true;
                Some(Err(e))
            }
        }
    }
}

pub struct TieredIdScanCursor<K: ColdRecordKey> {
    kind: IdScanKind,
    iter: TieredRangeIter<K>,
    point_item: Option<Result<(u64, u32, u64), StorageError>>,
    errored: bool,
}

impl<K: ColdRecordKey> TieredIdScanCursor<K> {
    pub(crate) fn point(item: Option<Result<(u64, u32, u64), StorageError>>) -> Self {
        Self {
            kind: IdScanKind::Primary,
            iter: TieredRangeIter::empty(),
            point_item: item,
            errored: false,
        }
    }

    pub(crate) fn range(kind: IdScanKind, iter: TieredRangeIter<K>) -> Self {
        Self {
            kind,
            iter,
            point_item: None,
            errored: false,
        }
    }
}

impl<K: ColdRecordKey> Iterator for TieredIdScanCursor<K> {
    type Item = Result<(u64, u32, u64), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.errored {
            return None;
        }
        if let Some(p) = self.point_item.take() {
            if p.is_err() {
                self.errored = true;
            }
            return Some(p);
        }
        match self.iter.next()? {
            Ok(r) => {
                let [_, a, b, c] = r.to_k4();
                let mapped = match self.kind {
                    IdScanKind::Primary => u32::try_from(b).map(|p| (a, p, c)),
                    IdScanKind::PredFirst => u32::try_from(a).map(|p| (c, p, b)),
                    IdScanKind::ObjFirst => u32::try_from(c).map(|p| (b, p, a)),
                };
                match mapped {
                    Ok(t) => Some(Ok(t)),
                    Err(_) => {
                        self.errored = true;
                        Some(Err(StorageError::Corruption(
                            "tiered index predicate ordinal overflow u32".into(),
                        )))
                    }
                }
            }
            Err(e) => {
                self.errored = true;
                Some(Err(e))
            }
        }
    }
}

pub type TieredDefaultPredObjectRangeCursor = TieredPredObjectRangeCursor<Rec24>;
pub type TieredDefaultSubjectPredObjectCursor = TieredColCCursor<Rec24>;
pub type TieredDefaultObjectPredSubjectCursor = TieredColCCursor<Rec24>;
pub type TieredDefaultPredObjPairCursor = TieredPredObjPairCursor<Rec24>;
pub type TieredDefaultIdScanCursor = TieredIdScanCursor<Rec24>;

pub type TieredNamedPredObjectRangeCursor = TieredPredObjectRangeCursor<Rec32>;
pub type TieredNamedSubjectPredObjectCursor = TieredColCCursor<Rec32>;
pub type TieredNamedObjectPredSubjectCursor = TieredColCCursor<Rec32>;
pub type TieredNamedPredObjPairCursor = TieredPredObjPairCursor<Rec32>;
pub type TieredNamedIdScanCursor = TieredIdScanCursor<Rec32>;
