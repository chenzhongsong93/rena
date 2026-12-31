//! `#194` `RDIC v2` 零堆只读目录验证、冷查表与流式 K 路游标

#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{hash_fwd_key, hash_str_key, region_may_contain};
use crate::node::dict_cold::format::{
    block_entry_count, DictSectionKind, RdicHeader, SectionSlice, SectionTable,
};
use crate::node::dict_cold::format_v2::{
    decode_fwd_block_v2_into, decode_fwd_dir_v2, decode_str_block_v2_into, decode_str_dir_v2,
    FLAG_ALLOW_TOMBSTONES, FWD_BLOCK_CAP_V2, FWD_DIR_ENTRY_SIZE_V2, STR_BLOCK_CAP_V2,
    STR_DIR_ENTRY_SIZE_V2,
};
use crate::node::dict_cold::rdi_corrupt;
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const STREAM_CRC_BUF: usize = 64 * 1024;

pub(crate) fn validate_dir_order_and_crc_v2(
    region: &ColdRegion,
    h: &RdicHeader,
    s: &SectionTable,
    feed_section_crc: fn(
        &ColdRegion,
        SectionSlice,
        &mut crc32fast::Hasher,
    ) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut crc = crc32fast::Hasher::new();
    validate_fwd_dir_v2(
        region,
        s[DictSectionKind::FwdDir as usize],
        s[DictSectionKind::FwdData as usize],
        h.fwd_block_count,
        &mut crc,
    )?;
    feed_section_crc(region, s[DictSectionKind::FwdBloom as usize], &mut crc)?;
    validate_str_dir_v2(
        region,
        s[DictSectionKind::StrDir as usize],
        s[DictSectionKind::StrData as usize],
        h.str_block_count,
        &mut crc,
    )?;
    feed_section_crc(region, s[DictSectionKind::StrBloom as usize], &mut crc)?;
    if crc.finalize() != h.dir_crc32 {
        return Err(rdi_corrupt(
            "rdic v2 dir_crc32 mismatch (dir or bloom corrupt)",
        ));
    }
    Ok(())
}

fn validate_fwd_dir_v2(
    region: &ColdRegion,
    dir: SectionSlice,
    data: SectionSlice,
    block_count: u32,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), StorageError> {
    if block_count == 0 {
        return Ok(());
    }
    let chunk_entries = (STREAM_CRC_BUF / FWD_DIR_ENTRY_SIZE_V2).max(1);
    let mut buf = vec![0u8; chunk_entries * FWD_DIR_ENTRY_SIZE_V2];
    let mut prev: Option<[u8; 40]> = None;
    let mut expected_off = data.offset;
    let mut b_idx = 0u32;
    while b_idx < block_count {
        let take_entries = ((block_count - b_idx) as usize).min(chunk_entries);
        let take_bytes = take_entries * FWD_DIR_ENTRY_SIZE_V2;
        region.read_into(
            dir.offset + (b_idx as u64) * (FWD_DIR_ENTRY_SIZE_V2 as u64),
            &mut buf[..take_bytes],
        )?;
        hasher.update(&buf[..take_bytes]);
        for i in 0..take_entries {
            let rec = &buf[i * FWD_DIR_ENTRY_SIZE_V2..(i + 1) * FWD_DIR_ENTRY_SIZE_V2];
            let (first_k, _crc, boff, blen) = decode_fwd_dir_v2(rec);
            if boff != expected_off || blen < 4 {
                return Err(rdi_corrupt("rdic v2 fwd_dir block offset or len invalid"));
            }
            expected_off += blen as u64;
            if let Some(ref p) = prev {
                if *p >= first_k {
                    return Err(rdi_corrupt("rdic v2 fwd_dir keys not strictly sorted"));
                }
            }
            prev = Some(first_k);
        }
        b_idx += take_entries as u32;
    }
    if expected_off != data.offset + data.len {
        return Err(rdi_corrupt("rdic v2 fwd_dir end != fwd_data end"));
    }
    Ok(())
}

fn validate_str_dir_v2(
    region: &ColdRegion,
    dir: SectionSlice,
    data: SectionSlice,
    block_count: u32,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), StorageError> {
    if block_count == 0 {
        return Ok(());
    }
    let chunk_entries = (STREAM_CRC_BUF / STR_DIR_ENTRY_SIZE_V2).max(1);
    let mut buf = vec![0u8; chunk_entries * STR_DIR_ENTRY_SIZE_V2];
    let mut prev: Option<[u8; 16]> = None;
    let mut expected_off = data.offset;
    let mut b_idx = 0u32;
    while b_idx < block_count {
        let take_entries = ((block_count - b_idx) as usize).min(chunk_entries);
        let take_bytes = take_entries * STR_DIR_ENTRY_SIZE_V2;
        region.read_into(
            dir.offset + (b_idx as u64) * (STR_DIR_ENTRY_SIZE_V2 as u64),
            &mut buf[..take_bytes],
        )?;
        hasher.update(&buf[..take_bytes]);
        for i in 0..take_entries {
            let rec = &buf[i * STR_DIR_ENTRY_SIZE_V2..(i + 1) * STR_DIR_ENTRY_SIZE_V2];
            let (first_h, boff, blen, _crc) = decode_str_dir_v2(rec);
            if boff != expected_off || blen < 2 {
                return Err(rdi_corrupt("rdic v2 str_dir block offset or len invalid"));
            }
            expected_off += blen as u64;
            if let Some(ref p) = prev {
                if *p >= first_h {
                    return Err(rdi_corrupt("rdic v2 str_dir keys not strictly sorted"));
                }
            }
            prev = Some(first_h);
        }
        b_idx += take_entries as u32;
    }
    if expected_off != data.offset + data.len {
        return Err(rdi_corrupt("rdic v2 str_dir end != str_data end"));
    }
    Ok(())
}

type FwdBlockMatchV2 = (u32, [u8; 40], u32, u64, usize);

fn find_last_fwd_block_le_v2(
    region: &ColdRegion,
    dir: SectionSlice,
    block_count: u32,
    target: &[u8; 40],
    scratch: &mut Vec<u8>,
) -> Result<Option<FwdBlockMatchV2>, StorageError> {
    if block_count == 0 {
        return Ok(None);
    }
    let first = region.read_slice_or(dir.offset, FWD_DIR_ENTRY_SIZE_V2, scratch)?;
    let first_dec = decode_fwd_dir_v2(first);
    if &first_dec.0 > target {
        return Ok(None);
    }
    let (mut lo, mut hi) = (0u32, block_count - 1);
    let mut best = (0u32, first_dec.0, first_dec.1, first_dec.2, first_dec.3);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let rec = region.read_slice_or(
            dir.offset + (mid as u64) * (FWD_DIR_ENTRY_SIZE_V2 as u64),
            FWD_DIR_ENTRY_SIZE_V2,
            scratch,
        )?;
        let dec = decode_fwd_dir_v2(rec);
        if &dec.0 <= target {
            best = (mid, dec.0, dec.1, dec.2, dec.3);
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

type StrBlockMatchV2 = (u32, [u8; 16], u64, usize, u32);

fn find_last_str_block_le_v2(
    region: &ColdRegion,
    dir: SectionSlice,
    block_count: u32,
    target: &[u8; 16],
    scratch: &mut Vec<u8>,
) -> Result<Option<StrBlockMatchV2>, StorageError> {
    if block_count == 0 {
        return Ok(None);
    }
    let first = region.read_slice_or(dir.offset, STR_DIR_ENTRY_SIZE_V2, scratch)?;
    let first_dec = decode_str_dir_v2(first);
    if &first_dec.0 > target {
        return Ok(None);
    }
    let (mut lo, mut hi) = (0u32, block_count - 1);
    let mut best = (0u32, first_dec.0, first_dec.1, first_dec.2, first_dec.3);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let rec = region.read_slice_or(
            dir.offset + (mid as u64) * (STR_DIR_ENTRY_SIZE_V2 as u64),
            STR_DIR_ENTRY_SIZE_V2,
            scratch,
        )?;
        let dec = decode_str_dir_v2(rec);
        if &dec.0 <= target {
            best = (mid, dec.0, dec.1, dec.2, dec.3);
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

pub(crate) fn lookup_forward_v2(
    region: &ColdRegion,
    h: &RdicHeader,
    s: &SectionTable,
    enc: &[u8; 40],
    bloom_rejects: &Arc<AtomicU64>,
    block_reads: &Arc<AtomicU64>,
) -> Result<Option<TermId>, StorageError> {
    if h.fwd_count == 0 {
        return Ok(None);
    }
    let (lo, hi) = hash_fwd_key(enc);
    let mut scratch = Vec::new();
    let bloom_sec = s[DictSectionKind::FwdBloom as usize];
    if !region_may_contain(
        region,
        bloom_sec.offset,
        h.fwd_bloom_blocks,
        lo,
        hi,
        &mut scratch,
    )? {
        bloom_rejects.fetch_add(1, Ordering::Relaxed);
        return Ok(None);
    }
    let dir_sec = s[DictSectionKind::FwdDir as usize];
    let Some((bidx, first_k, expected_crc, boff, blen)) =
        find_last_fwd_block_le_v2(region, dir_sec, h.fwd_block_count, enc, &mut scratch)?
    else {
        return Ok(None);
    };
    let data_sec = s[DictSectionKind::FwdData as usize];
    if boff < data_sec.offset || boff + (blen as u64) > data_sec.offset + data_sec.len {
        return Err(rdi_corrupt("rdic v2 fwd block bounds outside FwdData"));
    }
    let block = region.read_slice_or(boff, blen, &mut scratch)?;
    block_reads.fetch_add(1, Ordering::Relaxed);
    if crc32fast::hash(block) != expected_crc {
        return Err(rdi_corrupt("rdic v2 fwd block crc32 mismatch"));
    }
    let count = block_entry_count(h.fwd_count, bidx, FWD_BLOCK_CAP_V2);
    let allow_tombstones = (h.flags & FLAG_ALLOW_TOMBSTONES) != 0;
    let mut recs = Vec::with_capacity(count);
    decode_fwd_block_v2_into(block, count, Some(&first_k), allow_tombstones, &mut recs)?;
    Ok(recs
        .binary_search_by_key(enc, |r| r.0)
        .ok()
        .map(|i| recs[i].1))
}

pub(crate) fn lookup_str_index_v2(
    region: &ColdRegion,
    h: &RdicHeader,
    s: &SectionTable,
    hash: u128,
    bloom_rejects: &Arc<AtomicU64>,
    block_reads: &Arc<AtomicU64>,
) -> Result<Option<StrLoc>, StorageError> {
    if h.str_count == 0 {
        return Ok(None);
    }
    let (lo, hi) = hash_str_key(hash);
    let mut scratch = Vec::new();
    let bloom_sec = s[DictSectionKind::StrBloom as usize];
    if !region_may_contain(
        region,
        bloom_sec.offset,
        h.str_bloom_blocks,
        lo,
        hi,
        &mut scratch,
    )? {
        bloom_rejects.fetch_add(1, Ordering::Relaxed);
        return Ok(None);
    }
    let key_be = hash.to_be_bytes();
    let dir_sec = s[DictSectionKind::StrDir as usize];
    let Some((bidx, first_h, boff, blen, expected_crc)) =
        find_last_str_block_le_v2(region, dir_sec, h.str_block_count, &key_be, &mut scratch)?
    else {
        return Ok(None);
    };
    let data_sec = s[DictSectionKind::StrData as usize];
    if boff < data_sec.offset || boff + (blen as u64) > data_sec.offset + data_sec.len {
        return Err(rdi_corrupt("rdic v2 str block bounds outside StrData"));
    }
    let block = region.read_slice_or(boff, blen, &mut scratch)?;
    block_reads.fetch_add(1, Ordering::Relaxed);
    if crc32fast::hash(block) != expected_crc {
        return Err(rdi_corrupt("rdic v2 str block crc32 mismatch"));
    }
    let count = block_entry_count(h.str_count, bidx, STR_BLOCK_CAP_V2);
    let mut recs = Vec::with_capacity(count);
    decode_str_block_v2_into(block, count, Some(&first_h), &mut recs)?;
    Ok(recs
        .binary_search_by_key(&key_be, |r| r.0.to_be_bytes())
        .ok()
        .map(|i| recs[i].1))
}

pub(crate) struct FwdRunCursorV2 {
    handle: Arc<ColdSegmentHandle>,
    dir_sec: SectionSlice,
    total_count: u64,
    block_count: u32,
    allow_tombstones: bool,
    cur_block: u32,
    cur_idx: usize,
    recs: Vec<([u8; 40], TermId)>,
    raw_buf: Vec<u8>,
}

impl FwdRunCursorV2 {
    pub(crate) fn new(
        handle: Arc<ColdSegmentHandle>,
        dir_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
        allow_tombstones: bool,
    ) -> Result<Self, StorageError> {
        let mut s = Self {
            handle,
            dir_sec,
            total_count,
            block_count,
            allow_tombstones,
            cur_block: 0,
            cur_idx: 0,
            recs: Vec::with_capacity(FWD_BLOCK_CAP_V2),
            raw_buf: Vec::with_capacity(4096),
        };
        if s.block_count > 0 {
            s.load_block(0)?;
        }
        Ok(s)
    }

    fn load_block(&mut self, blk: u32) -> Result<(), StorageError> {
        let reg = self.handle.region()?;
        let mut dent = [0u8; FWD_DIR_ENTRY_SIZE_V2];
        reg.read_into(
            self.dir_sec.offset + (blk as u64) * (FWD_DIR_ENTRY_SIZE_V2 as u64),
            &mut dent,
        )?;
        let (first_k, exp_crc, boff, blen) = decode_fwd_dir_v2(&dent);
        self.raw_buf.resize(blen, 0);
        reg.read_into(boff, &mut self.raw_buf)?;
        if crc32fast::hash(&self.raw_buf) != exp_crc {
            return Err(rdi_corrupt("rdic v2 cursor fwd block crc32 mismatch"));
        }
        let cnt = block_entry_count(self.total_count, blk, FWD_BLOCK_CAP_V2);
        decode_fwd_block_v2_into(
            &self.raw_buf,
            cnt,
            Some(&first_k),
            self.allow_tombstones,
            &mut self.recs,
        )?;
        self.cur_block = blk;
        self.cur_idx = 0;
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<([u8; 40], TermId)>, StorageError> {
        while self.cur_block < self.block_count {
            if self.cur_idx < self.recs.len() {
                let item = self.recs[self.cur_idx];
                self.cur_idx += 1;
                return Ok(Some(item));
            }
            let nxt = self.cur_block + 1;
            if nxt >= self.block_count {
                self.cur_block = nxt;
                break;
            }
            self.load_block(nxt)?;
        }
        Ok(None)
    }
}

pub(crate) struct StrRunCursorV2 {
    handle: Arc<ColdSegmentHandle>,
    dir_sec: SectionSlice,
    total_count: u64,
    block_count: u32,
    cur_block: u32,
    cur_idx: usize,
    recs: Vec<(u128, StrLoc)>,
    raw_buf: Vec<u8>,
}

impl StrRunCursorV2 {
    pub(crate) fn new(
        handle: Arc<ColdSegmentHandle>,
        dir_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
    ) -> Result<Self, StorageError> {
        let mut s = Self {
            handle,
            dir_sec,
            total_count,
            block_count,
            cur_block: 0,
            cur_idx: 0,
            recs: Vec::with_capacity(STR_BLOCK_CAP_V2),
            raw_buf: Vec::with_capacity(4096),
        };
        if s.block_count > 0 {
            s.load_block(0)?;
        }
        Ok(s)
    }

    fn load_block(&mut self, blk: u32) -> Result<(), StorageError> {
        let reg = self.handle.region()?;
        let mut dent = [0u8; STR_DIR_ENTRY_SIZE_V2];
        reg.read_into(
            self.dir_sec.offset + (blk as u64) * (STR_DIR_ENTRY_SIZE_V2 as u64),
            &mut dent,
        )?;
        let (first_h, boff, blen, exp_crc) = decode_str_dir_v2(&dent);
        self.raw_buf.resize(blen, 0);
        reg.read_into(boff, &mut self.raw_buf)?;
        if crc32fast::hash(&self.raw_buf) != exp_crc {
            return Err(rdi_corrupt("rdic v2 cursor str block crc32 mismatch"));
        }
        let cnt = block_entry_count(self.total_count, blk, STR_BLOCK_CAP_V2);
        decode_str_block_v2_into(&self.raw_buf, cnt, Some(&first_h), &mut self.recs)?;
        self.cur_block = blk;
        self.cur_idx = 0;
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<(u128, StrLoc)>, StorageError> {
        while self.cur_block < self.block_count {
            if self.cur_idx < self.recs.len() {
                let item = self.recs[self.cur_idx];
                self.cur_idx += 1;
                return Ok(Some(item));
            }
            let nxt = self.cur_block + 1;
            if nxt >= self.block_count {
                self.cur_block = nxt;
                break;
            }
            self.load_block(nxt)?;
        }
        Ok(None)
    }
}
