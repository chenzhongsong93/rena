//! `#154` 只读零堆段视图与 `O(log B)` 区间二分/流式解码器

use crate::cold::block_cache::{
    BlockCacheKey, DecodedColdBlock, DIRECT_INIT_REF, TWO_HIT_INIT_REF,
};
use crate::cold::codec::{decode_block_24, decode_block_32};
use crate::cold::format::{SectionDesc, RCIC_DIR24_SIZE, RCIC_DIR32_SIZE};
pub use crate::cold::range_iter::ColdRangeIter;
use crate::cold::region::ColdSegmentHandle;
use crate::cold::{classify_scan_policy, ScanCachePolicy, COLD_BLOCK_CAP};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub trait ColdRecordKey: Copy + Ord + Default + 'static {
    const IS_REC32: bool;
    fn from_gabc(g: u64, a: u64, b: u64, c: u64) -> Self;
    fn from_k4(k: [u64; 4]) -> Self;
    fn to_k4(self) -> [u64; 4];
    fn decode_blk(
        bytes: &[u8],
        expected: usize,
        out: &mut [Self; COLD_BLOCK_CAP],
    ) -> Result<(), StorageError>;
    fn wrap_decoded(slice: &[Self]) -> DecodedColdBlock;
    fn unwrap_decoded(blk: &DecodedColdBlock) -> Option<Arc<[Self]>>;
}

impl ColdRecordKey for Rec24 {
    const IS_REC32: bool = false;
    #[inline]
    fn from_gabc(_g: u64, a: u64, b: u64, c: u64) -> Self {
        Rec24::new(a, b, c)
    }
    #[inline]
    fn from_k4(k: [u64; 4]) -> Self {
        Rec24::new(k[1], k[2], k[3])
    }
    #[inline]
    fn to_k4(self) -> [u64; 4] {
        [0, self.a, self.b, self.c]
    }
    fn decode_blk(
        bytes: &[u8],
        expected: usize,
        out: &mut [Self; COLD_BLOCK_CAP],
    ) -> Result<(), StorageError> {
        decode_block_24(bytes, expected, out)
    }
    #[inline]
    fn wrap_decoded(slice: &[Self]) -> DecodedColdBlock {
        DecodedColdBlock::Rec24(Arc::from(slice))
    }
    #[inline]
    fn unwrap_decoded(blk: &DecodedColdBlock) -> Option<Arc<[Self]>> {
        match blk {
            DecodedColdBlock::Rec24(a) => Some(Arc::clone(a)),
            DecodedColdBlock::Rec32(_) => None,
        }
    }
}

impl ColdRecordKey for Rec32 {
    const IS_REC32: bool = true;
    #[inline]
    fn from_gabc(g: u64, a: u64, b: u64, c: u64) -> Self {
        Rec32::new(g, a, b, c)
    }
    #[inline]
    fn from_k4(k: [u64; 4]) -> Self {
        Rec32::new(k[0], k[1], k[2], k[3])
    }
    #[inline]
    fn to_k4(self) -> [u64; 4] {
        [self.g, self.a, self.b, self.c]
    }
    fn decode_blk(
        bytes: &[u8],
        expected: usize,
        out: &mut [Self; COLD_BLOCK_CAP],
    ) -> Result<(), StorageError> {
        decode_block_32(bytes, expected, out)
    }
    #[inline]
    fn wrap_decoded(slice: &[Self]) -> DecodedColdBlock {
        DecodedColdBlock::Rec32(Arc::from(slice))
    }
    #[inline]
    fn unwrap_decoded(blk: &DecodedColdBlock) -> Option<Arc<[Self]>> {
        match blk {
            DecodedColdBlock::Rec32(a) => Some(Arc::clone(a)),
            DecodedColdBlock::Rec24(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DirEntryMeta {
    pub(crate) first_key: [u64; 4],
    pub(crate) byte_off: u64,
    pub(crate) byte_len: u32,
    pub(crate) block_crc32: u32,
    pub(crate) count: usize,
}

fn read_dir_entry(
    handle: &ColdSegmentHandle,
    desc: &SectionDesc,
    blk_idx: u64,
    is_rec32: bool,
) -> Result<DirEntryMeta, StorageError> {
    if blk_idx >= desc.block_count {
        return Err(StorageError::Corruption(
            "rcic dir block index out of range".into(),
        ));
    }
    let esz = if is_rec32 {
        RCIC_DIR32_SIZE
    } else {
        RCIC_DIR24_SIZE
    };
    let off = desc.dir_off + blk_idx * esz as u64;
    let mut raw = [0u8; RCIC_DIR32_SIZE];
    handle.region()?.read_into(off, &mut raw[..esz])?;
    let (first_key, p) = if is_rec32 {
        (
            [
                u64::from_le_bytes(raw[0..8].try_into().unwrap()),
                u64::from_le_bytes(raw[8..16].try_into().unwrap()),
                u64::from_le_bytes(raw[16..24].try_into().unwrap()),
                u64::from_le_bytes(raw[24..32].try_into().unwrap()),
            ],
            32usize,
        )
    } else {
        (
            [
                0,
                u64::from_le_bytes(raw[0..8].try_into().unwrap()),
                u64::from_le_bytes(raw[8..16].try_into().unwrap()),
                u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            ],
            24usize,
        )
    };
    let byte_off = u64::from_le_bytes(raw[p..p + 8].try_into().unwrap());
    let byte_len = u32::from_le_bytes(raw[p + 8..p + 12].try_into().unwrap());
    let block_crc32 = u32::from_le_bytes(raw[p + 12..p + 16].try_into().unwrap());
    let count = u16::from_le_bytes(raw[p + 16..p + 18].try_into().unwrap()) as usize;
    let flags = u16::from_le_bytes(raw[p + 18..p + 20].try_into().unwrap());
    let reserved = u32::from_le_bytes(raw[p + 20..p + 24].try_into().unwrap());
    if flags != 0 || reserved != 0 || count == 0 || count > COLD_BLOCK_CAP {
        return Err(StorageError::Corruption(
            "rcic dir entry flags or count invalid".into(),
        ));
    }
    let byte_end = byte_off
        .checked_add(byte_len as u64)
        .ok_or_else(|| StorageError::Corruption("rcic block end overflow".into()))?;
    if byte_off < desc.data_off || byte_end > desc.data_end {
        return Err(StorageError::Corruption(
            "rcic dir block span outside section data".into(),
        ));
    }
    Ok(DirEntryMeta {
        first_key,
        byte_off,
        byte_len,
        block_crc32,
        count,
    })
}

#[inline]
fn read_dir_first_key(
    handle: &ColdSegmentHandle,
    desc: &SectionDesc,
    blk_idx: u64,
    is_rec32: bool,
) -> Result<[u64; 4], StorageError> {
    if blk_idx >= desc.block_count {
        return Err(StorageError::Corruption(
            "rcic dir block index out of range".into(),
        ));
    }
    if let Some(raw) = handle.region()?.as_mapped_slice() {
        let esz = if is_rec32 {
            RCIC_DIR32_SIZE
        } else {
            RCIC_DIR24_SIZE
        };
        let off = (desc.dir_off + blk_idx * esz as u64) as usize;
        let end = off
            .checked_add(esz)
            .ok_or_else(|| StorageError::Corruption("rcic dir offset overflow".into()))?;
        if end > raw.len() {
            return Err(StorageError::Corruption(
                "rcic dir entry out of bounds".into(),
            ));
        }
        let s = &raw[off..end];
        return Ok(if is_rec32 {
            [
                u64::from_le_bytes(s[0..8].try_into().unwrap()),
                u64::from_le_bytes(s[8..16].try_into().unwrap()),
                u64::from_le_bytes(s[16..24].try_into().unwrap()),
                u64::from_le_bytes(s[24..32].try_into().unwrap()),
            ]
        } else {
            [
                0,
                u64::from_le_bytes(s[0..8].try_into().unwrap()),
                u64::from_le_bytes(s[8..16].try_into().unwrap()),
                u64::from_le_bytes(s[16..24].try_into().unwrap()),
            ]
        });
    }
    read_dir_entry(handle, desc, blk_idx, is_rec32).map(|e| e.first_key)
}

fn find_last_block_le_in(
    handle: &ColdSegmentHandle,
    desc: &SectionDesc,
    is_rec32: bool,
    mut lo: u64,
    mut hi: u64,
    target: [u64; 4],
) -> Result<u64, StorageError> {
    if lo >= hi {
        return Ok(lo.saturating_sub(1));
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if read_dir_first_key(handle, desc, mid, is_rec32)? <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo.saturating_sub(1))
}

fn find_last_block_le(
    handle: &ColdSegmentHandle,
    desc: &SectionDesc,
    is_rec32: bool,
    target: [u64; 4],
) -> Result<u64, StorageError> {
    if desc.block_count == 0 {
        return Ok(0);
    }
    find_last_block_le_in(handle, desc, is_rec32, 0, desc.block_count, target)
}

fn find_block_span_in(
    handle: &ColdSegmentHandle,
    desc: &SectionDesc,
    is_rec32: bool,
    lo_k: [u64; 4],
    hi_k: [u64; 4],
) -> Result<(u64, u64), StorageError> {
    let bs = find_last_block_le(handle, desc, is_rec32, lo_k)?;
    if bs + 1 >= desc.block_count {
        return Ok((bs, bs));
    }
    if hi_k < read_dir_first_key(handle, desc, bs + 1, is_rec32)? {
        return Ok((bs, bs));
    }
    let be = find_last_block_le_in(handle, desc, is_rec32, bs + 1, desc.block_count, hi_k)?;
    if be < bs {
        return Err(StorageError::Corruption(
            "rcic non-monotonic block dir".into(),
        ));
    }
    Ok((bs, be))
}

#[derive(Clone)]
pub struct ColdSection<K: ColdRecordKey> {
    pub handle: Arc<ColdSegmentHandle>,
    pub desc: SectionDesc,
    pub block_decode_counter: Arc<AtomicU64>,
    _marker: std::marker::PhantomData<K>,
}

pub type ColdSection24 = ColdSection<Rec24>;
pub type ColdSection32 = ColdSection<Rec32>;
pub type ColdRangeIter24 = ColdRangeIter<Rec24>;
pub type ColdRangeIter32 = ColdRangeIter<Rec32>;

pub(crate) enum RangeDecodedBlock<K> {
    Cached(Arc<[K]>),
    Uncached(usize),
}

impl<K: ColdRecordKey> ColdSection<K> {
    pub fn new(
        handle: Arc<ColdSegmentHandle>,
        desc: SectionDesc,
        block_decode_counter: Arc<AtomicU64>,
    ) -> Self {
        Self {
            handle,
            desc,
            block_decode_counter,
            _marker: std::marker::PhantomData,
        }
    }

    pub(crate) fn dir_entry(&self, blk: u64) -> Result<DirEntryMeta, StorageError> {
        read_dir_entry(&self.handle, &self.desc, blk, K::IS_REC32)
    }

    pub(crate) fn find_block_le(&self, k: [u64; 4]) -> Result<u64, StorageError> {
        find_last_block_le(&self.handle, &self.desc, K::IS_REC32, k)
    }

    pub(crate) fn find_block_span(
        &self,
        lo_k: [u64; 4],
        hi_k: [u64; 4],
    ) -> Result<(u64, u64), StorageError> {
        find_block_span_in(&self.handle, &self.desc, K::IS_REC32, lo_k, hi_k)
    }

    fn read_and_decode_raw_blk(
        &self,
        blk: u64,
        scratch: &mut Vec<u8>,
        buf: &mut [K; COLD_BLOCK_CAP],
    ) -> Result<usize, StorageError> {
        let ent = read_dir_entry(&self.handle, &self.desc, blk, K::IS_REC32)?;
        let bytes =
            self.handle
                .region()?
                .read_slice_or(ent.byte_off, ent.byte_len as usize, scratch)?;
        if crc32fast::hash(bytes) != ent.block_crc32 {
            return Err(StorageError::Corruption("rcic block crc32 mismatch".into()));
        }
        K::decode_blk(bytes, ent.count, buf)?;
        Ok(ent.count)
    }

    pub(crate) fn decode_blk_into(
        &self,
        blk: u64,
        scratch: &mut Vec<u8>,
        buf: &mut [K; COLD_BLOCK_CAP],
    ) -> Result<usize, StorageError> {
        let arc = self.load_block(blk, scratch)?;
        buf[..arc.len()].copy_from_slice(&arc);
        Ok(arc.len())
    }

    /// 扫描抵抗解码：命中 `ColdBlockCache` 时复用；未命中仅在调用方缓冲就地解码，绝不分配 `Arc<[K]>` 或污染热缓存。
    pub(crate) fn decode_blk_uncached(
        &self,
        blk: u64,
        scratch: &mut Vec<u8>,
        buf: &mut [K; COLD_BLOCK_CAP],
    ) -> Result<usize, StorageError> {
        let cache = self.handle.block_cache();
        let key = BlockCacheKey {
            segment_uid: self.handle.segment_uid,
            section_kind: self.desc.kind as u8,
            blk_idx: blk,
        };
        if let Some(c) = cache {
            if let Some(hit) = c.get(&key)? {
                if let Some(typed) = K::unwrap_decoded(&hit) {
                    buf[..typed.len()].copy_from_slice(&typed);
                    return Ok(typed.len());
                }
            }
        }
        let count = self.read_and_decode_raw_blk(blk, scratch, buf)?;
        if let Some(c) = cache {
            c.record_decode_miss(key);
        } else {
            self.block_decode_counter.fetch_add(1, Ordering::Relaxed);
        }
        Ok(count)
    }

    pub(crate) fn load_block(
        &self,
        blk: u64,
        scratch: &mut Vec<u8>,
    ) -> Result<Arc<[K]>, StorageError> {
        let cache = self.handle.block_cache();
        let key = BlockCacheKey {
            segment_uid: self.handle.segment_uid,
            section_kind: self.desc.kind as u8,
            blk_idx: blk,
        };
        if let Some(c) = cache {
            if let Some(hit) = c.get(&key)? {
                if let Some(typed) = K::unwrap_decoded(&hit) {
                    return Ok(typed);
                }
            }
        }
        let mut tmp = [K::default(); COLD_BLOCK_CAP];
        let count = self.read_and_decode_raw_blk(blk, scratch, &mut tmp)?;
        let arc: Arc<[K]> = Arc::from(&tmp[..count]);
        if let Some(c) = cache {
            c.record_decode_miss(key);
            c.insert(key, K::wrap_decoded(&arc))?;
        } else {
            self.block_decode_counter.fetch_add(1, Ordering::Relaxed);
        }
        Ok(arc)
    }

    /// 按三档扫描策略读取冷块：命中直接零拷贝返回 `Arc<[K]>`；
    /// 坏块 CRC 失败立即返错且绝不触碰幽灵门卫或缓存；`TwoHit` 仅在锁外二次命中时构造 `Arc<[K]>`。
    pub(crate) fn load_block_with_policy(
        &self,
        blk: u64,
        policy: ScanCachePolicy,
        scratch: &mut Vec<u8>,
        buf: &mut [K; COLD_BLOCK_CAP],
    ) -> Result<RangeDecodedBlock<K>, StorageError> {
        let cache = self.handle.block_cache();
        let key = BlockCacheKey {
            segment_uid: self.handle.segment_uid,
            section_kind: self.desc.kind as u8,
            blk_idx: blk,
        };
        if let Some(c) = cache {
            if let Some(hit) = c.get(&key)? {
                if let Some(typed) = K::unwrap_decoded(&hit) {
                    return Ok(RangeDecodedBlock::Cached(typed));
                }
            }
        }
        let count = self.read_and_decode_raw_blk(blk, scratch, buf)?;
        if let Some(c) = cache {
            c.record_decode_miss(key);
        } else {
            self.block_decode_counter.fetch_add(1, Ordering::Relaxed);
        }
        match policy {
            ScanCachePolicy::Direct => {
                let arc: Arc<[K]> = Arc::from(&buf[..count]);
                if let Some(c) = cache {
                    c.insert_with_priority(key, K::wrap_decoded(&arc), DIRECT_INIT_REF)?;
                }
                Ok(RangeDecodedBlock::Cached(arc))
            }
            ScanCachePolicy::TwoHit => {
                if let Some(c) = cache {
                    if c.touch_ghost_for_admit(key)? {
                        let arc: Arc<[K]> = Arc::from(&buf[..count]);
                        c.insert_with_priority(key, K::wrap_decoded(&arc), TWO_HIT_INIT_REF)?;
                        return Ok(RangeDecodedBlock::Cached(arc));
                    }
                }
                Ok(RangeDecodedBlock::Uncached(count))
            }
            ScanCachePolicy::Bypass => Ok(RangeDecodedBlock::Uncached(count)),
        }
    }

    pub(crate) fn for_each_in_range(
        &self,
        lo: K,
        hi: K,
        mut f: impl FnMut(K),
    ) -> Result<(), StorageError> {
        if self.desc.record_count == 0 || lo > hi {
            return Ok(());
        }
        let (lo_k, hi_k) = (lo.to_k4(), hi.to_k4());
        if hi_k < self.desc.min_key || lo_k > self.desc.max_key {
            return Ok(());
        }
        let (bs, be) = find_block_span_in(&self.handle, &self.desc, K::IS_REC32, lo_k, hi_k)?;
        let mut scratch = Vec::new();
        let span = be.saturating_sub(bs).saturating_add(1);
        let policy = classify_scan_policy(span, self.handle.block_cache().map(Arc::as_ref));
        if !matches!(policy, ScanCachePolicy::Direct) {
            let mut buf = [K::default(); COLD_BLOCK_CAP];
            for blk in bs..=be {
                let loaded = self.load_block_with_policy(blk, policy, &mut scratch, &mut buf)?;
                let recs: &[K] = match &loaded {
                    RangeDecodedBlock::Cached(arc) => arc.as_ref(),
                    RangeDecodedBlock::Uncached(cnt) => &buf[..*cnt],
                };
                let pos = if blk == bs {
                    recs.partition_point(|&r| r < lo)
                } else {
                    0
                };
                for &rec in &recs[pos..] {
                    if rec > hi {
                        return Ok(());
                    }
                    f(rec);
                }
            }
            return Ok(());
        }
        for blk in bs..=be {
            let recs = self.load_block(blk, &mut scratch)?;
            let pos = if blk == bs {
                recs.partition_point(|&r| r < lo)
            } else {
                0
            };
            for &rec in &recs[pos..] {
                if rec > hi {
                    return Ok(());
                }
                f(rec);
            }
        }
        Ok(())
    }

    pub fn contains(&self, key: &K) -> Result<bool, StorageError> {
        if self.desc.record_count == 0 {
            return Ok(false);
        }
        let k = key.to_k4();
        if k < self.desc.min_key || k > self.desc.max_key {
            return Ok(false);
        }
        let blk = find_last_block_le(&self.handle, &self.desc, K::IS_REC32, k)?;
        let mut scratch = Vec::new();
        let recs = self.load_block(blk, &mut scratch)?;
        Ok(recs.binary_search(key).is_ok())
    }

    pub fn count_range(&self, lo: K, hi: K) -> Result<usize, StorageError> {
        if self.desc.record_count == 0 || lo > hi {
            return Ok(0);
        }
        let lo_k = lo.to_k4();
        let hi_k = hi.to_k4();
        if hi_k < self.desc.min_key || lo_k > self.desc.max_key {
            return Ok(0);
        }
        let (b_start, b_end) =
            find_block_span_in(&self.handle, &self.desc, K::IS_REC32, lo_k, hi_k)?;
        let mut scratch = Vec::new();
        if b_start == b_end {
            let recs = self.load_block(b_start, &mut scratch)?;
            return Ok(recs.iter().filter(|&&r| r >= lo && r <= hi).count());
        }
        let recs_s = self.load_block(b_start, &mut scratch)?;
        let mut total = recs_s.iter().filter(|&&r| r >= lo).count();
        let mid_blocks = (b_end - b_start - 1) as usize;
        total += mid_blocks * COLD_BLOCK_CAP;
        let recs_e = self.load_block(b_end, &mut scratch)?;
        total += recs_e.iter().filter(|&&r| r <= hi).count();
        Ok(total)
    }

    pub fn iter_range(&self, lo: K, hi: K, desc: bool) -> ColdRangeIter<K> {
        if self.desc.record_count == 0
            || lo > hi
            || hi.to_k4() < self.desc.min_key
            || lo.to_k4() > self.desc.max_key
        {
            return ColdRangeIter::empty();
        }
        match find_block_span_in(
            &self.handle,
            &self.desc,
            K::IS_REC32,
            lo.to_k4(),
            hi.to_k4(),
        ) {
            Ok((b_start, b_end)) => ColdRangeIter::new(self.clone(), lo, hi, desc, b_start, b_end),
            Err(e) => ColdRangeIter::failed(e),
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "view_tests.rs"]
mod tests;
