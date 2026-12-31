#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192`/`#194` 不可变运行期 `dirty_slots` 溢写段 `CDLT v1/v2`（`cold_dirty_e<seq>.rdl`，运行期零改 `nodes.dat`）

use crate::cold::page_hint::{advise_file_dontneed_if_large, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES};
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use rena_rdf::encoded::EncodedTerm;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const MAX_DIRTY_COLD_RUNS: usize = 4;
pub const CDLT_MAGIC: [u8; 4] = *b"CDLT";
pub const CDLT_END_MAGIC: [u8; 8] = *b"CDLTEND!";
pub const CDLT_VERSION: u16 = 1;
pub const CDLT_VERSION_V2: u16 = 2;
pub const CDLT_HEADER_SIZE: usize = 64;
pub const CDLT_FOOTER_SIZE: usize = 24;
pub const CDLT_DIR_ENTRY_SIZE: usize = 16;
pub const CDLT_BLOCK_HDR_SIZE: usize = 16;
pub const CDLT_BLOCK_CAP: usize = 128;
pub const CDLT_REC_SIZE: usize = 64; // 8,208B/块: ord(4)+pad(4)+id(8)+flags(8)+enc(40)
pub const CDLT_BLOCK_CAP_V2: usize = 113;
pub const CDLT_REC_SIZE_V2: usize = 72; // 8,152B/块: ord(4)+pad(4)+id(8)+flags(8)+str_off(8)+enc(40)
const IO_BUF: usize = 64 * 1024;
/// `(ordinal, id, flags, str_off, encoded_40B)`；v1 固定置 `str_off = 0`
pub type DirtySpillRec = (u32, u64, u64, u64, [u8; 40]);

#[derive(Clone, Copy, Debug)]
struct CdltHeader {
    version: u16,
    entry_count: u64,
    block_count: u32,
    dir_off: u64,
}

impl CdltHeader {
    #[inline]
    const fn block_cap(self) -> usize {
        if self.version == CDLT_VERSION_V2 {
            CDLT_BLOCK_CAP_V2
        } else {
            CDLT_BLOCK_CAP
        }
    }

    #[inline]
    const fn rec_size(self) -> usize {
        if self.version == CDLT_VERSION_V2 {
            CDLT_REC_SIZE_V2
        } else {
            CDLT_REC_SIZE
        }
    }
}
pub struct FrozenDirtyRun {
    pub handle: Arc<ColdSegmentHandle>,
    header: CdltHeader,
}
pub struct DirtyRunCursor {
    run: Arc<FrozenDirtyRun>,
    block_idx: u32,
    in_block_idx: usize,
    cur_block: Vec<DirtySpillRec>,
}
struct SpoolGuard(Option<PathBuf>);
impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[inline]
fn cdlt_corrupt(msg: &'static str) -> StorageError {
    StorageError::Corruption(format!("CDLT_CORRUPT: {msg}"))
}
#[inline]
fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
#[inline]
fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}
#[inline]
pub fn runtime_rdl_paths(dir: &Path, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_dirty_e{seq}.rdl");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}
#[inline]
pub fn parse_runtime_rdl_name(name: &str) -> Option<u64> {
    name.strip_prefix("cold_dirty_e")?
        .strip_suffix(".rdl")?
        .parse()
        .ok()
}
#[inline]
pub fn is_rdl_tmp_name(name: &str) -> bool {
    name.starts_with("cold_dirty_") && name.ends_with(".tmp")
}
fn decode_block(
    block: &[u8],
    expected_count: usize,
    version: u16,
) -> Result<Vec<DirtySpillRec>, StorageError> {
    let rec_size = if version == CDLT_VERSION_V2 {
        CDLT_REC_SIZE_V2
    } else {
        CDLT_REC_SIZE
    };
    if block.len() != CDLT_BLOCK_HDR_SIZE + expected_count * rec_size
        || u32_at(block, 0) as usize != expected_count
        || u64_at(block, 8) != 0
    {
        return Err(cdlt_corrupt("block header mismatch"));
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&block[0..4]);
    h.update(&block[8..16]);
    h.update(&block[CDLT_BLOCK_HDR_SIZE..]);
    if h.finalize() != u32_at(block, 4) {
        return Err(cdlt_corrupt("block CRC32 mismatch"));
    }
    let mut out = Vec::with_capacity(expected_count);
    let mut prev = 0u32;
    for c in block[CDLT_BLOCK_HDR_SIZE..].chunks_exact(rec_size) {
        let (ord, pad) = (u32_at(c, 0), u32_at(c, 4));
        if ord == 0 || pad != 0 || ord <= prev {
            return Err(cdlt_corrupt("invalid ordinal order in block"));
        }
        prev = ord;
        if version == CDLT_VERSION_V2 {
            out.push((
                ord,
                u64_at(c, 8),
                u64_at(c, 16),
                u64_at(c, 24),
                c[32..72].try_into().unwrap(),
            ));
        } else {
            out.push((
                ord,
                u64_at(c, 8),
                u64_at(c, 16),
                0,
                c[24..64].try_into().unwrap(),
            ));
        }
    }
    Ok(out)
}

fn validate_meta(region: &ColdRegion) -> Result<CdltHeader, StorageError> {
    if region.len() < (CDLT_HEADER_SIZE + CDLT_FOOTER_SIZE) as u64 {
        return Err(cdlt_corrupt("file truncated"));
    }
    let mut scratch = Vec::new();
    let hb = region.read_slice_or(0, CDLT_HEADER_SIZE, &mut scratch)?;
    let version = u16::from_le_bytes(hb[4..6].try_into().unwrap());
    if hb[0..4] != CDLT_MAGIC
        || (version != CDLT_VERSION && version != CDLT_VERSION_V2)
        || u16::from_le_bytes(hb[6..8].try_into().unwrap()) != 0
        || u32_at(hb, 20) != 0
        || crc32fast::hash(&hb[0..60]) != u32_at(hb, 60)
    {
        return Err(cdlt_corrupt("invalid CDLT header"));
    }
    let (entry_count, block_count) = (u64_at(hb, 8), u32_at(hb, 16));
    let (dir_off, dir_len, data_off, data_len) = (
        u64_at(hb, 24),
        u64_at(hb, 32),
        u64_at(hb, 40),
        u64_at(hb, 48),
    );
    let block_cap = if version == CDLT_VERSION_V2 {
        CDLT_BLOCK_CAP_V2
    } else {
        CDLT_BLOCK_CAP
    };
    let expected_blocks = entry_count.div_ceil(block_cap as u64);
    if block_count as u64 != expected_blocks
        || data_off != CDLT_HEADER_SIZE as u64
        || dir_off != data_off + data_len
        || dir_len != expected_blocks * CDLT_DIR_ENTRY_SIZE as u64
        || dir_off + dir_len + CDLT_FOOTER_SIZE as u64 != region.len()
    {
        return Err(cdlt_corrupt("section geometry mismatch"));
    }
    let dir_crc32 = u32_at(hb, 56);
    let footer = region.read_slice_or(dir_off + dir_len, CDLT_FOOTER_SIZE, &mut scratch)?;
    if u64_at(footer, 0) != region.len()
        || u64_at(footer, 8) != entry_count
        || footer[16..24] != CDLT_END_MAGIC
    {
        return Err(cdlt_corrupt("footer mismatch"));
    }
    let (mut crc, mut rem, mut off, mut prev_last) =
        (crc32fast::Hasher::new(), dir_len, dir_off, 0u32);
    while rem > 0 {
        let take = (rem as usize).min(IO_BUF - (IO_BUF % CDLT_DIR_ENTRY_SIZE));
        let sl = region.read_slice_or(off, take, &mut scratch)?;
        crc.update(sl);
        for d in sl.chunks_exact(CDLT_DIR_ENTRY_SIZE) {
            let (first, last) = (u32_at(d, 0), u32_at(d, 4));
            if first == 0 || first > last || first <= prev_last {
                return Err(cdlt_corrupt("directory ordinal order invalid"));
            }
            prev_last = last;
        }
        rem -= take as u64;
        off += take as u64;
    }
    if crc.finalize() != dir_crc32 {
        return Err(cdlt_corrupt("directory CRC32 mismatch"));
    }
    Ok(CdltHeader {
        version,
        entry_count,
        block_count,
        dir_off,
    })
}

fn read_dir_entry(
    region: &ColdRegion,
    h: CdltHeader,
    idx: u32,
    scratch: &mut Vec<u8>,
) -> Result<(u32, u32, u64), StorageError> {
    let doff = h.dir_off + (idx as u64) * (CDLT_DIR_ENTRY_SIZE as u64);
    let d = region.read_slice_or(doff, CDLT_DIR_ENTRY_SIZE, scratch)?;
    Ok((u32_at(d, 0), u32_at(d, 4), u64_at(d, 8)))
}

fn read_data_block(
    region: &ColdRegion,
    h: CdltHeader,
    idx: u32,
    boff: u64,
    scratch: &mut Vec<u8>,
) -> Result<Vec<DirtySpillRec>, StorageError> {
    let cap = h.block_cap();
    let cnt = (h.entry_count - (idx as u64) * (cap as u64)).min(cap as u64) as usize;
    let blk = region.read_slice_or(boff, CDLT_BLOCK_HDR_SIZE + cnt * h.rec_size(), scratch)?;
    decode_block(blk, cnt, h.version)
}

impl FrozenDirtyRun {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
        seq: u64,
        retire_on_drop: bool,
    ) -> Result<Self, StorageError> {
        let region = ColdRegion::open(path, mode, cache_max_bytes)?;
        let header = validate_meta(&region)?;
        let len = region.len();
        let handle = Arc::new(ColdSegmentHandle::new(
            path.to_path_buf(),
            region,
            len,
            false,
            0,
            seq,
            retire_on_drop,
        ));
        Ok(Self { handle, header })
    }
    pub fn entry_count(&self) -> u64 {
        self.header.entry_count
    }
    pub fn lookup(
        &self,
        ordinal: u32,
    ) -> Result<Option<(u64, u64, u64, EncodedTerm)>, StorageError> {
        if self.header.entry_count == 0 || ordinal == 0 {
            return Ok(None);
        }
        let region = self.handle.region()?;
        let (mut scratch, mut lo, mut hi) = (Vec::new(), 0u32, self.header.block_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (first, last, boff) = read_dir_entry(region, self.header, mid, &mut scratch)?;
            if ordinal < first {
                hi = mid;
            } else if ordinal > last {
                lo = mid + 1;
            } else {
                let recs = read_data_block(region, self.header, mid, boff, &mut scratch)?;
                return Ok(recs.binary_search_by_key(&ordinal, |r| r.0).ok().map(|i| {
                    let (_, id, flags, str_off, enc) = recs[i];
                    (id, flags, str_off, EncodedTerm::from_bytes(&enc))
                }));
            }
        }
        Ok(None)
    }
    pub fn cursor(self: &Arc<Self>) -> DirtyRunCursor {
        DirtyRunCursor {
            run: Arc::clone(self),
            block_idx: 0,
            in_block_idx: 0,
            cur_block: Vec::new(),
        }
    }
}

impl DirtyRunCursor {
    pub fn next_entry(&mut self) -> Result<Option<DirtySpillRec>, StorageError> {
        while self.in_block_idx >= self.cur_block.len() {
            if self.block_idx >= self.run.header.block_count {
                return Ok(None);
            }
            let bidx = self.block_idx;
            self.block_idx += 1;
            let mut scratch = Vec::new();
            let region = self.run.handle.region()?;
            let (_, _, boff) = read_dir_entry(region, self.run.header, bidx, &mut scratch)?;
            self.cur_block = read_data_block(region, self.run.header, bidx, boff, &mut scratch)?;
            self.in_block_idx = 0;
        }
        let rec = self.cur_block[self.in_block_idx];
        self.in_block_idx += 1;
        Ok(Some(rec))
    }
}

pub(crate) enum DirtyMergeInput<'a> {
    Cold(DirtyRunCursor),
    Slice(&'a [DirtySpillRec]),
}
struct HeapItem(DirtySpillRec, u16, usize);
impl PartialEq for HeapItem {
    fn eq(&self, o: &Self) -> bool {
        self.0 .0 == o.0 .0 && self.1 == o.1
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0 .0.cmp(&self.0 .0).then_with(|| self.1.cmp(&o.1))
    }
}

fn next_src(
    s: &mut (u16, DirtyMergeInput<'_>, usize),
) -> Result<Option<DirtySpillRec>, StorageError> {
    match &mut s.1 {
        DirtyMergeInput::Cold(c) => c.next_entry(),
        DirtyMergeInput::Slice(sl) if s.2 < sl.len() => {
            s.2 += 1;
            Ok(Some(sl[s.2 - 1]))
        }
        DirtyMergeInput::Slice(_) => Ok(None),
    }
}

/// 多路归并游标：以 $O(\text{run\_count})$ `BinaryHeap` 产生升序去重 `(ordinal, id, flags, enc)`（同 `ordinal` 取最大 `prio`）
pub(crate) fn merge_dirty_stream<'a>(
    inputs: Vec<(u16, DirtyMergeInput<'a>)>,
    mut on_record: impl FnMut(DirtySpillRec) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut srcs: Vec<_> = inputs.into_iter().map(|(p, i)| (p, i, 0usize)).collect();
    let mut heap = BinaryHeap::with_capacity(srcs.len());
    for (idx, s) in srcs.iter_mut().enumerate() {
        if let Some(r) = next_src(s)? {
            heap.push(HeapItem(r, s.0, idx));
        }
    }
    let (mut cur_ord, mut cur_best): (Option<u32>, Option<DirtySpillRec>) = (None, None);
    while let Some(HeapItem(rec, _p, sidx)) = heap.pop() {
        if let Some(nxt) = next_src(&mut srcs[sidx])? {
            heap.push(HeapItem(nxt, srcs[sidx].0, sidx));
        }
        if cur_ord == Some(rec.0) {
            continue;
        }
        if let Some(prev) = cur_best.take() {
            on_record(prev)?;
        }
        cur_ord = Some(rec.0);
        cur_best = Some(rec);
    }
    if let Some(prev) = cur_best.take() {
        on_record(prev)?;
    }
    Ok(())
}

fn flush_blk(
    out: &mut BufWriter<File>,
    dir_w: &mut BufWriter<File>,
    cursor: &mut u64,
    blk: &[DirtySpillRec],
    version: u16,
) -> Result<(), StorageError> {
    let boff = *cursor;
    let rsz = if version == CDLT_VERSION_V2 {
        CDLT_REC_SIZE_V2
    } else {
        CDLT_REC_SIZE
    };
    let mut body = Vec::with_capacity(blk.len() * rsz);
    for &(ord, id, flags, str_off, ref enc) in blk {
        body.extend_from_slice(&ord.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&flags.to_le_bytes());
        if version == CDLT_VERSION_V2 {
            body.extend_from_slice(&str_off.to_le_bytes());
        }
        body.extend_from_slice(enc);
    }
    let mut hdr = [0u8; CDLT_BLOCK_HDR_SIZE];
    hdr[0..4].copy_from_slice(&(blk.len() as u32).to_le_bytes());
    let mut h = crc32fast::Hasher::new();
    h.update(&hdr[0..4]);
    h.update(&hdr[8..16]);
    h.update(&body);
    hdr[4..8].copy_from_slice(&h.finalize().to_le_bytes());
    out.write_all(&hdr)?;
    out.write_all(&body)?;
    *cursor += (CDLT_BLOCK_HDR_SIZE + body.len()) as u64;
    dir_w.write_all(&blk[0].0.to_le_bytes())?;
    dir_w.write_all(&blk[blk.len() - 1].0.to_le_bytes())?;
    dir_w.write_all(&boff.to_le_bytes())?;
    Ok(())
}

/// 流式 K 路归并写不可变 `CDLT v1/v2` 段（原子换名至 `final_path`）
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn build_dirty_spill_file<'a>(
    tmp_path: &Path,
    final_path: &Path,
    inputs: Vec<(u16, DirtyMergeInput<'a>)>,
    version: u16,
) -> Result<u64, StorageError> {
    if version != CDLT_VERSION && version != CDLT_VERSION_V2 {
        return Err(cdlt_corrupt("unsupported target CDLT version"));
    }
    let block_cap = if version == CDLT_VERSION_V2 {
        CDLT_BLOCK_CAP_V2
    } else {
        CDLT_BLOCK_CAP
    };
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
    out.write_all(&[0u8; CDLT_HEADER_SIZE])?;
    let (mut cursor, mut block_buf) = (CDLT_HEADER_SIZE as u64, Vec::with_capacity(block_cap));
    let (mut entry_count, mut block_count) = (0u64, 0u32);
    merge_dirty_stream(inputs, |rec| {
        block_buf.push(rec);
        entry_count += 1;
        if block_buf.len() == block_cap {
            flush_blk(&mut out, &mut dir_w, &mut cursor, &block_buf, version)?;
            block_count += 1;
            block_buf.clear();
        }
        Ok(())
    })?;
    if !block_buf.is_empty() {
        flush_blk(&mut out, &mut dir_w, &mut cursor, &block_buf, version)?;
        block_count += 1;
    }
    dir_w.flush()?;
    drop(dir_w);
    let (data_off, data_len, dir_off) = (
        CDLT_HEADER_SIZE as u64,
        cursor - CDLT_HEADER_SIZE as u64,
        cursor,
    );
    let (mut dcrc, mut cbuf) = (crc32fast::Hasher::new(), [0u8; IO_BUF]);
    let mut dr = BufReader::with_capacity(IO_BUF, File::open(&dir_tmp)?);
    loop {
        let n = dr.read(&mut cbuf)?;
        if n == 0 {
            break;
        }
        out.write_all(&cbuf[..n])?;
        dcrc.update(&cbuf[..n]);
        cursor += n as u64;
    }
    let (dir_len, total_len) = (cursor - dir_off, cursor + CDLT_FOOTER_SIZE as u64);
    let mut footer = [0u8; CDLT_FOOTER_SIZE];
    footer[0..8].copy_from_slice(&total_len.to_le_bytes());
    footer[8..16].copy_from_slice(&entry_count.to_le_bytes());
    footer[16..24].copy_from_slice(&CDLT_END_MAGIC);
    out.write_all(&footer)?;
    out.flush()?;
    let mut f_inner = out
        .into_inner()
        .map_err(|e| StorageError::Io(e.into_error()))?;
    f_inner.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; CDLT_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&CDLT_MAGIC);
    hdr[4..6].copy_from_slice(&version.to_le_bytes());
    for (off, val) in [
        (8, entry_count),
        (24, dir_off),
        (32, dir_len),
        (40, data_off),
        (48, data_len),
    ] {
        hdr[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }
    hdr[16..20].copy_from_slice(&block_count.to_le_bytes());
    hdr[56..60].copy_from_slice(&dcrc.finalize().to_le_bytes());
    let hcrc = crc32fast::hash(&hdr[0..60]);
    hdr[60..64].copy_from_slice(&hcrc.to_le_bytes());
    f_inner.write_all(&hdr)?;
    f_inner.flush()?;
    advise_file_dontneed_if_large(&f_inner, LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES);
    drop(f_inner);
    drop(_g_dir);
    std::fs::rename(tmp_path, final_path)?;
    g_main.0 = None;
    Ok(entry_count)
}
