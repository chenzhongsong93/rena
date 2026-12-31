#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` `RDS v1` 二进制格式常量、元信息/块校验与条带流式写盘实现

#[cfg(not(target_arch = "wasm32"))]
use crate::cold::page_hint::{advise_file_dontneed_if_large, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES};
use crate::cold::region::ColdRegion;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{
    bloom_probe_positions, compute_bloom_block_count, hash_u64_key, insert_into_block,
    BLOOM_BLOCK_BYTES,
};
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{File, OpenOptions};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const RDS_MAGIC: [u8; 4] = *b"RDS1";
pub const RDS_END_MAGIC: [u8; 8] = *b"RDS1END!";
pub const RDS_VERSION: u16 = 1;
pub const RDS_FLAG_CHECKPOINT_BOUND: u16 = 1;
/// `#194` v8 无 `vertex_offset.dat` 稠密主语标示位（要求 `vot_pages == 0 && vot_digest == 0`）
pub const RDS_FLAG_V8_NO_VOT: u16 = 0x0002;
pub const RDS_HEADER_SIZE: usize = 96;
pub const RDS_FOOTER_SIZE: usize = 24;
pub const RDS_DIR_ENTRY_SIZE: usize = 24; // first_s(8)+last_s(8)+block_off(8)
pub const RDS_BLOCK_HDR_SIZE: usize = 16;
pub const RDS_BLOCK_CAP: usize = 510; // 16 + 510*8 = 4096B (exact 4 KiB page)
const IO_BUF: usize = 64 * 1024;
const MAX_BLOOM_STRIP_BLOCKS: u32 = (8 * 1024 * 1024) / (BLOOM_BLOCK_BYTES as u32);

#[derive(Clone, Copy, Debug)]
pub struct RdsHeader {
    pub flags: u16,
    pub tenant: u32,
    pub super_gen: u64,
    pub vot_pages: u32,
    pub vot_digest: u64,
    pub subject_count: u64,
    pub block_count: u32,
    pub bloom_blocks: u32,
    pub bloom_off: u64,
    pub dir_off: u64,
}

#[cfg(not(target_arch = "wasm32"))]
struct SpoolGuard(Option<PathBuf>);
#[cfg(not(target_arch = "wasm32"))]
impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[inline]
pub(crate) fn rds_corrupt(msg: &'static str) -> StorageError {
    StorageError::IfaMigration(format!("RDS_CORRUPT: {msg}"))
}
#[inline]
pub(crate) fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
#[inline]
pub(crate) fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

pub(crate) fn decode_subject_block(blk: &[u8], want_cnt: usize) -> Result<Vec<u64>, StorageError> {
    if blk.len() != RDS_BLOCK_HDR_SIZE + want_cnt * 8
        || u32_at(blk, 0) as usize != want_cnt
        || u64_at(blk, 8) != 0
    {
        return Err(rds_corrupt("block header mismatch"));
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&blk[0..4]);
    h.update(&blk[8..16]);
    h.update(&blk[RDS_BLOCK_HDR_SIZE..]);
    if h.finalize() != u32_at(blk, 4) {
        return Err(rds_corrupt("block CRC32 mismatch"));
    }
    let mut out = Vec::with_capacity(want_cnt);
    let mut prev = 0u64;
    for c in blk[RDS_BLOCK_HDR_SIZE..].chunks_exact(8) {
        let s = u64_at(c, 0);
        if s == 0 || s <= prev {
            return Err(rds_corrupt("non-ascending subject in RDS block"));
        }
        prev = s;
        out.push(s);
    }
    Ok(out)
}

pub(crate) fn validate_meta(region: &ColdRegion) -> Result<RdsHeader, StorageError> {
    if region.len() < (RDS_HEADER_SIZE + RDS_FOOTER_SIZE) as u64 {
        return Err(rds_corrupt("file truncated"));
    }
    let mut scratch = Vec::new();
    let hb = region.read_slice_or(0, RDS_HEADER_SIZE, &mut scratch)?;
    let flags = u16::from_le_bytes(hb[6..8].try_into().unwrap());
    if hb[0..4] != RDS_MAGIC
        || u16::from_le_bytes(hb[4..6].try_into().unwrap()) != RDS_VERSION
        || (flags & !(RDS_FLAG_CHECKPOINT_BOUND | RDS_FLAG_V8_NO_VOT)) != 0
        || u32_at(hb, 12) != 0
        || u32_at(hb, 28) != 0
        || crc32fast::hash(&hb[0..92]) != u32_at(hb, 92)
    {
        return Err(rds_corrupt("invalid RDS header"));
    }
    let (tenant, super_gen, vot_pages) = (u32_at(hb, 8), u64_at(hb, 16), u32_at(hb, 24));
    let (vot_digest, subject_count) = (u64_at(hb, 32), u64_at(hb, 40));
    if (flags & RDS_FLAG_V8_NO_VOT) != 0 && (vot_pages != 0 || vot_digest != 0) {
        return Err(rds_corrupt(
            "RDS_FLAG_V8_NO_VOT requires vot_pages == 0 and vot_digest == 0",
        ));
    }
    let (block_count, bloom_blocks) = (u32_at(hb, 48), u32_at(hb, 52));
    let (bloom_off, dir_off, data_off, data_len, dir_crc32) = (
        u64_at(hb, 56),
        u64_at(hb, 64),
        u64_at(hb, 72),
        u64_at(hb, 80),
        u32_at(hb, 88),
    );
    let exp_blocks = subject_count.div_ceil(RDS_BLOCK_CAP as u64);
    let exp_bloom = compute_bloom_block_count(subject_count)?;
    let dir_len = exp_blocks * RDS_DIR_ENTRY_SIZE as u64;
    let bloom_len = u64::from(bloom_blocks) * BLOOM_BLOCK_BYTES as u64;
    if u64::from(block_count) != exp_blocks
        || bloom_blocks != exp_bloom
        || data_off != RDS_HEADER_SIZE as u64
        || bloom_off != data_off + data_len
        || dir_off != bloom_off + bloom_len
        || dir_off + dir_len + RDS_FOOTER_SIZE as u64 != region.len()
    {
        return Err(rds_corrupt("section geometry mismatch"));
    }
    let footer = region.read_slice_or(dir_off + dir_len, RDS_FOOTER_SIZE, &mut scratch)?;
    if u64_at(footer, 0) != region.len()
        || u64_at(footer, 8) != subject_count
        || footer[16..24] != RDS_END_MAGIC
    {
        return Err(rds_corrupt("footer mismatch"));
    }
    let mut all_crc = crc32fast::Hasher::new();
    let (mut rem2, mut off2) = (bloom_len, bloom_off);
    while rem2 > 0 {
        let take = (rem2 as usize).min(IO_BUF);
        all_crc.update(region.read_slice_or(off2, take, &mut scratch)?);
        rem2 -= take as u64;
        off2 += take as u64;
    }
    let (mut rem3, mut off3, mut prev_l) = (dir_len, dir_off, 0u64);
    while rem3 > 0 {
        let take = (rem3 as usize).min(IO_BUF - (IO_BUF % RDS_DIR_ENTRY_SIZE));
        let sl = region.read_slice_or(off3, take, &mut scratch)?;
        all_crc.update(sl);
        for d in sl.chunks_exact(RDS_DIR_ENTRY_SIZE) {
            let (first, last) = (u64_at(d, 0), u64_at(d, 8));
            if first == 0 || first > last || first <= prev_l {
                return Err(rds_corrupt("directory subject order invalid"));
            }
            prev_l = last;
        }
        rem3 -= take as u64;
        off3 += take as u64;
    }
    if all_crc.finalize() != dir_crc32 {
        return Err(rds_corrupt("bloom/dir CRC32 mismatch"));
    }
    Ok(RdsHeader {
        flags,
        tenant,
        super_gen,
        vot_pages,
        vot_digest,
        subject_count,
        block_count,
        bloom_blocks,
        bloom_off,
        dir_off,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn flush_rds_blk(
    out: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    cursor: &mut u64,
    blk: &[u64],
) -> Result<(), StorageError> {
    let boff = *cursor;
    let mut body = Vec::with_capacity(blk.len() * 8);
    for &s in blk {
        body.extend_from_slice(&s.to_le_bytes());
    }
    let mut hdr = [0u8; RDS_BLOCK_HDR_SIZE];
    hdr[0..4].copy_from_slice(&(blk.len() as u32).to_le_bytes());
    let mut h = crc32fast::Hasher::new();
    h.update(&hdr[0..4]);
    h.update(&hdr[8..16]);
    h.update(&body);
    hdr[4..8].copy_from_slice(&h.finalize().to_le_bytes());
    out.write_all(&hdr)?;
    out.write_all(&body)?;
    *cursor += (RDS_BLOCK_HDR_SIZE + body.len()) as u64;
    dir_w.write_all(&blk[0].to_le_bytes())?;
    dir_w.write_all(&blk[blk.len() - 1].to_le_bytes())?;
    dir_w.write_all(&boff.to_le_bytes())?;
    Ok(())
}

/// 从严格升序无重复主体流构建 `RDS v1` 文件（写满并按 `sync_file` 落盘后留在 `tmp_path` 或原子重命名）
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn write_rds_from_sorted_subjects(
    tmp_path: &Path,
    rename_to: Option<&Path>,
    checkpoint_bound: bool,
    sync_file: bool,
    tenant: u32,
    super_gen: u64,
    vot_pages: u32,
    vot_digest: u64,
    iter: impl Iterator<Item = Result<u64, StorageError>>,
) -> Result<u64, StorageError> {
    let fbits = if checkpoint_bound {
        RDS_FLAG_CHECKPOINT_BOUND
    } else {
        0u16
    };
    write_rds_with_flags(
        tmp_path, rename_to, fbits, sync_file, tenant, super_gen, vot_pages, vot_digest, iter,
    )
}

/// 从严格升序无重复主体流构建带显式 `flags` 的 `RDS v1` 文件
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn write_rds_with_flags(
    tmp_path: &Path,
    rename_to: Option<&Path>,
    flags: u16,
    sync_file: bool,
    tenant: u32,
    super_gen: u64,
    vot_pages: u32,
    vot_digest: u64,
    iter: impl Iterator<Item = Result<u64, StorageError>>,
) -> Result<u64, StorageError> {
    if (flags & RDS_FLAG_V8_NO_VOT) != 0 && (vot_pages != 0 || vot_digest != 0) {
        return Err(rds_corrupt(
            "RDS_FLAG_V8_NO_VOT requires vot_pages == 0 and vot_digest == 0",
        ));
    }
    let dir_tmp = tmp_path.with_extension("dir.tmp");
    let (mut g_main, _g_dir) = (
        SpoolGuard(Some(tmp_path.to_path_buf())),
        SpoolGuard(Some(dir_tmp.clone())),
    );
    let f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(tmp_path)?;
    let df = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&dir_tmp)?;
    let (mut out, mut dir_w) = (
        BufWriter::with_capacity(IO_BUF, f),
        BufWriter::with_capacity(IO_BUF, df),
    );
    out.write_all(&[0u8; RDS_HEADER_SIZE])?;
    let (mut cursor, mut block_buf) = (RDS_HEADER_SIZE as u64, Vec::with_capacity(RDS_BLOCK_CAP));
    let (mut subject_count, mut block_count, mut prev_s) = (0u64, 0u32, 0u64);
    for res in iter {
        let s = res?;
        if s == 0 || s <= prev_s {
            return Err(rds_corrupt(
                "subject stream must be positive and strictly ascending",
            ));
        }
        prev_s = s;
        block_buf.push(s);
        subject_count += 1;
        if block_buf.len() == RDS_BLOCK_CAP {
            flush_rds_blk(&mut out, &mut dir_w, &mut cursor, &block_buf)?;
            block_count += 1;
            block_buf.clear();
        }
    }
    if !block_buf.is_empty() {
        flush_rds_blk(&mut out, &mut dir_w, &mut cursor, &block_buf)?;
        block_count += 1;
    }
    dir_w.flush()?;
    drop(dir_w);
    out.flush()?;
    let mut f_inner = out
        .into_inner()
        .map_err(|e| StorageError::Io(e.into_error()))?;
    let (data_off, data_len, bloom_off) = (
        RDS_HEADER_SIZE as u64,
        cursor - RDS_HEADER_SIZE as u64,
        cursor,
    );
    let bloom_blocks = compute_bloom_block_count(subject_count)?;
    let mut dcrc = crc32fast::Hasher::new();
    let mut strip_start = 0u32;
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let mut strip = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        f_inner.seek(SeekFrom::Start(data_off))?;
        for bidx in 0..block_count {
            let cnt = (subject_count - (bidx as u64) * (RDS_BLOCK_CAP as u64))
                .min(RDS_BLOCK_CAP as u64) as usize;
            let mut bbuf = [0u8; RDS_BLOCK_HDR_SIZE + RDS_BLOCK_CAP * 8];
            let need = RDS_BLOCK_HDR_SIZE + cnt * 8;
            f_inner.read_exact(&mut bbuf[..need])?;
            for c in bbuf[RDS_BLOCK_HDR_SIZE..need].chunks_exact(8) {
                let (lo_h, hi_h) = hash_u64_key(u64_at(c, 0));
                let (bl, pos) = bloom_probe_positions(lo_h, hi_h, bloom_blocks);
                if (bl as u32) >= strip_start && (bl as u32) < strip_start + strip_cnt {
                    let off = ((bl as u32 - strip_start) as usize) * BLOOM_BLOCK_BYTES;
                    insert_into_block(&mut strip[off..off + BLOOM_BLOCK_BYTES], &pos);
                }
            }
        }
        f_inner.seek(SeekFrom::Start(cursor))?;
        f_inner.write_all(&strip)?;
        dcrc.update(&strip);
        cursor += strip.len() as u64;
        strip_start += strip_cnt;
    }
    let dir_off = cursor;
    let (mut dr, mut cbuf) = (
        BufReader::with_capacity(IO_BUF, File::open(&dir_tmp)?),
        [0u8; IO_BUF],
    );
    f_inner.seek(SeekFrom::Start(cursor))?;
    loop {
        let n = dr.read(&mut cbuf)?;
        if n == 0 {
            break;
        }
        f_inner.write_all(&cbuf[..n])?;
        dcrc.update(&cbuf[..n]);
        cursor += n as u64;
    }
    let total_len = cursor + RDS_FOOTER_SIZE as u64;
    let mut footer = [0u8; RDS_FOOTER_SIZE];
    footer[0..8].copy_from_slice(&total_len.to_le_bytes());
    footer[8..16].copy_from_slice(&subject_count.to_le_bytes());
    footer[16..24].copy_from_slice(&RDS_END_MAGIC);
    f_inner.write_all(&footer)?;
    f_inner.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; RDS_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&RDS_MAGIC);
    hdr[4..6].copy_from_slice(&RDS_VERSION.to_le_bytes());
    hdr[6..8].copy_from_slice(&flags.to_le_bytes());
    hdr[8..12].copy_from_slice(&tenant.to_le_bytes());
    hdr[16..24].copy_from_slice(&super_gen.to_le_bytes());
    hdr[24..28].copy_from_slice(&vot_pages.to_le_bytes());
    for (o, v) in [
        (32, vot_digest),
        (40, subject_count),
        (56, bloom_off),
        (64, dir_off),
        (72, data_off),
        (80, data_len),
    ] {
        hdr[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }
    hdr[48..52].copy_from_slice(&block_count.to_le_bytes());
    hdr[52..56].copy_from_slice(&bloom_blocks.to_le_bytes());
    hdr[88..92].copy_from_slice(&dcrc.finalize().to_le_bytes());
    let hcrc = crc32fast::hash(&hdr[0..92]);
    hdr[92..96].copy_from_slice(&hcrc.to_le_bytes());
    f_inner.write_all(&hdr)?;
    if sync_file {
        f_inner.sync_all()?;
    } else {
        f_inner.flush()?;
    }
    advise_file_dontneed_if_large(&f_inner, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES);
    drop(f_inner);
    drop(_g_dir);
    if let Some(final_path) = rename_to {
        std::fs::rename(tmp_path, final_path)?;
    }
    g_main.0 = None;
    Ok(subject_count)
}
