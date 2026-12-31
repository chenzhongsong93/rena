//! `#224` `RCIC v1` 批块并行编码辅函数（支持零 `[K; 128]` 拷贝的直切面编码与流式批编码）。

use crate::cold::format::{SectionDesc, RCIC_DIR32_SIZE};
use crate::cold::writer::encode_dir_entry;
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use std::fs::File;
use std::io::{BufWriter, Write};

pub(crate) struct EncodedBatchChunk {
    pub(crate) bytes: Vec<u8>,
    pub(crate) meta: Vec<(usize, u32, u32, [u64; 4], u16)>,
}

fn write_chunk(
    chunk: EncodedBatchChunk,
    is_rec32: bool,
    entry_size: usize,
    data_w: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    data_cursor: &mut u64,
    blk_idx: &mut u64,
) -> Result<(), StorageError> {
    let mut ent = [0u8; RCIC_DIR32_SIZE];
    for (off, blen, crc, first_key, count) in chunk.meta {
        let end = off + blen as usize;
        data_w.write_all(&chunk.bytes[off..end])?;
        encode_dir_entry(
            first_key,
            is_rec32,
            *data_cursor,
            blen,
            crc,
            count,
            &mut ent[..entry_size],
        );
        dir_w.write_all(&ent[..entry_size])?;
        *data_cursor += u64::from(blen);
        *blk_idx += 1;
    }
    Ok(())
}

fn encode_iter_chunk<K: Copy>(
    blocks: &[(usize, [K; COLD_BLOCK_CAP])],
    encode_fn: fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: fn(K) -> [u64; 4],
) -> Result<EncodedBatchChunk, StorageError> {
    let mut bytes = Vec::with_capacity(blocks.len() * 512);
    let mut meta = Vec::with_capacity(blocks.len());
    let mut scratch = Vec::with_capacity(2048);
    for (len, rows) in blocks {
        scratch.clear();
        encode_fn(&rows[..*len], &mut scratch)?;
        let crc = crc32fast::hash(&scratch);
        let blen = u32::try_from(scratch.len())
            .map_err(|_| StorageError::Corruption("cold block byte len overflow".into()))?;
        let off = bytes.len();
        bytes.extend_from_slice(&scratch);
        meta.push((off, blen, crc, key_fn(rows[0]), *len as u16));
    }
    Ok(EncodedBatchChunk { bytes, meta })
}

fn encode_slice_chunk<K: Copy + Ord>(
    sub: &[K],
    encode_fn: fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: fn(K) -> [u64; 4],
) -> Result<EncodedBatchChunk, StorageError> {
    let blocks = sub.chunks(COLD_BLOCK_CAP);
    let mut bytes = Vec::with_capacity(blocks.len() * 512);
    let mut meta = Vec::with_capacity(blocks.len());
    let mut scratch = Vec::with_capacity(2048);
    let mut prev_last: Option<K> = None;
    for blk in sub.chunks(COLD_BLOCK_CAP) {
        if let Some(prev) = prev_last {
            if prev >= blk[0] {
                return Err(StorageError::Corruption(
                    "rcic section input not strictly sorted".into(),
                ));
            }
        }
        prev_last = Some(blk[blk.len() - 1]);
        scratch.clear();
        encode_fn(blk, &mut scratch)?;
        let crc = crc32fast::hash(&scratch);
        let blen = u32::try_from(scratch.len())
            .map_err(|_| StorageError::Corruption("cold block byte len overflow".into()))?;
        let off = bytes.len();
        bytes.extend_from_slice(&scratch);
        meta.push((off, blen, crc, key_fn(blk[0]), blk.len() as u16));
    }
    Ok(EncodedBatchChunk { bytes, meta })
}

#[allow(clippy::too_many_arguments)]
fn flush_iter_batch_par<K: Copy + Send + Sync>(
    batch: &[(usize, [K; COLD_BLOCK_CAP])],
    threads: usize,
    is_rec32: bool,
    entry_size: usize,
    data_w: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    data_cursor: &mut u64,
    blk_idx: &mut u64,
    encode_fn: fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: fn(K) -> [u64; 4],
) -> Result<(), StorageError> {
    if batch.is_empty() {
        return Ok(());
    }
    if threads <= 1 || batch.len() < 4 {
        let chunk = encode_iter_chunk(batch, encode_fn, key_fn)?;
        return write_chunk(
            chunk,
            is_rec32,
            entry_size,
            data_w,
            dir_w,
            data_cursor,
            blk_idx,
        );
    }
    let n_t = threads.min(batch.len());
    let chunk_len = batch.len().div_ceil(n_t);
    let results: Vec<Result<EncodedBatchChunk, StorageError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = batch
            .chunks(chunk_len)
            .map(|slice| scope.spawn(move || encode_iter_chunk(slice, encode_fn, key_fn)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(StorageError::Corruption(
                        "rcic parallel encode worker panicked".into(),
                    ))
                })
            })
            .collect()
    });
    for res in results {
        write_chunk(
            res?,
            is_rec32,
            entry_size,
            data_w,
            dir_w,
            data_cursor,
            blk_idx,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_section_slice_par<K>(
    data_w: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    desc: &mut SectionDesc,
    is_rec32: bool,
    rows: &[K],
    threads: usize,
    data_cursor: &mut u64,
    encode_fn: fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: fn(K) -> [u64; 4],
) -> Result<(), StorageError>
where
    K: Copy + Ord + Send + Sync,
{
    if rows.len() as u64 != desc.record_count {
        return Err(StorageError::Corruption(
            "rcic slice record count mismatch".into(),
        ));
    }
    if rows.is_empty() {
        return Ok(());
    }
    desc.data_off = *data_cursor;
    let entry_size = desc.kind.entry_size();
    let t = threads.max(1);
    let batch_blocks = (t * 256).clamp(256, 4096);
    let macro_rows = batch_blocks * COLD_BLOCK_CAP;
    let mut blk_idx = 0u64;
    let mut prev_last: Option<K> = None;

    for macro_slice in rows.chunks(macro_rows) {
        if let Some(prev) = prev_last {
            if prev >= macro_slice[0] {
                return Err(StorageError::Corruption(
                    "rcic section input not strictly sorted".into(),
                ));
            }
        }
        prev_last = Some(macro_slice[macro_slice.len() - 1]);
        let n_blocks = macro_slice.len().div_ceil(COLD_BLOCK_CAP);
        if t <= 1 || n_blocks < 4 {
            let chunk = encode_slice_chunk(macro_slice, encode_fn, key_fn)?;
            write_chunk(
                chunk,
                is_rec32,
                entry_size,
                data_w,
                dir_w,
                data_cursor,
                &mut blk_idx,
            )?;
            continue;
        }
        let n_t = t.min(n_blocks);
        let blocks_per_t = n_blocks.div_ceil(n_t);
        let rows_per_t = blocks_per_t * COLD_BLOCK_CAP;
        // 预先校验线程切分边界的严格递增序
        let mut bprev: Option<K> = None;
        for sub in macro_slice.chunks(rows_per_t) {
            if let Some(p) = bprev {
                if p >= sub[0] {
                    return Err(StorageError::Corruption(
                        "rcic section input not strictly sorted".into(),
                    ));
                }
            }
            bprev = Some(sub[sub.len() - 1]);
        }
        let results: Vec<Result<EncodedBatchChunk, StorageError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = macro_slice
                .chunks(rows_per_t)
                .map(|sub| scope.spawn(move || encode_slice_chunk(sub, encode_fn, key_fn)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(StorageError::Corruption(
                            "rcic parallel slice worker panicked".into(),
                        ))
                    })
                })
                .collect()
        });
        for res in results {
            write_chunk(
                res?,
                is_rec32,
                entry_size,
                data_w,
                dir_w,
                data_cursor,
                &mut blk_idx,
            )?;
        }
    }
    if blk_idx != desc.block_count {
        return Err(StorageError::Corruption(
            "rcic actual slice block count mismatch".into(),
        ));
    }
    desc.data_end = *data_cursor;
    desc.min_key = key_fn(rows[0]);
    desc.max_key = key_fn(rows[rows.len() - 1]);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_section_iter_par<K, I>(
    data_w: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    desc: &mut SectionDesc,
    is_rec32: bool,
    iter: I,
    threads: usize,
    data_cursor: &mut u64,
    encode_fn: fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: fn(K) -> [u64; 4],
) -> Result<(), StorageError>
where
    K: Copy + Ord + Default + Send + Sync,
    I: Iterator<Item = Result<K, StorageError>>,
{
    if desc.record_count == 0 {
        drop(iter);
        return Ok(());
    }
    desc.data_off = *data_cursor;
    let entry_size = desc.kind.entry_size();
    let batch_blocks = (threads.max(1) * 32).clamp(32, 512);
    let mut batch: Vec<(usize, [K; COLD_BLOCK_CAP])> = Vec::with_capacity(batch_blocks);
    let mut cur_rows = [K::default(); COLD_BLOCK_CAP];
    let mut cur_len = 0usize;
    let mut blk_idx = 0u64;
    let mut seen_count = 0u64;
    let mut prev_global: Option<K> = None;
    let mut min_k: Option<[u64; 4]> = None;
    let mut max_k = [0u64; 4];

    for row_res in iter {
        let row = row_res?;
        if let Some(prev) = prev_global {
            if prev >= row {
                return Err(StorageError::Corruption(
                    "rcic section input not strictly sorted".into(),
                ));
            }
        }
        prev_global = Some(row);
        if min_k.is_none() {
            min_k = Some(key_fn(row));
        }
        max_k = key_fn(row);
        seen_count += 1;
        cur_rows[cur_len] = row;
        cur_len += 1;
        if cur_len == COLD_BLOCK_CAP {
            batch.push((cur_len, cur_rows));
            cur_len = 0;
            if batch.len() >= batch_blocks {
                flush_iter_batch_par(
                    &batch,
                    threads,
                    is_rec32,
                    entry_size,
                    data_w,
                    dir_w,
                    data_cursor,
                    &mut blk_idx,
                    encode_fn,
                    key_fn,
                )?;
                batch.clear();
            }
        }
    }
    if cur_len > 0 {
        batch.push((cur_len, cur_rows));
    }
    if !batch.is_empty() {
        flush_iter_batch_par(
            &batch,
            threads,
            is_rec32,
            entry_size,
            data_w,
            dir_w,
            data_cursor,
            &mut blk_idx,
            encode_fn,
            key_fn,
        )?;
        batch.clear();
    }
    if seen_count != desc.record_count || blk_idx != desc.block_count {
        return Err(StorageError::Corruption(
            "rcic actual section count mismatch".into(),
        ));
    }
    desc.data_end = *data_cursor;
    desc.min_key = min_k.unwrap_or([0; 4]);
    desc.max_key = max_k;
    Ok(())
}
