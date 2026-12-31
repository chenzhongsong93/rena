//! `#212` (`RENA-STORE-I212-01`) 零格式变更 `POS`/`GPOS` 块级跳跃分组计数。
//!
//! 复用 `cold/view.rs` 既有 `pub(crate)` `dir_entry` / `find_block_le` / `decode_blk_into`
//! 与 `format.rs:244`（`block_count = rc.div_ceil(COLD_BLOCK_CAP)`，除尾块外恒为 `128`）
//! 在 `O(D * R * log B)` 内跨 `cold_runs[0..=4] + hot_ins - hot_del` 流式 K-路归并各
//! `(g, p, o)` 分组的精确计数；严格维护 4 条分层不变式并 Fail-Closed 上抛损坏错。

use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet};

/// `POS`（`Rec24`）与 `GPOS`（`Rec32`）统一键投影接口。
pub trait PosGroupKey: ColdRecordKey {
    fn pred_bounds(g: u64, p: u32) -> (Self, Self);
    fn pred_obj_bounds(g: u64, p: u32, o: u64) -> (Self, Self);
    fn matches_gp(self, g: u64, p: u32) -> bool;
    fn group_id(self) -> u64;
}

impl PosGroupKey for Rec24 {
    #[inline]
    fn pred_bounds(_g: u64, p: u32) -> (Self, Self) {
        (
            Rec24::new(p as u64, 0, 0),
            Rec24::new(p as u64, u64::MAX, u64::MAX),
        )
    }

    #[inline]
    fn pred_obj_bounds(_g: u64, p: u32, o: u64) -> (Self, Self) {
        (
            Rec24::new(p as u64, o, 0),
            Rec24::new(p as u64, o, u64::MAX),
        )
    }

    #[inline]
    fn matches_gp(self, _g: u64, p: u32) -> bool {
        self.a == p as u64
    }

    #[inline]
    fn group_id(self) -> u64 {
        self.b
    }
}

impl PosGroupKey for Rec32 {
    #[inline]
    fn pred_bounds(g: u64, p: u32) -> (Self, Self) {
        (
            Rec32::new(g, p as u64, 0, 0),
            Rec32::new(g, p as u64, u64::MAX, u64::MAX),
        )
    }

    #[inline]
    fn pred_obj_bounds(g: u64, p: u32, o: u64) -> (Self, Self) {
        (
            Rec32::new(g, p as u64, o, 0),
            Rec32::new(g, p as u64, o, u64::MAX),
        )
    }

    #[inline]
    fn matches_gp(self, g: u64, p: u32) -> bool {
        self.g == g && self.a == p as u64
    }

    #[inline]
    fn group_id(self) -> u64 {
        self.b
    }
}

/// 单冷段 `POS`/`GPOS` 块级跳跃分组游标（复用 1 个定长块缓冲与 1 个字节缓冲）。
struct ColdRunGroupIter<'a, K: PosGroupKey> {
    sec: &'a ColdSection<K>,
    g: u64,
    p: u32,
    cur_blk: u64,
    b_end: u64,
    buf: [K; COLD_BLOCK_CAP],
    len: usize,
    pos: usize,
    scratch: Vec<u8>,
    done: bool,
}

impl<'a, K: PosGroupKey> ColdRunGroupIter<'a, K> {
    fn open(sec: &'a ColdSection<K>, g: u64, p: u32) -> Result<Self, StorageError> {
        let (lo, hi) = K::pred_bounds(g, p);
        let lo_k = lo.to_k4();
        let hi_k = hi.to_k4();
        let mut iter = Self {
            sec,
            g,
            p,
            cur_blk: 0,
            b_end: 0,
            buf: [K::default(); COLD_BLOCK_CAP],
            len: 0,
            pos: 0,
            scratch: Vec::new(),
            done: true,
        };
        if sec.desc.record_count == 0
            || hi_k < sec.desc.min_key
            || lo_k > sec.desc.max_key
            || sec.desc.block_count == 0
        {
            return Ok(iter);
        }
        let b_start = sec.find_block_le(lo_k)?;
        let b_end = sec.find_block_le(hi_k)?;
        if b_end < b_start || b_end >= sec.desc.block_count {
            return Err(StorageError::Corruption(
                "rcic non-monotonic or out-of-range block dir in group_count".into(),
            ));
        }
        iter.cur_blk = b_start;
        iter.b_end = b_end;
        iter.scratch = Vec::with_capacity(2048);
        iter.done = false;
        iter.decode_current_block()?;
        iter.pos = iter.buf[..iter.len].partition_point(|&r| r < lo);
        Ok(iter)
    }

    fn decode_current_block(&mut self) -> Result<(), StorageError> {
        let ent = self.sec.dir_entry(self.cur_blk)?;
        let decoded = self
            .sec
            .decode_blk_into(self.cur_blk, &mut self.scratch, &mut self.buf)?;
        if decoded == 0 || decoded > COLD_BLOCK_CAP || decoded != ent.count {
            return Err(StorageError::Corruption(
                "rcic decoded block length mismatch in group_count".into(),
            ));
        }
        if self.buf[0].to_k4() != ent.first_key {
            return Err(StorageError::Corruption(
                "rcic decoded block first_key mismatch in group_count".into(),
            ));
        }
        for i in 1..decoded {
            if self.buf[i] < self.buf[i - 1] {
                return Err(StorageError::Corruption(
                    "rcic non-monotonic record inside block in group_count".into(),
                ));
            }
        }
        self.len = decoded;
        Ok(())
    }

    fn next_group(&mut self) -> Result<Option<(u64, u64)>, StorageError> {
        if self.done {
            return Ok(None);
        }
        // 安全跨过 b_start 落入键间隙（pos == len）、b_hi == cur_blk 末条结束与块推进
        while self.pos >= self.len {
            if self.cur_blk >= self.b_end {
                self.done = true;
                return Ok(None);
            }
            self.cur_blk += 1;
            self.decode_current_block()?;
            self.pos = 0;
        }

        let first = self.buf[self.pos];
        if !first.matches_gp(self.g, self.p) {
            self.done = true;
            return Ok(None);
        }
        let cur_o = first.group_id();
        let mut cnt: u64 = 0;
        while self.pos < self.len {
            let rec = self.buf[self.pos];
            if !rec.matches_gp(self.g, self.p) || rec.group_id() != cur_o {
                break;
            }
            self.pos += 1;
            cnt = cnt
                .checked_add(1)
                .ok_or_else(|| StorageError::Corruption("cold group count overflow".into()))?;
        }

        if self.pos == self.len && self.cur_blk < self.b_end {
            let (lo_o, hi_o) = K::pred_obj_bounds(self.g, self.p, cur_o);
            let lo_o_k = lo_o.to_k4();
            let hi_o_k = hi_o.to_k4();
            let b_hi = self.sec.find_block_le(hi_o_k)?;
            if b_hi < self.cur_blk || b_hi > self.b_end || b_hi >= self.sec.desc.block_count {
                return Err(StorageError::Corruption(
                    "rcic non-monotonic b_hi in group_count".into(),
                ));
            }
            if b_hi > self.cur_blk {
                // 所有 b_hi > cur_blk 分支（含 mid == 0）均强制校验目录 first_key ∈ [lo_o, hi_o]
                let ent = self.sec.dir_entry(b_hi)?;
                if ent.first_key < lo_o_k || ent.first_key > hi_o_k {
                    return Err(StorageError::Corruption(
                        "rcic b_hi dir first_key outside object bounds in group_count".into(),
                    ));
                }
                // format.rs:244 保证块 j < b_hi <= block_count - 1 恒非尾块，记录数恒为 COLD_BLOCK_CAP
                let mid = b_hi - self.cur_blk - 1;
                let mid_rows = mid
                    .checked_mul(COLD_BLOCK_CAP as u64)
                    .ok_or_else(|| StorageError::Corruption("cold group skip overflow".into()))?;
                cnt = cnt.checked_add(mid_rows).ok_or_else(|| {
                    StorageError::Corruption("cold group count overflow after skip".into())
                })?;
                self.cur_blk = b_hi;
                self.decode_current_block()?;
                let mut prefix: u64 = 0;
                while (prefix as usize) < self.len {
                    let rec = self.buf[prefix as usize];
                    if !rec.matches_gp(self.g, self.p) || rec.group_id() != cur_o {
                        break;
                    }
                    prefix += 1;
                }
                if prefix == 0 {
                    return Err(StorageError::Corruption(
                        "rcic b_hi block missing expected leading group records".into(),
                    ));
                }
                cnt = cnt.checked_add(prefix).ok_or_else(|| {
                    StorageError::Corruption("cold group count overflow in b_hi".into())
                })?;
                self.pos = prefix as usize;
            }
            // b_hi == self.cur_blk 时保持 pos == len，下次循环进入顶部 while 推进到 cur_blk + 1
        }

        if cnt == 0 {
            return Err(StorageError::Corruption(
                "cold group count yielded zero count".into(),
            ));
        }
        Ok(Some((cur_o, cnt)))
    }
}

enum SourceKind<'a, K: PosGroupKey> {
    Cold(ColdRunGroupIter<'a, K>),
    HotIns(im::ordset::RangedIter<'a, K>, u64, u32, Option<u64>),
    HotDel(im::ordset::RangedIter<'a, K>, u64, u32, Option<u64>),
}

impl<'a, K: PosGroupKey> SourceKind<'a, K> {
    fn next_group(&mut self) -> Result<Option<(u64, u64)>, StorageError> {
        match self {
            Self::Cold(c) => c.next_group(),
            Self::HotIns(it, g, p, pending) | Self::HotDel(it, g, p, pending) => {
                let first_o = if let Some(o) = pending.take() {
                    o
                } else {
                    match it.next() {
                        Some(&r) if r.matches_gp(*g, *p) => r.group_id(),
                        _ => return Ok(None),
                    }
                };
                let mut cnt: u64 = 1;
                for &r in it.by_ref() {
                    if !r.matches_gp(*g, *p) {
                        break;
                    }
                    let o = r.group_id();
                    if o == first_o {
                        cnt = cnt.checked_add(1).ok_or_else(|| {
                            StorageError::Corruption("hot group count overflow".into())
                        })?;
                    } else {
                        *pending = Some(o);
                        break;
                    }
                }
                Ok(Some((first_o, cnt)))
            }
        }
    }

    #[inline]
    fn is_del(&self) -> bool {
        matches!(self, Self::HotDel(..))
    }
}

/// 跨 `cold_runs[0..=4] + hot_ins - hot_del` 的流式 K-路归并分组计数。
///
/// - 返回 `Ok(Some(vec))`：按 `o_id` 严格升序且 `count > 0` 的净活跃分组列表（净零组已剔除且不占 `max_groups`）；
/// - 返回 `Ok(None)`：非零分组数超过 `max_groups`，调用方无损回退上层 `VecAgg`；
/// - 返回 `Err(StorageError::Corruption(_))`：冷块校验失败、非单调目录、`checked_add` 溢出或 `checked_sub` 下溢。
type MergeSource<'a, K> = (SourceKind<'a, K>, Option<(u64, u64)>);

pub fn group_count_tiered<'a, K: PosGroupKey>(
    cold: impl IntoIterator<Item = &'a ColdSection<K>>,
    hot_ins: &'a RecSet<K>,
    hot_del: &'a RecSet<K>,
    g: u64,
    p: u32,
    max_groups: usize,
) -> Result<Option<Vec<(u64, u64)>>, StorageError> {
    let (lo, hi) = K::pred_bounds(g, p);
    let mut sources: Vec<MergeSource<'a, K>> = Vec::with_capacity(6);
    for sec in cold {
        let mut iter = ColdRunGroupIter::open(sec, g, p)?;
        let head = iter.next_group()?;
        if head.is_some() {
            sources.push((SourceKind::Cold(iter), head));
        }
    }
    if !hot_ins.is_empty() {
        let mut src = SourceKind::HotIns(hot_ins.range(lo..=hi), g, p, None);
        let head = src.next_group()?;
        if head.is_some() {
            sources.push((src, head));
        }
    }
    if !hot_del.is_empty() {
        let mut src = SourceKind::HotDel(hot_del.range(lo..=hi), g, p, None);
        let head = src.next_group()?;
        if head.is_some() {
            sources.push((src, head));
        }
    }

    let mut out = Vec::new();
    loop {
        let mut min_o: Option<u64> = None;
        for (_, head) in &sources {
            if let Some((o, _)) = *head {
                min_o = Some(match min_o {
                    None => o,
                    Some(cur) => cur.min(o),
                });
            }
        }
        let Some(cur_o) = min_o else {
            break;
        };
        let mut pos_sum: u64 = 0;
        let mut del_sum: u64 = 0;
        for (src, head) in &mut sources {
            if let Some((o, cnt)) = *head {
                if o == cur_o {
                    if src.is_del() {
                        del_sum = del_sum.checked_add(cnt).ok_or_else(|| {
                            StorageError::Corruption("cold tiered del group count overflow".into())
                        })?;
                    } else {
                        pos_sum = pos_sum.checked_add(cnt).ok_or_else(|| {
                            StorageError::Corruption("cold tiered pos group count overflow".into())
                        })?;
                    }
                    *head = src.next_group()?;
                }
            }
        }
        let net = pos_sum.checked_sub(del_sum).ok_or_else(|| {
            StorageError::Corruption("cold tiered group count underflow against hot_del".into())
        })?;
        if net > 0 {
            if out.len() >= max_groups {
                return Ok(None);
            }
            out.push((cur_o, net));
        }
    }
    Ok(Some(out))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::cold::format::{read_and_validate_rcic_meta, RcicWriteParams};
    use crate::cold::region::{ColdRegion, ColdSegmentHandle};
    use crate::cold::view::ColdSection24;
    use crate::cold::writer::write_rcic_from_sorted;
    use crate::cold::ColdReadMode;
    use crate::index::recset_insert;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[test]
    fn group_count_underflow_and_non_matching_gp_fail_closed() {
        assert!(Rec32::new(10, 5, 10, 1).matches_gp(10, 5));
        assert!(!Rec32::new(20, 5, 10, 1).matches_gp(10, 5));

        let dir = tempdir().unwrap();
        let tmp = dir.path().join("u.rci.tmp");
        let dst = dir.path().join("u.rci");
        let spo: Vec<Rec24> = (1u64..=5).map(|s| Rec24::new(s, 7, 42)).collect();
        let pos: Vec<Rec24> = (1u64..=5).map(|s| Rec24::new(7, 42, s)).collect();
        let osp: Vec<Rec24> = (1u64..=5).map(|s| Rec24::new(42, s, 7)).collect();
        let params = RcicWriteParams {
            flags: 0,
            tenant: 1,
            super_gen: 0,
            last_ckpt_txid: 1,
            spo_pages: 0,
            gspo_pages: 0,
            spo_digest: 0,
            gspo_digest: 0,
        };
        write_rcic_from_sorted(
            &tmp,
            &dst,
            &params,
            spo.len() as u64,
            0,
            &[],
            spo.into_iter().map(Ok),
            pos.into_iter().map(Ok),
            osp.into_iter().map(Ok),
            std::iter::empty(),
            std::iter::empty(),
            std::iter::empty(),
        )
        .unwrap();
        let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        let h = Arc::new(ColdSegmentHandle::new(
            dst,
            reg,
            std::fs::metadata(dir.path().join("u.rci")).unwrap().len(),
            false,
            0,
            1,
            false,
        ));
        let sec = ColdSection24::new(h, meta.sections[1], Arc::new(AtomicU64::new(0)));
        let hot_ins = RecSet::new();
        let mut hot_del = RecSet::new();
        for s in 1u64..=6 {
            recset_insert(&mut hot_del, Rec24::new(7, 42, s));
        }
        let res = group_count_tiered(std::iter::once(&sec), &hot_ins, &hot_del, 0, 7, 100);
        assert!(matches!(res, Err(StorageError::Corruption(_))));
    }
}
