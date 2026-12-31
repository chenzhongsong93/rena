#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#191` `RDIC v1` 块写盘、目录顺序复制与有界条带 Bloom 构建 I/O

use crate::error::StorageError;
use crate::node::dict_cold::bloom::{
    bloom_probe_positions, hash_fwd_key, hash_str_key, insert_into_block, BLOOM_BLOCK_BYTES,
};
use crate::node::dict_cold::format::{
    block_entry_count, compute_block_crc32, BLOCK_HEADER_SIZE, FWD_BLOCK_CAP, FWD_DIR_ENTRY_SIZE,
    FWD_REC_SIZE, STR_BLOCK_CAP, STR_DIR_ENTRY_SIZE, STR_REC_SIZE,
};
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(super) const IO_BUF_BYTES: usize = 64 * 1024;
/// 每条带 Bloom 内存上限 `8 MiB`（`131,072 × 64B`）
const MAX_BLOOM_STRIP_BLOCKS: u32 = (8 * 1024 * 1024) / (BLOOM_BLOCK_BYTES as u32);

pub(super) fn flush_fwd_block(
    out: &mut BufWriter<File>,
    dir_writer: &mut BufWriter<File>,
    cursor: &mut u64,
    recs: &[([u8; 40], TermId)],
) -> Result<(), StorageError> {
    let block_off = *cursor;
    let mut body = Vec::with_capacity(recs.len() * FWD_REC_SIZE);
    for (k, v) in recs {
        body.extend_from_slice(k);
        body.extend_from_slice(&v.to_le_bytes());
    }
    let mut hdr = [0u8; BLOCK_HEADER_SIZE];
    hdr[0..2].copy_from_slice(&(recs.len() as u16).to_le_bytes());
    let crc = compute_block_crc32(&hdr[0..4], &hdr[8..16], &body);
    hdr[4..8].copy_from_slice(&crc.to_le_bytes());
    out.write_all(&hdr)?;
    out.write_all(&body)?;
    *cursor += (BLOCK_HEADER_SIZE + body.len()) as u64;

    dir_writer.write_all(&recs[0].0)?;
    dir_writer.write_all(&block_off.to_le_bytes())?;
    debug_assert_eq!(FWD_DIR_ENTRY_SIZE, 48);
    Ok(())
}

pub(super) fn flush_str_block(
    out: &mut BufWriter<File>,
    dir_writer: &mut BufWriter<File>,
    cursor: &mut u64,
    recs: &[(u128, StrLoc)],
) -> Result<(), StorageError> {
    let block_off = *cursor;
    let mut body = Vec::with_capacity(recs.len() * STR_REC_SIZE);
    for (h, loc) in recs {
        body.extend_from_slice(&h.to_be_bytes());
        body.extend_from_slice(&loc.offset.to_le_bytes());
        body.extend_from_slice(&loc.len.to_le_bytes());
    }
    let mut hdr = [0u8; BLOCK_HEADER_SIZE];
    hdr[0..2].copy_from_slice(&(recs.len() as u16).to_le_bytes());
    let crc = compute_block_crc32(&hdr[0..4], &hdr[8..16], &body);
    hdr[4..8].copy_from_slice(&crc.to_le_bytes());
    out.write_all(&hdr)?;
    out.write_all(&body)?;
    *cursor += (BLOCK_HEADER_SIZE + body.len()) as u64;

    dir_writer.write_all(&recs[0].0.to_be_bytes())?;
    dir_writer.write_all(&block_off.to_le_bytes())?;
    debug_assert_eq!(STR_DIR_ENTRY_SIZE, 24);
    Ok(())
}

pub(super) fn copy_file_with_crc(
    src_path: &Path,
    out: &mut BufWriter<File>,
    dir_crc: &mut crc32fast::Hasher,
    cursor: &mut u64,
) -> Result<u64, StorageError> {
    let f = File::open(src_path)?;
    let mut reader = BufReader::with_capacity(IO_BUF_BYTES, f);
    let mut buf = [0u8; IO_BUF_BYTES];
    let mut copied = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        dir_crc.update(&buf[..n]);
        copied += n as u64;
    }
    *cursor += copied;
    Ok(copied)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_fwd_bloom_strips(
    out: &mut BufWriter<File>,
    tmp_path: &Path,
    data_off: u64,
    total_count: u64,
    block_count: u32,
    bloom_blocks: u32,
    dir_crc: &mut crc32fast::Hasher,
    cursor: &mut u64,
) -> Result<u64, StorageError> {
    if bloom_blocks == 0 {
        return Ok(0);
    }
    out.flush()?;
    let start_off = *cursor;
    let mut strip_start = 0u32;
    let mut hdr_buf = [0u8; BLOCK_HEADER_SIZE];
    let mut rec_buf = [0u8; FWD_REC_SIZE];
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let strip_end = strip_start + strip_cnt;
        let mut strip_buf = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        let mut rf = BufReader::with_capacity(IO_BUF_BYTES, File::open(tmp_path)?);
        rf.seek(SeekFrom::Start(data_off))?;
        for b in 0..block_count {
            let cnt = block_entry_count(total_count, b, FWD_BLOCK_CAP);
            rf.read_exact(&mut hdr_buf)?;
            for _ in 0..cnt {
                rf.read_exact(&mut rec_buf)?;
                let key: &[u8; 40] = rec_buf[..40].try_into().unwrap();
                let (lo, hi) = hash_fwd_key(key);
                let (bidx, pos) = bloom_probe_positions(lo, hi, bloom_blocks);
                if bidx >= strip_start as usize && bidx < strip_end as usize {
                    let local_off = (bidx - strip_start as usize) * BLOOM_BLOCK_BYTES;
                    insert_into_block(
                        &mut strip_buf[local_off..local_off + BLOOM_BLOCK_BYTES],
                        &pos,
                    );
                }
            }
        }
        out.write_all(&strip_buf)?;
        dir_crc.update(&strip_buf);
        *cursor += strip_buf.len() as u64;
        strip_start = strip_end;
    }
    Ok(*cursor - start_off)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_str_bloom_strips(
    out: &mut BufWriter<File>,
    tmp_path: &Path,
    data_off: u64,
    total_count: u64,
    block_count: u32,
    bloom_blocks: u32,
    dir_crc: &mut crc32fast::Hasher,
    cursor: &mut u64,
) -> Result<u64, StorageError> {
    if bloom_blocks == 0 {
        return Ok(0);
    }
    out.flush()?;
    let start_off = *cursor;
    let mut strip_start = 0u32;
    let mut hdr_buf = [0u8; BLOCK_HEADER_SIZE];
    let mut rec_buf = [0u8; STR_REC_SIZE];
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let strip_end = strip_start + strip_cnt;
        let mut strip_buf = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        let mut rf = BufReader::with_capacity(IO_BUF_BYTES, File::open(tmp_path)?);
        rf.seek(SeekFrom::Start(data_off))?;
        for b in 0..block_count {
            let cnt = block_entry_count(total_count, b, STR_BLOCK_CAP);
            rf.read_exact(&mut hdr_buf)?;
            for _ in 0..cnt {
                rf.read_exact(&mut rec_buf)?;
                let hash = u128::from_be_bytes(rec_buf[..16].try_into().unwrap());
                let (lo, hi) = hash_str_key(hash);
                let (bidx, pos) = bloom_probe_positions(lo, hi, bloom_blocks);
                if bidx >= strip_start as usize && bidx < strip_end as usize {
                    let local_off = (bidx - strip_start as usize) * BLOOM_BLOCK_BYTES;
                    insert_into_block(
                        &mut strip_buf[local_off..local_off + BLOOM_BLOCK_BYTES],
                        &pos,
                    );
                }
            }
        }
        out.write_all(&strip_buf)?;
        dir_crc.update(&strip_buf);
        *cursor += strip_buf.len() as u64;
        strip_start = strip_end;
    }
    Ok(*cursor - start_off)
}
