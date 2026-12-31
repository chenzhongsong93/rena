#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` RDF 1.2 冷段流式构建器（`RTT v1` + `RRX v1`，64B Blocked Bloom <= 8 MiB 条带 + 零全量内存缓存）

use crate::cold::page_hint::{advise_file_dontneed_if_large, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES};
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{
    bloom_probe_positions, compute_bloom_block_count, insert_into_block, BLOOM_BLOCK_BYTES,
};
use crate::node::rdf12_cold::format::{
    block_entry_count, encode_header, hash_u128_key, u128_at, FormatSpec, Rdf12Header,
    BLK_HDR_SIZE, FLAG_CHECKPOINT_BOUND, FOOTER_SIZE, HDR_SIZE, RRX_BLOCK_CAP, RRX_REC_SIZE,
    RRX_SPEC, RTT_BLOCK_CAP, RTT_REC_SIZE, RTT_SPEC,
};
use crate::node::rdf12_cold::reader::RttRunCursor;
use crate::node::tt_store::TtRecord;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const IO_BUF: usize = 64 * 1024;
const MAX_BLOOM_STRIP_BLOCKS: u32 = (8 * 1024 * 1024) / (BLOOM_BLOCK_BYTES as u32);

struct SpoolGuard(Option<PathBuf>);
impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub enum RttMergeInput<'a> {
    Cold(RttRunCursor),
    Slice(&'a [(u128, TtRecord)]),
    Iter(&'a mut dyn Iterator<Item = Result<(u128, TtRecord), StorageError>>),
}

struct RttHeapItem(u128, TtRecord, usize);
impl PartialEq for RttHeapItem {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}
impl Eq for RttHeapItem {}
impl PartialOrd for RttHeapItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for RttHeapItem {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.cmp(&self.0)
    }
}

fn next_rtt<'a>(
    s: &mut (RttMergeInput<'a>, usize),
) -> Result<Option<(u128, TtRecord)>, StorageError> {
    match &mut s.0 {
        RttMergeInput::Cold(c) => c.next_entry(),
        RttMergeInput::Iter(it) => it.next().transpose(),
        RttMergeInput::Slice(sl) if s.1 < sl.len() => {
            s.1 += 1;
            Ok(Some(sl[s.1 - 1]))
        }
        RttMergeInput::Slice(_) => Ok(None),
    }
}

fn write_block(
    out: &mut BufWriter<File>,
    cursor: &mut u64,
    count: u32,
    body: &[u8],
) -> Result<u64, StorageError> {
    let boff = *cursor;
    let mut hdr = [0u8; BLK_HDR_SIZE];
    hdr[0..4].copy_from_slice(&count.to_le_bytes());
    let mut h = crc32fast::Hasher::new();
    h.update(&hdr[0..4]);
    h.update(&hdr[8..16]);
    h.update(body);
    hdr[4..8].copy_from_slice(&h.finalize().to_le_bytes());
    out.write_all(&hdr)?;
    out.write_all(body)?;
    *cursor += (BLK_HDR_SIZE + body.len()) as u64;
    Ok(boff)
}

#[allow(clippy::too_many_arguments)]
fn finish_indexed_file(
    mut f_inner: File,
    dir_tmp: &Path,
    g_dir: SpoolGuard,
    mut g_main: SpoolGuard,
    tmp_path: &Path,
    rename_to: Option<&Path>,
    spec: &FormatSpec,
    checkpoint_bound: bool,
    sync_file: bool,
    super_gen: u64,
    salt_fingerprint: [u8; 16],
    covered_len: u64,
    head64k_crc: u32,
    tail64k_crc: u32,
    entry_count: u64,
    block_count: u32,
    mut cursor: u64,
) -> Result<u64, StorageError> {
    let data_off = HDR_SIZE as u64;
    let data_len = cursor - data_off;
    let bloom_off = cursor;
    let bloom_blocks = compute_bloom_block_count(entry_count)?;
    let mut dcrc = crc32fast::Hasher::new();
    let max_blk_bytes = BLK_HDR_SIZE + spec.block_cap * spec.rec_size;
    let mut bbuf = vec![0u8; max_blk_bytes];

    let mut strip_start = 0u32;
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let mut strip = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        f_inner.seek(SeekFrom::Start(data_off))?;
        for bidx in 0..block_count {
            let cnt = block_entry_count(entry_count, bidx, spec.block_cap);
            let need = BLK_HDR_SIZE + cnt * spec.rec_size;
            f_inner.read_exact(&mut bbuf[..need])?;
            for c in bbuf[BLK_HDR_SIZE..need].chunks_exact(spec.rec_size) {
                let (lo_h, hi_h) = hash_u128_key(u128_at(c, 0));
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
    let mut dr = BufReader::with_capacity(IO_BUF, File::open(dir_tmp)?);
    let mut cbuf = [0u8; IO_BUF];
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
    drop(dr);
    let dir_len = cursor - dir_off;
    let total_len = cursor + FOOTER_SIZE as u64;
    let mut footer = [0u8; FOOTER_SIZE];
    footer[0..8].copy_from_slice(&total_len.to_le_bytes());
    footer[8..16].copy_from_slice(&entry_count.to_le_bytes());
    footer[16..24].copy_from_slice(&spec.end_magic);
    f_inner.write_all(&footer)?;

    f_inner.seek(SeekFrom::Start(0))?;
    let hdr = Rdf12Header {
        flags: if checkpoint_bound {
            FLAG_CHECKPOINT_BOUND
        } else {
            0
        },
        super_gen,
        salt_fingerprint,
        covered_len,
        head64k_crc,
        tail64k_crc,
        entry_count,
        block_count,
        bloom_blocks,
        data_off,
        bloom_off,
        dir_off,
        dir_len,
    };
    let hbytes = encode_header(&hdr, spec, data_len, dcrc.finalize());
    f_inner.write_all(&hbytes)?;
    if sync_file {
        f_inner.sync_all()?;
    } else {
        f_inner.flush()?;
    }
    advise_file_dontneed_if_large(&f_inner, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES);
    drop(f_inner);
    drop(g_dir);
    if let Some(fin) = rename_to {
        std::fs::rename(tmp_path, fin)?;
    }
    g_main.0 = None;
    Ok(entry_count)
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn build_rtt_file<'a>(
    tmp_path: &Path,
    rename_to: Option<&Path>,
    checkpoint_bound: bool,
    sync_file: bool,
    super_gen: u64,
    salt_fingerprint: [u8; 16],
    covered_tt_len: u64,
    head64k_crc: u32,
    tail64k_crc: u32,
    inputs: Vec<RttMergeInput<'a>>,
) -> Result<u64, StorageError> {
    let dir_tmp = tmp_path.with_extension("dir.tmp");
    let (g_main, g_dir) = (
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
    out.write_all(&[0u8; HDR_SIZE])?;

    let mut srcs: Vec<_> = inputs.into_iter().map(|i| (i, 0usize)).collect();
    let mut heap = BinaryHeap::with_capacity(srcs.len());
    for (idx, s) in srcs.iter_mut().enumerate() {
        if let Some((h, r)) = next_rtt(s)? {
            heap.push(RttHeapItem(h, r, idx));
        }
    }
    let (mut cursor, mut entry_count, mut block_count) = (HDR_SIZE as u64, 0u64, 0u32);
    let mut blk: Vec<(u128, TtRecord)> = Vec::with_capacity(RTT_BLOCK_CAP);
    let mut body = Vec::with_capacity(RTT_BLOCK_CAP * RTT_REC_SIZE);
    let mut last_emitted: Option<(u128, TtRecord)> = None;

    let flush_rtt_blk = |out: &mut BufWriter<File>,
                         dir_w: &mut BufWriter<File>,
                         cursor: &mut u64,
                         blk: &[(u128, TtRecord)],
                         body: &mut Vec<u8>|
     -> Result<(), StorageError> {
        body.clear();
        for &(th, ref r) in blk {
            body.extend_from_slice(&th.to_le_bytes());
            body.extend_from_slice(&r.to_bytes());
        }
        let boff = write_block(out, cursor, blk.len() as u32, body)?;
        dir_w.write_all(&blk[0].0.to_le_bytes())?;
        dir_w.write_all(&blk[blk.len() - 1].0.to_le_bytes())?;
        dir_w.write_all(&boff.to_le_bytes())?;
        Ok(())
    };

    while let Some(RttHeapItem(th, rec, idx)) = heap.pop() {
        if let Some((nh, nr)) = next_rtt(&mut srcs[idx])? {
            heap.push(RttHeapItem(nh, nr, idx));
        }
        if let Some((prev_h, prev_r)) = last_emitted {
            if prev_h == th {
                if prev_r != rec {
                    return Err(StorageError::HashCollision);
                }
                continue;
            }
        }
        last_emitted = Some((th, rec));
        blk.push((th, rec));
        entry_count += 1;
        if blk.len() == RTT_BLOCK_CAP {
            flush_rtt_blk(&mut out, &mut dir_w, &mut cursor, &blk, &mut body)?;
            block_count += 1;
            blk.clear();
        }
    }
    if !blk.is_empty() {
        flush_rtt_blk(&mut out, &mut dir_w, &mut cursor, &blk, &mut body)?;
        block_count += 1;
    }
    dir_w.flush()?;
    drop(dir_w);
    out.flush()?;
    let f_inner = out
        .into_inner()
        .map_err(|e| StorageError::Io(e.into_error()))?;
    finish_indexed_file(
        f_inner,
        &dir_tmp,
        g_dir,
        g_main,
        tmp_path,
        rename_to,
        &RTT_SPEC,
        checkpoint_bound,
        sync_file,
        super_gen,
        salt_fingerprint,
        covered_tt_len,
        head64k_crc,
        tail64k_crc,
        entry_count,
        block_count,
        cursor,
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn build_rrx_file(
    tmp_path: &Path,
    rename_to: Option<&Path>,
    checkpoint_bound: bool,
    sync_file: bool,
    super_gen: u64,
    salt_fingerprint: [u8; 16],
    covered_rix_len: u64,
    head64k_crc: u32,
    tail64k_crc: u32,
    iter: impl Iterator<Item = Result<(u128, u64, u64), StorageError>>,
) -> Result<u64, StorageError> {
    let dir_tmp = tmp_path.with_extension("dir.tmp");
    let (g_main, g_dir) = (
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
    out.write_all(&[0u8; HDR_SIZE])?;
    let (mut cursor, mut entry_count, mut block_count) = (HDR_SIZE as u64, 0u64, 0u32);
    let mut blk: Vec<(u128, u64, u64)> = Vec::with_capacity(RRX_BLOCK_CAP);
    let mut body = Vec::with_capacity(RRX_BLOCK_CAP * RRX_REC_SIZE);
    let mut prev: Option<(u128, u64, u64)> = None;

    let flush_rrx_blk = |out: &mut BufWriter<File>,
                         dir_w: &mut BufWriter<File>,
                         cursor: &mut u64,
                         blk: &[(u128, u64, u64)],
                         body: &mut Vec<u8>|
     -> Result<(), StorageError> {
        body.clear();
        for &(th, rid, gid) in blk {
            body.extend_from_slice(&th.to_le_bytes());
            body.extend_from_slice(&rid.to_le_bytes());
            body.extend_from_slice(&gid.to_le_bytes());
        }
        let boff = write_block(out, cursor, blk.len() as u32, body)?;
        for k in [blk[0], blk[blk.len() - 1]] {
            dir_w.write_all(&k.0.to_le_bytes())?;
            dir_w.write_all(&k.1.to_le_bytes())?;
            dir_w.write_all(&k.2.to_le_bytes())?;
        }
        dir_w.write_all(&boff.to_le_bytes())?;
        Ok(())
    };

    for item in iter {
        let k = item?;
        if let Some(p) = prev {
            if k == p {
                continue;
            }
            if k < p {
                return Err(StorageError::Corruption(
                    "RRX builder input not sorted".into(),
                ));
            }
        }
        prev = Some(k);
        blk.push(k);
        entry_count += 1;
        if blk.len() == RRX_BLOCK_CAP {
            flush_rrx_blk(&mut out, &mut dir_w, &mut cursor, &blk, &mut body)?;
            block_count += 1;
            blk.clear();
        }
    }
    if !blk.is_empty() {
        flush_rrx_blk(&mut out, &mut dir_w, &mut cursor, &blk, &mut body)?;
        block_count += 1;
    }
    dir_w.flush()?;
    drop(dir_w);
    out.flush()?;
    let f_inner = out
        .into_inner()
        .map_err(|e| StorageError::Io(e.into_error()))?;
    finish_indexed_file(
        f_inner,
        &dir_tmp,
        g_dir,
        g_main,
        tmp_path,
        rename_to,
        &RRX_SPEC,
        checkpoint_bound,
        sync_file,
        super_gen,
        salt_fingerprint,
        covered_rix_len,
        head64k_crc,
        tail64k_crc,
        entry_count,
        block_count,
        cursor,
    )
}
