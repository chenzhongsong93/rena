//! `#191` `RDIC v1` $O(\text{run\_count})$ 零拷贝流式 K 路归并构建器
//!
//! - 严格以 `BinaryHeap`（至多 8 路输入游标 + 有限增量切片）+ 固定 `64 KiB` 写出缓冲与
//!   临时顺序目录缓冲写出 `FWD_DATA` / `STR_DATA`，严禁将既有冷段全量拉入 Rust 堆 `Vec`；
//! - 超大 Bloom（`> 8 MiB`）按 `<= 8 MiB` 条带分段重扫刚写盘的 `DATA` 节顺序写出，峰值内存恒有界；
//! - `sync_file == true`（`cold_dict_c*`）调用 `sync_all()`；运行期 `e*.rdi`（`sync_file == false`）
//!   仅做 `BufWriter::flush()` + 原子 `rename`，消除运行期写尾延迟毛刺。

#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

use crate::error::StorageError;
use crate::node::dict_cold::bloom::compute_bloom_block_count;
use crate::node::dict_cold::builder_io::{
    copy_file_with_crc, flush_fwd_block, flush_str_block, write_fwd_bloom_strips,
    write_str_bloom_strips, IO_BUF_BYTES,
};
use crate::node::dict_cold::format::{
    compute_salt_fingerprint, encode_footer, encode_header, encode_section_table, RdicHeader,
    SectionSlice, SectionTable, FLAG_CHECKPOINT_BOUND, FLAG_INLINE_SCALARS, FWD_BLOCK_CAP,
    RDIC_DATA_START_OFF, RDIC_SECTION_TABLE_OFF, STR_BLOCK_CAP,
};
use crate::node::dict_cold::reader::{FwdRunCursor, StrRunCursor};
use crate::node::dict_cold::DICT_TOMBSTONE_SENTINEL;
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use rena_rdf::encoded::TenantSalt;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub enum FwdMergeInput<'a> {
    Cold(FwdRunCursor),
    Slice(&'a [([u8; 40], TermId)]),
    Iter(&'a mut dyn Iterator<Item = Result<([u8; 40], TermId), StorageError>>),
}

pub(crate) enum StrMergeInput<'a> {
    Cold(StrRunCursor),
    Slice(&'a [(u128, StrLoc)]),
    Iter(&'a mut dyn Iterator<Item = Result<(u128, StrLoc), StorageError>>),
}

pub struct RdicBuildMeta {
    pub checkpoint_bound: bool,
    pub inline_scalars: bool,
    pub sync_file: bool,
    pub super_gen: u64,
    pub salt: TenantSalt,
    pub covered_nodes_pages: u32,
    pub covered_next_ordinal: u32,
    pub covered_generation: u32,
    pub covered_str_len: u64,
    pub nodes_digest: u64,
    pub str_digest: u64,
}

struct SpoolFileGuard(Option<PathBuf>);

impl SpoolFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

struct FwdHeapItem {
    key: [u8; 40],
    val: TermId,
    prio: u16,
    src_idx: usize,
}

impl PartialEq for FwdHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.prio == other.prio
    }
}
impl Eq for FwdHeapItem {}
impl PartialOrd for FwdHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for FwdHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .key
            .cmp(&self.key)
            .then_with(|| self.prio.cmp(&other.prio))
    }
}

struct StrHeapItem {
    key_be: [u8; 16],
    hash: u128,
    loc: StrLoc,
    prio: u16,
    src_idx: usize,
}

impl PartialEq for StrHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key_be == other.key_be && self.prio == other.prio
    }
}
impl Eq for StrHeapItem {}
impl PartialOrd for StrHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for StrHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .key_be
            .cmp(&self.key_be)
            .then_with(|| self.prio.cmp(&other.prio))
    }
}

struct FwdSourceState<'a> {
    prio: u16,
    src: FwdMergeInput<'a>,
    idx: usize,
}

impl<'a> FwdSourceState<'a> {
    fn next_item(&mut self) -> Result<Option<([u8; 40], TermId)>, StorageError> {
        match &mut self.src {
            FwdMergeInput::Cold(cur) => cur.next_entry(),
            FwdMergeInput::Iter(it) => it.next().transpose(),
            FwdMergeInput::Slice(s) => {
                if self.idx >= s.len() {
                    Ok(None)
                } else {
                    let item = s[self.idx];
                    self.idx += 1;
                    Ok(Some(item))
                }
            }
        }
    }
}

struct StrSourceState<'a> {
    prio: u16,
    src: StrMergeInput<'a>,
    idx: usize,
}

impl<'a> StrSourceState<'a> {
    fn next_item(&mut self) -> Result<Option<(u128, StrLoc)>, StorageError> {
        match &mut self.src {
            StrMergeInput::Cold(cur) => cur.next_entry(),
            StrMergeInput::Iter(it) => it.next().transpose(),
            StrMergeInput::Slice(s) => {
                if self.idx >= s.len() {
                    Ok(None)
                } else {
                    let item = s[self.idx];
                    self.idx += 1;
                    Ok(Some(item))
                }
            }
        }
    }
}

/// 将多层有序来源以流式 K 路归并构建 `tmp_path`（供 `checkpoint` 两阶段先写 `.rdi.tmp`、后改名）
pub(crate) fn build_rdic_to_tmp<'a>(
    tmp_path: &Path,
    meta: &RdicBuildMeta,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
) -> Result<(RdicHeader, u64), StorageError> {
    let fdir_path = PathBuf::from(format!("{}.fdir.tmp", tmp_path.display()));
    let sdir_path = PathBuf::from(format!("{}.sdir.tmp", tmp_path.display()));
    let _fdir_guard = SpoolFileGuard(Some(fdir_path.clone()));
    let _sdir_guard = SpoolFileGuard(Some(sdir_path.clone()));
    let mut tmp_guard = SpoolFileGuard(Some(tmp_path.to_path_buf()));

    let raw_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp_path)?;
    let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, raw_file);
    // 预留 128B Header + 96B SectionTable
    writer.write_all(&[0u8; RDIC_DATA_START_OFF as usize])?;
    let mut cursor = RDIC_DATA_START_OFF;

    let mut dir_crc = crc32fast::Hasher::new();

    // === 1. FWD_DATA ===
    let fwd_data_off = cursor;
    let (fwd_count, fwd_block_count, fwd_data_len) = stream_merge_fwd_with(
        &mut writer,
        &fdir_path,
        &mut cursor,
        FWD_BLOCK_CAP,
        meta.checkpoint_bound,
        fwd_inputs,
        flush_fwd_block,
    )?;

    // === 2. FWD_DIR ===
    let fwd_dir_off = cursor;
    let fwd_dir_len = copy_file_with_crc(&fdir_path, &mut writer, &mut dir_crc, &mut cursor)?;

    // === 3. FWD_BLOOM (<= 8 MiB 条带流式生成，写顺 FWD_DATA 刚写入片段重扫) ===
    let fwd_bloom_off = cursor;
    let fwd_bloom_blocks = compute_bloom_block_count(fwd_count)?;
    let fwd_bloom_len = write_fwd_bloom_strips(
        &mut writer,
        tmp_path,
        fwd_data_off,
        fwd_count,
        fwd_block_count,
        fwd_bloom_blocks,
        &mut dir_crc,
        &mut cursor,
    )?;

    // === 4. STR_DATA ===
    let str_data_off = cursor;
    let (str_count, str_block_count, str_data_len) = stream_merge_str_with(
        &mut writer,
        &sdir_path,
        &mut cursor,
        STR_BLOCK_CAP,
        str_inputs,
        flush_str_block,
    )?;

    // === 5. STR_DIR ===
    let str_dir_off = cursor;
    let str_dir_len = copy_file_with_crc(&sdir_path, &mut writer, &mut dir_crc, &mut cursor)?;

    // === 6. STR_BLOOM ===
    let str_bloom_off = cursor;
    let str_bloom_blocks = compute_bloom_block_count(str_count)?;
    let str_bloom_len = write_str_bloom_strips(
        &mut writer,
        tmp_path,
        str_data_off,
        str_count,
        str_block_count,
        str_bloom_blocks,
        &mut dir_crc,
        &mut cursor,
    )?;

    let sections: SectionTable = [
        SectionSlice {
            offset: fwd_data_off,
            len: fwd_data_len,
        },
        SectionSlice {
            offset: fwd_dir_off,
            len: fwd_dir_len,
        },
        SectionSlice {
            offset: fwd_bloom_off,
            len: fwd_bloom_len,
        },
        SectionSlice {
            offset: str_data_off,
            len: str_data_len,
        },
        SectionSlice {
            offset: str_dir_off,
            len: str_dir_len,
        },
        SectionSlice {
            offset: str_bloom_off,
            len: str_bloom_len,
        },
    ];
    let sec_bytes = encode_section_table(&sections);
    let total_file_bytes = cursor + crate::node::dict_cold::format::RDIC_FOOTER_SIZE as u64;
    let ftr_bytes = encode_footer(total_file_bytes, &sec_bytes);
    writer.write_all(&ftr_bytes)?;
    writer.flush()?;

    let mut flags = 0u16;
    if meta.checkpoint_bound {
        flags |= FLAG_CHECKPOINT_BOUND;
    }
    if meta.inline_scalars {
        flags |= FLAG_INLINE_SCALARS;
    }
    let header = RdicHeader {
        flags,
        super_gen: meta.super_gen,
        salt_fingerprint: compute_salt_fingerprint(&meta.salt),
        covered_nodes_pages: meta.covered_nodes_pages,
        covered_next_ordinal: meta.covered_next_ordinal,
        covered_generation: meta.covered_generation,
        covered_str_len: meta.covered_str_len,
        nodes_digest: meta.nodes_digest,
        str_digest: meta.str_digest,
        fwd_count,
        str_count,
        fwd_block_count,
        str_block_count,
        fwd_bloom_blocks,
        str_bloom_blocks,
        section_table_off: RDIC_SECTION_TABLE_OFF,
        dir_crc32: dir_crc.finalize(),
        header_crc32: 0,
    };
    let hdr_bytes = encode_header(&header);
    writer.seek(SeekFrom::Start(0))?;
    writer.write_all(&hdr_bytes)?;
    writer.write_all(&sec_bytes)?;
    writer.flush()?;
    if meta.sync_file {
        writer.get_ref().sync_all()?;
        crate::cold::page_hint::advise_file_dontneed_if_large(
            writer.get_ref(),
            crate::cold::page_hint::LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES,
        );
    }
    drop(writer);
    tmp_guard.disarm();
    Ok((header, total_file_bytes))
}

/// 将多层有序来源以流式 K 路归并构建 `tmp_path` 并原子改名为 `final_path`
pub(crate) fn build_rdic_file<'a>(
    tmp_path: &Path,
    final_path: &Path,
    meta: &RdicBuildMeta,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
) -> Result<(RdicHeader, u64), StorageError> {
    let res = build_rdic_to_tmp(tmp_path, meta, fwd_inputs, str_inputs);
    if res.is_err() {
        let _ = std::fs::remove_file(tmp_path);
        return res;
    }
    if let Err(e) = std::fs::rename(tmp_path, final_path) {
        let _ = std::fs::remove_file(tmp_path);
        return Err(StorageError::Io(e));
    }
    res
}

/// 测试辅助入口（仅含前向节归并、不暴露私有 `StrLoc` 类型）
#[doc(hidden)]
pub fn build_fwd_rdic_file<'a>(
    tmp_path: &Path,
    final_path: &Path,
    meta: &RdicBuildMeta,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
) -> Result<(RdicHeader, u64), StorageError> {
    build_rdic_file(tmp_path, final_path, meta, fwd_inputs, Vec::new())
}

pub(super) fn stream_merge_fwd_with<'a, F>(
    out: &mut BufWriter<File>,
    fdir_path: &Path,
    cursor: &mut u64,
    block_cap: usize,
    strip_tombstones: bool,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    mut flush_blk: F,
) -> Result<(u64, u32, u64), StorageError>
where
    F: FnMut(
        &mut BufWriter<File>,
        &mut BufWriter<File>,
        &mut u64,
        &[([u8; 40], TermId)],
    ) -> Result<(), StorageError>,
{
    let fdir_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(fdir_path)?;
    let mut dir_writer = BufWriter::with_capacity(IO_BUF_BYTES, fdir_file);

    let mut sources: Vec<FwdSourceState<'a>> = fwd_inputs
        .into_iter()
        .map(|(prio, src)| FwdSourceState { prio, src, idx: 0 })
        .collect();
    let start_off = *cursor;
    let mut blk_recs: Vec<([u8; 40], TermId)> = Vec::with_capacity(block_cap);
    let mut total_count = 0u64;
    let mut block_count = 0u32;

    if sources.len() == 1 {
        // 单源零堆快路径：在 strip_tombstones 前严校有序性、去重并更新 prev_key（对齐多源堆语义）。
        let mut prev_key: Option<[u8; 40]> = None;
        let src = &mut sources[0];
        while let Some((cur_key, best_val)) = src.next_item()? {
            if let Some(prev) = prev_key {
                if cur_key < prev {
                    return Err(StorageError::Corruption(
                        "rdic fwd single-source input not sorted".into(),
                    ));
                }
                if cur_key == prev {
                    continue;
                }
            }
            prev_key = Some(cur_key);
            if strip_tombstones && best_val == DICT_TOMBSTONE_SENTINEL {
                continue;
            }
            blk_recs.push((cur_key, best_val));
            if blk_recs.len() == block_cap {
                flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
                total_count += blk_recs.len() as u64;
                block_count = block_count
                    .checked_add(1)
                    .ok_or_else(|| StorageError::Corruption("fwd_block_count overflow".into()))?;
                blk_recs.clear();
            }
        }
        if !blk_recs.is_empty() {
            flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
            total_count += blk_recs.len() as u64;
            block_count = block_count
                .checked_add(1)
                .ok_or_else(|| StorageError::Corruption("fwd_block_count overflow".into()))?;
        }
        dir_writer.flush()?;
        return Ok((total_count, block_count, *cursor - start_off));
    }

    let mut heap = BinaryHeap::new();
    for (idx, st) in sources.iter_mut().enumerate() {
        if let Some((k, v)) = st.next_item()? {
            heap.push(FwdHeapItem {
                key: k,
                val: v,
                prio: st.prio,
                src_idx: idx,
            });
        }
    }

    while let Some(top) = heap.pop() {
        let cur_key = top.key;
        let best_val = top.val;
        if let Some((nk, nv)) = sources[top.src_idx].next_item()? {
            heap.push(FwdHeapItem {
                key: nk,
                val: nv,
                prio: sources[top.src_idx].prio,
                src_idx: top.src_idx,
            });
        }
        while let Some(peek) = heap.peek() {
            if peek.key != cur_key {
                break;
            }
            let dup = heap.pop().unwrap();
            if let Some((nk, nv)) = sources[dup.src_idx].next_item()? {
                heap.push(FwdHeapItem {
                    key: nk,
                    val: nv,
                    prio: sources[dup.src_idx].prio,
                    src_idx: dup.src_idx,
                });
            }
        }
        if strip_tombstones && best_val == DICT_TOMBSTONE_SENTINEL {
            continue;
        }
        blk_recs.push((cur_key, best_val));
        if blk_recs.len() == block_cap {
            flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
            total_count += blk_recs.len() as u64;
            block_count = block_count
                .checked_add(1)
                .ok_or_else(|| StorageError::Corruption("fwd_block_count overflow".into()))?;
            blk_recs.clear();
        }
    }
    if !blk_recs.is_empty() {
        flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
        total_count += blk_recs.len() as u64;
        block_count = block_count
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("fwd_block_count overflow".into()))?;
    }
    dir_writer.flush()?;
    Ok((total_count, block_count, *cursor - start_off))
}

pub(super) fn stream_merge_str_with<'a, F>(
    out: &mut BufWriter<File>,
    sdir_path: &Path,
    cursor: &mut u64,
    block_cap: usize,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
    mut flush_blk: F,
) -> Result<(u64, u32, u64), StorageError>
where
    F: FnMut(
        &mut BufWriter<File>,
        &mut BufWriter<File>,
        &mut u64,
        &[(u128, StrLoc)],
    ) -> Result<(), StorageError>,
{
    let sdir_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(sdir_path)?;
    let mut dir_writer = BufWriter::with_capacity(IO_BUF_BYTES, sdir_file);

    let mut sources: Vec<StrSourceState<'a>> = str_inputs
        .into_iter()
        .map(|(prio, src)| StrSourceState { prio, src, idx: 0 })
        .collect();
    let mut heap = BinaryHeap::new();
    for (idx, st) in sources.iter_mut().enumerate() {
        if let Some((h, loc)) = st.next_item()? {
            heap.push(StrHeapItem {
                key_be: h.to_be_bytes(),
                hash: h,
                loc,
                prio: st.prio,
                src_idx: idx,
            });
        }
    }

    let start_off = *cursor;
    let mut blk_recs: Vec<(u128, StrLoc)> = Vec::with_capacity(block_cap);
    let mut total_count = 0u64;
    let mut block_count = 0u32;

    while let Some(top) = heap.pop() {
        let cur_key = top.key_be;
        let cur_hash = top.hash;
        let best_loc = top.loc;
        if let Some((nh, nloc)) = sources[top.src_idx].next_item()? {
            heap.push(StrHeapItem {
                key_be: nh.to_be_bytes(),
                hash: nh,
                loc: nloc,
                prio: sources[top.src_idx].prio,
                src_idx: top.src_idx,
            });
        }
        while let Some(peek) = heap.peek() {
            if peek.key_be != cur_key {
                break;
            }
            let dup = heap.pop().unwrap();
            if let Some((nh, nloc)) = sources[dup.src_idx].next_item()? {
                heap.push(StrHeapItem {
                    key_be: nh.to_be_bytes(),
                    hash: nh,
                    loc: nloc,
                    prio: sources[dup.src_idx].prio,
                    src_idx: dup.src_idx,
                });
            }
        }
        blk_recs.push((cur_hash, best_loc));
        if blk_recs.len() == block_cap {
            flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
            total_count += blk_recs.len() as u64;
            block_count = block_count
                .checked_add(1)
                .ok_or_else(|| StorageError::Corruption("str_block_count overflow".into()))?;
            blk_recs.clear();
        }
    }
    if !blk_recs.is_empty() {
        flush_blk(out, &mut dir_writer, cursor, &blk_recs)?;
        total_count += blk_recs.len() as u64;
        block_count = block_count
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("str_block_count overflow".into()))?;
    }
    dir_writer.flush()?;
    Ok((total_count, block_count, *cursor - start_off))
}
