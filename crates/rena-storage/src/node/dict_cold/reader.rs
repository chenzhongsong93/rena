#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#191` `RDIC v1` 零堆只读视图与 K 路归并游标

use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{hash_fwd_key, hash_str_key, region_may_contain};
use crate::node::dict_cold::format::{
    block_byte_size, block_entry_count, compute_block_crc32, read_and_validate_rdic_meta_versioned,
    DictSectionKind, RdicHeader, SectionSlice, SectionTable, BLOCK_HEADER_SIZE,
    FLAG_CHECKPOINT_BOUND, FWD_BLOCK_CAP, FWD_DIR_ENTRY_SIZE, FWD_FULL_BLOCK_BYTES, FWD_REC_SIZE,
    STR_BLOCK_CAP, STR_DIR_ENTRY_SIZE, STR_FULL_BLOCK_BYTES, STR_REC_SIZE,
};
use crate::node::dict_cold::format_v2::{
    FLAG_ALLOW_TOMBSTONES, FLAG_V8_OMIT_STR_INDEX, RDIC_VERSION_V2,
};
use crate::node::dict_cold::reader_v2::{
    lookup_forward_v2, lookup_str_index_v2, validate_dir_order_and_crc_v2,
};
use crate::node::dict_cold::{rdi_corrupt, DICT_TOMBSTONE_SENTINEL};
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub use super::cursor::FwdRunCursor;
pub(crate) use super::cursor::StrRunCursor;

const STREAM_CRC_BUF: usize = 64 * 1024;

pub struct FrozenDictRun {
    pub handle: Arc<ColdSegmentHandle>,
    pub version: u16,
    pub header: RdicHeader,
    pub sections: SectionTable,
    pub bloom_rejects: Arc<AtomicU64>,
    pub block_reads: Arc<AtomicU64>,
}

impl FrozenDictRun {
    pub fn open_from_handle(
        handle: Arc<ColdSegmentHandle>,
        bloom_rejects: Arc<AtomicU64>,
        block_reads: Arc<AtomicU64>,
    ) -> Result<Self, StorageError> {
        let region = handle.region()?;
        let (header, sections, version) = read_and_validate_rdic_meta_versioned(region)?;
        if version == RDIC_VERSION_V2 {
            validate_dir_order_and_crc_v2(region, &header, &sections, feed_section_crc)?;
        } else {
            validate_dir_order_and_crc(region, &header, &sections)?;
        }
        Ok(Self {
            handle,
            version,
            header,
            sections,
            bloom_rejects,
            block_reads,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub fn open_file(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
        is_checkpoint_bound: bool,
        super_gen: u64,
        seq: u64,
        retire_on_drop: bool,
        bloom_rejects: Arc<AtomicU64>,
        block_reads: Arc<AtomicU64>,
    ) -> Result<Self, StorageError> {
        let region = ColdRegion::open(path, mode, cache_max_bytes)?;
        let file_bytes = region.len();
        let handle = Arc::new(ColdSegmentHandle::new(
            path.to_path_buf(),
            region,
            file_bytes,
            is_checkpoint_bound,
            super_gen,
            seq,
            retire_on_drop,
        ));
        Self::open_from_handle(handle, bloom_rejects, block_reads)
    }

    #[inline]
    pub fn omits_str_index(&self) -> bool {
        self.version == RDIC_VERSION_V2 && (self.header.flags & FLAG_V8_OMIT_STR_INDEX) != 0
    }

    pub fn lookup_forward(&self, enc: &[u8; 40]) -> Result<Option<TermId>, StorageError> {
        if self.version == RDIC_VERSION_V2 {
            return lookup_forward_v2(
                self.handle.region()?,
                &self.header,
                &self.sections,
                enc,
                &self.bloom_rejects,
                &self.block_reads,
            );
        }
        if self.header.fwd_count == 0 {
            return Ok(None);
        }
        let region = self.handle.region()?;
        let (lo, hi) = hash_fwd_key(enc);
        let mut scratch = Vec::new();
        let bloom_sec = self.sections[DictSectionKind::FwdBloom as usize];
        if !region_may_contain(
            region,
            bloom_sec.offset,
            self.header.fwd_bloom_blocks,
            lo,
            hi,
            &mut scratch,
        )? {
            self.bloom_rejects.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let dir_sec = self.sections[DictSectionKind::FwdDir as usize];
        let Some((block_idx, expected_first, block_off)) = find_last_fwd_block_le(
            region,
            dir_sec,
            self.header.fwd_block_count,
            enc,
            &mut scratch,
        )?
        else {
            return Ok(None);
        };
        let expected_off = self.sections[DictSectionKind::FwdData as usize]
            .offset
            .checked_add((block_idx as u64) * (FWD_FULL_BLOCK_BYTES as u64))
            .ok_or_else(|| rdi_corrupt("fwd block_off overflow"))?;
        if block_off != expected_off {
            return Err(rdi_corrupt("fwd dir block_off mismatch"));
        }
        let count = block_entry_count(self.header.fwd_count, block_idx, FWD_BLOCK_CAP);
        let block_bytes = block_byte_size(count, FWD_REC_SIZE);
        let block = region.read_slice_or(block_off, block_bytes, &mut scratch)?;
        self.block_reads.fetch_add(1, Ordering::Relaxed);
        let chk_bound = (self.header.flags & FLAG_CHECKPOINT_BOUND) != 0;
        validate_fwd_block(block, count, Some(&expected_first), chk_bound)?;
        let body = &block[BLOCK_HEADER_SIZE..];
        let mut lo_i = 0usize;
        let mut hi_i = count;
        while lo_i < hi_i {
            let mid = lo_i + (hi_i - lo_i) / 2;
            let off = mid * FWD_REC_SIZE;
            let k: &[u8; 40] = body[off..off + 40].try_into().unwrap();
            match k.cmp(enc) {
                std::cmp::Ordering::Less => lo_i = mid + 1,
                std::cmp::Ordering::Greater => hi_i = mid,
                std::cmp::Ordering::Equal => {
                    let val = u64::from_le_bytes(body[off + 40..off + 48].try_into().unwrap());
                    return Ok(Some(val));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn lookup_str_index(&self, hash: u128) -> Result<Option<StrLoc>, StorageError> {
        if self.version == RDIC_VERSION_V2 {
            return lookup_str_index_v2(
                self.handle.region()?,
                &self.header,
                &self.sections,
                hash,
                &self.bloom_rejects,
                &self.block_reads,
            );
        }
        if self.header.str_count == 0 {
            return Ok(None);
        }
        let region = self.handle.region()?;
        let (lo, hi) = hash_str_key(hash);
        let mut scratch = Vec::new();
        let bloom_sec = self.sections[DictSectionKind::StrBloom as usize];
        if !region_may_contain(
            region,
            bloom_sec.offset,
            self.header.str_bloom_blocks,
            lo,
            hi,
            &mut scratch,
        )? {
            self.bloom_rejects.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let key_be = hash.to_be_bytes();
        let dir_sec = self.sections[DictSectionKind::StrDir as usize];
        let Some((block_idx, expected_first, block_off)) = find_last_str_block_le(
            region,
            dir_sec,
            self.header.str_block_count,
            &key_be,
            &mut scratch,
        )?
        else {
            return Ok(None);
        };
        let expected_off = self.sections[DictSectionKind::StrData as usize]
            .offset
            .checked_add((block_idx as u64) * (STR_FULL_BLOCK_BYTES as u64))
            .ok_or_else(|| rdi_corrupt("str block_off overflow"))?;
        if block_off != expected_off {
            return Err(rdi_corrupt("str dir block_off mismatch"));
        }
        let count = block_entry_count(self.header.str_count, block_idx, STR_BLOCK_CAP);
        let block_bytes = block_byte_size(count, STR_REC_SIZE);
        let block = region.read_slice_or(block_off, block_bytes, &mut scratch)?;
        self.block_reads.fetch_add(1, Ordering::Relaxed);
        validate_str_block(block, count, Some(&expected_first))?;
        let body = &block[BLOCK_HEADER_SIZE..];
        let mut lo_i = 0usize;
        let mut hi_i = count;
        while lo_i < hi_i {
            let mid = lo_i + (hi_i - lo_i) / 2;
            let off = mid * STR_REC_SIZE;
            let k: &[u8; 16] = body[off..off + 16].try_into().unwrap();
            match k.cmp(&key_be) {
                std::cmp::Ordering::Less => lo_i = mid + 1,
                std::cmp::Ordering::Greater => hi_i = mid,
                std::cmp::Ordering::Equal => {
                    let offset = u64::from_le_bytes(body[off + 16..off + 24].try_into().unwrap());
                    let len = u32::from_le_bytes(body[off + 24..off + 28].try_into().unwrap());
                    return Ok(Some(StrLoc { offset, len }));
                }
            }
        }
        Ok(None)
    }

    /// 仅探测冷段 `str_index` 是否命中及校验其所属块 CRC32（不暴露内部 `StrLoc` 类型）
    #[doc(hidden)]
    pub fn probe_str_index_hit(&self, hash: u128) -> Result<bool, StorageError> {
        Ok(self.lookup_str_index(hash)?.is_some())
    }

    pub fn fwd_cursor(&self) -> Result<FwdRunCursor, StorageError> {
        if self.version == RDIC_VERSION_V2 {
            let allow_tombstones = (self.header.flags & FLAG_ALLOW_TOMBSTONES) != 0;
            return FwdRunCursor::new_v2(
                Arc::clone(&self.handle),
                self.sections[DictSectionKind::FwdDir as usize],
                self.header.fwd_count,
                self.header.fwd_block_count,
                allow_tombstones,
            );
        }
        let chk = (self.header.flags & FLAG_CHECKPOINT_BOUND) != 0;
        FwdRunCursor::new_v1(
            Arc::clone(&self.handle),
            self.sections[DictSectionKind::FwdData as usize],
            self.header.fwd_count,
            self.header.fwd_block_count,
            chk,
        )
    }

    pub(crate) fn str_cursor(&self) -> Result<StrRunCursor, StorageError> {
        if self.version == RDIC_VERSION_V2 {
            return StrRunCursor::new_v2(
                Arc::clone(&self.handle),
                self.sections[DictSectionKind::StrDir as usize],
                self.header.str_count,
                self.header.str_block_count,
            );
        }
        StrRunCursor::new_v1(
            Arc::clone(&self.handle),
            self.sections[DictSectionKind::StrData as usize],
            self.header.str_count,
            self.header.str_block_count,
        )
    }
}

fn validate_dir_order_and_crc(
    region: &ColdRegion,
    h: &RdicHeader,
    s: &SectionTable,
) -> Result<(), StorageError> {
    let mut crc = crc32fast::Hasher::new();
    let fwd_data_off = s[DictSectionKind::FwdData as usize].offset;
    let fwd_dir_sec = s[DictSectionKind::FwdDir as usize];
    validate_dir_stream::<40, FWD_DIR_ENTRY_SIZE>(
        region,
        fwd_dir_sec,
        h.fwd_block_count,
        fwd_data_off,
        FWD_FULL_BLOCK_BYTES as u64,
        &mut crc,
    )?;
    feed_section_crc(region, s[DictSectionKind::FwdBloom as usize], &mut crc)?;
    let str_data_off = s[DictSectionKind::StrData as usize].offset;
    let str_dir_sec = s[DictSectionKind::StrDir as usize];
    validate_dir_stream::<16, STR_DIR_ENTRY_SIZE>(
        region,
        str_dir_sec,
        h.str_block_count,
        str_data_off,
        STR_FULL_BLOCK_BYTES as u64,
        &mut crc,
    )?;
    feed_section_crc(region, s[DictSectionKind::StrBloom as usize], &mut crc)?;
    if crc.finalize() != h.dir_crc32 {
        return Err(rdi_corrupt(
            "rdic dir_crc32 mismatch (dir or bloom corrupt)",
        ));
    }
    Ok(())
}

pub(super) fn feed_section_crc(
    region: &ColdRegion,
    sec: SectionSlice,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), StorageError> {
    let mut buf = [0u8; STREAM_CRC_BUF];
    let mut done = 0u64;
    while done < sec.len {
        let take = ((sec.len - done) as usize).min(STREAM_CRC_BUF);
        region.read_into(sec.offset + done, &mut buf[..take])?;
        hasher.update(&buf[..take]);
        done += take as u64;
    }
    Ok(())
}

fn validate_dir_stream<const K: usize, const E: usize>(
    region: &ColdRegion,
    sec: SectionSlice,
    block_count: u32,
    data_off: u64,
    stride: u64,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), StorageError> {
    if block_count == 0 {
        return Ok(());
    }
    let chunk_entries = (STREAM_CRC_BUF / E).max(1);
    let mut buf = vec![0u8; chunk_entries * E];
    let mut prev: Option<[u8; K]> = None;
    let mut b_idx = 0u32;
    while b_idx < block_count {
        let take_entries = ((block_count - b_idx) as usize).min(chunk_entries);
        let take_bytes = take_entries * E;
        let off = sec.offset + (b_idx as u64) * (E as u64);
        region.read_into(off, &mut buf[..take_bytes])?;
        hasher.update(&buf[..take_bytes]);
        for i in 0..take_entries {
            let rec = &buf[i * E..(i + 1) * E];
            let key: [u8; K] = rec[..K].try_into().unwrap();
            let blk_off = u64::from_le_bytes(rec[K..K + 8].try_into().unwrap());
            let expected_off = data_off + (u64::from(b_idx) + i as u64) * stride;
            if blk_off != expected_off {
                return Err(rdi_corrupt("rdic directory block_off stride mismatch"));
            }
            if let Some(ref p) = prev {
                if *p >= key {
                    return Err(rdi_corrupt("rdic directory keys not strictly ascending"));
                }
            }
            prev = Some(key);
        }
        b_idx += take_entries as u32;
    }
    Ok(())
}

fn find_last_fwd_block_le(
    region: &ColdRegion,
    dir: SectionSlice,
    block_count: u32,
    target: &[u8; 40],
    scratch: &mut Vec<u8>,
) -> Result<Option<(u32, [u8; 40], u64)>, StorageError> {
    if block_count == 0 {
        return Ok(None);
    }
    let first = region.read_slice_or(dir.offset, FWD_DIR_ENTRY_SIZE, scratch)?;
    let first_k: [u8; 40] = first[..40].try_into().unwrap();
    if &first_k > target {
        return Ok(None);
    }
    let mut lo = 0u32;
    let mut hi = block_count - 1;
    let mut best = (
        0u32,
        first_k,
        u64::from_le_bytes(first[40..48].try_into().unwrap()),
    );
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let rec = region.read_slice_or(
            dir.offset + (mid as u64) * (FWD_DIR_ENTRY_SIZE as u64),
            FWD_DIR_ENTRY_SIZE,
            scratch,
        )?;
        let mk: [u8; 40] = rec[..40].try_into().unwrap();
        if &mk <= target {
            best = (mid, mk, u64::from_le_bytes(rec[40..48].try_into().unwrap()));
            if mid == u32::MAX {
                break;
            }
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    Ok(Some(best))
}

fn find_last_str_block_le(
    region: &ColdRegion,
    dir: SectionSlice,
    block_count: u32,
    target: &[u8; 16],
    scratch: &mut Vec<u8>,
) -> Result<Option<(u32, [u8; 16], u64)>, StorageError> {
    if block_count == 0 {
        return Ok(None);
    }
    let first = region.read_slice_or(dir.offset, STR_DIR_ENTRY_SIZE, scratch)?;
    let first_k: [u8; 16] = first[..16].try_into().unwrap();
    if &first_k > target {
        return Ok(None);
    }
    let mut lo = 0u32;
    let mut hi = block_count - 1;
    let mut best = (
        0u32,
        first_k,
        u64::from_le_bytes(first[16..24].try_into().unwrap()),
    );
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let rec = region.read_slice_or(
            dir.offset + (mid as u64) * (STR_DIR_ENTRY_SIZE as u64),
            STR_DIR_ENTRY_SIZE,
            scratch,
        )?;
        let mk: [u8; 16] = rec[..16].try_into().unwrap();
        if &mk <= target {
            best = (mid, mk, u64::from_le_bytes(rec[16..24].try_into().unwrap()));
            if mid == u32::MAX {
                break;
            }
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    Ok(Some(best))
}

fn validate_block_header_and_crc(
    block: &[u8],
    expected_count: usize,
    rec_size: usize,
) -> Result<(), StorageError> {
    let expected_len = BLOCK_HEADER_SIZE + expected_count * rec_size;
    if block.len() != expected_len {
        return Err(rdi_corrupt("rdic block slice len mismatch"));
    }
    let count = u16::from_le_bytes(block[0..2].try_into().unwrap()) as usize;
    let reserved = u16::from_le_bytes(block[2..4].try_into().unwrap());
    let block_crc = u32::from_le_bytes(block[4..8].try_into().unwrap());
    let reserved2 = &block[8..16];
    if count != expected_count || reserved != 0 || reserved2 != [0u8; 8] {
        return Err(rdi_corrupt(format!(
            "rdic block header invalid: count={count} exp={expected_count} res={reserved}"
        )));
    }
    let calc = compute_block_crc32(&block[0..4], reserved2, &block[BLOCK_HEADER_SIZE..]);
    if calc != block_crc {
        return Err(rdi_corrupt("rdic block crc32 mismatch"));
    }
    Ok(())
}

pub(super) fn validate_fwd_block(
    block: &[u8],
    expected_count: usize,
    expected_first: Option<&[u8; 40]>,
    checkpoint_bound: bool,
) -> Result<(), StorageError> {
    validate_block_header_and_crc(block, expected_count, FWD_REC_SIZE)?;
    let body = &block[BLOCK_HEADER_SIZE..];
    if let Some(ef) = expected_first {
        if &body[..40] != ef {
            return Err(rdi_corrupt("fwd block first key != dir entry"));
        }
    }
    let mut prev: Option<&[u8]> = None;
    for chunk in body.chunks_exact(FWD_REC_SIZE) {
        let key = &chunk[..40];
        let val = u64::from_le_bytes(chunk[40..48].try_into().unwrap());
        if checkpoint_bound && val == DICT_TOMBSTONE_SENTINEL {
            return Err(rdi_corrupt("checkpoint fwd block contains sentinel 0"));
        }
        if let Some(p) = prev {
            if p >= key {
                return Err(rdi_corrupt("fwd block keys not strictly sorted"));
            }
        }
        prev = Some(key);
    }
    Ok(())
}

pub(super) fn validate_str_block(
    block: &[u8],
    expected_count: usize,
    expected_first: Option<&[u8; 16]>,
) -> Result<(), StorageError> {
    validate_block_header_and_crc(block, expected_count, STR_REC_SIZE)?;
    let body = &block[BLOCK_HEADER_SIZE..];
    if let Some(ef) = expected_first {
        if &body[..16] != ef {
            return Err(rdi_corrupt("str block first hash != dir entry"));
        }
    }
    let mut prev: Option<&[u8]> = None;
    for chunk in body.chunks_exact(STR_REC_SIZE) {
        let key = &chunk[..16];
        if let Some(p) = prev {
            if p >= key {
                return Err(rdi_corrupt("str block keys not strictly sorted"));
            }
        }
        prev = Some(key);
    }
    Ok(())
}
