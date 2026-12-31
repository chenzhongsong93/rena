//! `#224` / `#226` / `#227` 扫描抵抗型冷段区间迭代器 `ColdRangeIter`（从 `cold/view.rs` 拆分保持单文件职责清晰）。
//!
//! 范围扫描按三档策略调度：`Direct`（`<= 64` 块）1-hit 直入缓存；`TwoHit`（`64 < span <= min(total_blocks/8, 4096)`）
//! 经固定 2-way 幽灵门卫二次命中后锁外晋升；`Bypass`（巨型扫描）永久旁路。未命中复用独立
//! `Box<[K; COLD_BLOCK_CAP]>`，命中已缓存块直接借用 `Arc<[K]>` 且不丢弃复用缓冲。

use crate::cold::view::{ColdRecordKey, ColdSection, RangeDecodedBlock};
use crate::cold::{classify_scan_policy, ScanCachePolicy, COLD_BLOCK_CAP};
use crate::error::StorageError;
use std::sync::Arc;

enum RangeBlockBuf<K: ColdRecordKey> {
    Empty,
    Cached(Arc<[K]>),
    UncachedLen(usize),
}

impl<K: ColdRecordKey> RangeBlockBuf<K> {
    #[inline]
    fn as_slice<'a>(&'a self, scratch: Option<&'a [K; COLD_BLOCK_CAP]>) -> Option<&'a [K]> {
        match self {
            Self::Empty => None,
            Self::Cached(arc) => Some(arc.as_ref()),
            Self::UncachedLen(len) => scratch.map(|b| &b[..*len]),
        }
    }
}

pub struct ColdRangeIter<K: ColdRecordKey> {
    sec: Option<ColdSection<K>>,
    lo: K,
    hi: K,
    desc: bool,
    policy: ScanCachePolicy,
    cur_blk: u64,
    end_blk: u64,
    buf: RangeBlockBuf<K>,
    uncached_scratch: Option<Box<[K; COLD_BLOCK_CAP]>>,
    buf_pos: usize,
    scratch: Vec<u8>,
    pending_err: Option<StorageError>,
    done: bool,
}

impl<K: ColdRecordKey> ColdRangeIter<K> {
    pub(crate) fn new(
        sec: ColdSection<K>,
        lo: K,
        hi: K,
        desc: bool,
        b_start: u64,
        b_end: u64,
    ) -> Self {
        let span = b_end.saturating_sub(b_start).saturating_add(1);
        let policy = classify_scan_policy(span, sec.handle.block_cache().map(Arc::as_ref));
        Self {
            sec: Some(sec),
            lo,
            hi,
            desc,
            policy,
            cur_blk: if desc { b_end } else { b_start },
            end_blk: if desc { b_start } else { b_end },
            buf: RangeBlockBuf::Empty,
            uncached_scratch: None,
            buf_pos: 0,
            scratch: Vec::new(),
            pending_err: None,
            done: false,
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            sec: None,
            lo: K::default(),
            hi: K::default(),
            desc: false,
            policy: ScanCachePolicy::Direct,
            cur_blk: 0,
            end_blk: 0,
            buf: RangeBlockBuf::Empty,
            uncached_scratch: None,
            buf_pos: 0,
            scratch: Vec::new(),
            pending_err: None,
            done: true,
        }
    }

    pub(crate) fn failed(e: StorageError) -> Self {
        let mut s = Self::empty();
        s.pending_err = Some(e);
        s.done = false;
        s
    }

    fn refill(&mut self) -> Result<bool, StorageError> {
        let Some(sec) = &self.sec else {
            return Ok(false);
        };
        if (self.desc && self.cur_blk < self.end_blk) || (!self.desc && self.cur_blk > self.end_blk)
        {
            return Ok(false);
        }
        let blk = self.cur_blk;
        if self.desc {
            if blk == 0 {
                self.done = true;
            } else {
                self.cur_blk -= 1;
            }
        } else {
            self.cur_blk += 1;
        }
        if matches!(self.policy, ScanCachePolicy::Direct) {
            let arc = sec.load_block(blk, &mut self.scratch)?;
            self.buf_pos = if self.desc {
                arc.len()
            } else {
                arc.partition_point(|&r| r < self.lo)
            };
            self.buf = RangeBlockBuf::Cached(arc);
        } else {
            let data = self
                .uncached_scratch
                .get_or_insert_with(|| Box::new([K::default(); COLD_BLOCK_CAP]));
            match sec.load_block_with_policy(blk, self.policy, &mut self.scratch, data)? {
                RangeDecodedBlock::Cached(arc) => {
                    self.buf_pos = if self.desc {
                        arc.len()
                    } else {
                        arc.partition_point(|&r| r < self.lo)
                    };
                    self.buf = RangeBlockBuf::Cached(arc);
                }
                RangeDecodedBlock::Uncached(len) => {
                    self.buf_pos = if self.desc {
                        len
                    } else {
                        data[..len].partition_point(|&r| r < self.lo)
                    };
                    self.buf = RangeBlockBuf::UncachedLen(len);
                }
            }
        }
        Ok(true)
    }
}

impl<K: ColdRecordKey> Iterator for ColdRangeIter<K> {
    type Item = Result<K, StorageError>;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(err) = self.pending_err.take() {
            self.done = true;
            return Some(Err(err));
        }
        loop {
            if let Some(buf) = self.buf.as_slice(self.uncached_scratch.as_deref()) {
                if self.desc {
                    while self.buf_pos > 0 {
                        self.buf_pos -= 1;
                        let rec = buf[self.buf_pos];
                        if rec > self.hi {
                            continue;
                        }
                        if rec < self.lo {
                            self.done = true;
                            return None;
                        }
                        return Some(Ok(rec));
                    }
                } else {
                    while self.buf_pos < buf.len() {
                        let rec = buf[self.buf_pos];
                        self.buf_pos += 1;
                        if rec < self.lo {
                            continue;
                        }
                        if rec > self.hi {
                            self.done = true;
                            return None;
                        }
                        return Some(Ok(rec));
                    }
                }
            }
            if self.done {
                return None;
            }
            match self.refill() {
                Ok(true) => continue,
                Ok(false) => {
                    self.done = true;
                    return None;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::cold::block_cache::ColdBlockCache;
    use crate::cold::format::{read_and_validate_rcic_meta, RcicWriteParams, SectionKind};
    use crate::cold::region::{ColdRegion, ColdSegmentHandle};
    use crate::cold::writer::write_rcic_from_sorted;
    use crate::cold::ColdReadMode;
    use crate::index::Rec24;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::AtomicU64;
    use tempfile::tempdir;

    #[test]
    fn decode_uncached_and_long_for_each_bypass_cache_and_check_crc() {
        let dir = tempdir().unwrap();
        let tmp = dir.path().join("u.tmp");
        let dst = dir.path().join("u.rci");
        let total = 10_240u64; // 80 块 > 64
        let spo: Vec<Rec24> = (1..=total).map(|s| Rec24::new(s, 1, s + 100)).collect();
        let mut pos: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
        pos.sort_unstable();
        let mut osp: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.c, r.a, r.b)).collect();
        osp.sort_unstable();
        let params = RcicWriteParams {
            flags: 0,
            tenant: 1,
            super_gen: 1,
            last_ckpt_txid: 1,
            spo_pages: 1,
            gspo_pages: 0,
            spo_digest: 1,
            gspo_digest: 0,
        };
        write_rcic_from_sorted(
            &tmp,
            &dst,
            &params,
            total,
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
        let cache = Arc::new(ColdBlockCache::new(16 * 1024 * 1024));
        let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        let flen = std::fs::metadata(&dst).unwrap().len();
        let handle = Arc::new(
            ColdSegmentHandle::new(dst.clone(), reg, flen, false, 0, 1, false)
                .with_block_cache(Arc::clone(&cache)),
        );
        let sec = ColdSection::new(
            handle,
            meta.sections[SectionKind::Spo as usize],
            Arc::new(AtomicU64::new(0)),
        );
        let mut scratch = Vec::new();
        let mut buf = [Rec24::default(); COLD_BLOCK_CAP];
        assert_eq!(
            sec.decode_blk_uncached(0, &mut scratch, &mut buf).unwrap(),
            COLD_BLOCK_CAP
        );
        assert_eq!(cache.resident_bytes(), 0);
        let mut seen = 0u64;
        sec.for_each_in_range(
            Rec24::new(0, 0, 0),
            Rec24::new(u64::MAX, u64::MAX, u64::MAX),
            |_| seen += 1,
        )
        .unwrap();
        assert_eq!(seen, total);
        assert_eq!(cache.resident_bytes(), 0);

        let corrupt_off = sec.desc.data_off;
        drop(sec);
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dst)
            .unwrap();
        let mut orig = [0u8; 1];
        f.seek(SeekFrom::Start(corrupt_off)).unwrap();
        f.read_exact(&mut orig).unwrap();
        f.seek(SeekFrom::Start(corrupt_off)).unwrap();
        f.write_all(&[orig[0] ^ 0xFF]).unwrap();
        f.sync_all().unwrap();
        let reg2 = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
        let handle2 = Arc::new(
            ColdSegmentHandle::new(dst, reg2, flen, false, 0, 1, false).with_block_cache(cache),
        );
        let sec2 = ColdSection::new(
            handle2,
            meta.sections[SectionKind::Spo as usize],
            Arc::new(AtomicU64::new(0)),
        );
        assert!(matches!(
            sec2.decode_blk_uncached(0, &mut scratch, &mut buf),
            Err(StorageError::Corruption(_))
        ));
    }
}
