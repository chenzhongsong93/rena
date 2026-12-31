//! `#154` `RCIC v1` 不可变侧车流式构建与原子落盘器（支持 fail-closed 迭代器合流）

use crate::cold::codec::{encode_block_24, encode_block_32};
use crate::cold::format::{
    RcicWriteParams, SectionDesc, SectionKind, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE,
    RCIC_DIR32_SIZE, RCIC_FOOTER_SIZE, RCIC_GRAPH_SUMMARY_ENTRY_SIZE, RCIC_GRAPH_SUMMARY_OFF,
    RCIC_HEADER_SIZE, RCIC_MAGIC, RCIC_SECTION_COUNT, RCIC_SECTION_DESC_SIZE,
    RCIC_SECTION_TABLE_OFF, RCIC_VERSION, RCIE_MAGIC,
};
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(crate) fn encode_section_desc(d: &SectionDesc, out: &mut [u8; RCIC_SECTION_DESC_SIZE]) {
    out.fill(0);
    out[0..8].copy_from_slice(&(d.kind as u64).to_le_bytes());
    out[8..16].copy_from_slice(&d.record_count.to_le_bytes());
    out[16..24].copy_from_slice(&d.block_count.to_le_bytes());
    out[24..32].copy_from_slice(&d.dir_off.to_le_bytes());
    out[32..40].copy_from_slice(&d.dir_len.to_le_bytes());
    out[40..48].copy_from_slice(&d.data_off.to_le_bytes());
    for i in 0..4 {
        out[48 + i * 8..56 + i * 8].copy_from_slice(&d.min_key[i].to_le_bytes());
        out[80 + i * 8..88 + i * 8].copy_from_slice(&d.max_key[i].to_le_bytes());
    }
}

pub(crate) fn encode_dir_entry(
    first_key: [u64; 4],
    is_rec32: bool,
    byte_off: u64,
    byte_len: u32,
    block_crc32: u32,
    count: u16,
    dst: &mut [u8],
) {
    let mut p = 0usize;
    if is_rec32 {
        dst[p..p + 8].copy_from_slice(&first_key[0].to_le_bytes());
        p += 8;
    }
    for k in &first_key[1..4] {
        dst[p..p + 8].copy_from_slice(&k.to_le_bytes());
        p += 8;
    }
    dst[p..p + 8].copy_from_slice(&byte_off.to_le_bytes());
    dst[p + 8..p + 12].copy_from_slice(&byte_len.to_le_bytes());
    dst[p + 12..p + 16].copy_from_slice(&block_crc32.to_le_bytes());
    dst[p + 16..p + 18].copy_from_slice(&count.to_le_bytes());
    dst[p + 18..p + 20].copy_from_slice(&0u16.to_le_bytes());
    dst[p + 20..p + 24].copy_from_slice(&0u32.to_le_bytes());
}

fn flush_dir_chunk(
    f: &mut File,
    dir_off: u64,
    entry_size: usize,
    first_blk: u64,
    chunk: &[u8],
    restore_pos: u64,
) -> Result<(), StorageError> {
    if chunk.is_empty() {
        return Ok(());
    }
    f.seek(SeekFrom::Start(dir_off + first_blk * entry_size as u64))?;
    f.write_all(chunk)?;
    f.seek(SeekFrom::Start(restore_pos))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_encoded_block<K: Copy>(
    f: &mut File,
    desc: &SectionDesc,
    is_rec32: bool,
    rows: &[K],
    data_cursor: &mut u64,
    blk_idx: &mut u64,
    dir_chunk: &mut Vec<u8>,
    dir_chunk_start: &mut u64,
    payload_buf: &mut Vec<u8>,
    encode_fn: &mut impl FnMut(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    key_fn: &mut impl FnMut(K) -> [u64; 4],
) -> Result<(), StorageError> {
    let entry_size = desc.kind.entry_size();
    payload_buf.clear();
    encode_fn(rows, payload_buf)?;
    let crc = crc32fast::hash(payload_buf);
    let blen = u32::try_from(payload_buf.len())
        .map_err(|_| StorageError::Corruption("cold block byte len overflow".into()))?;
    f.write_all(payload_buf)?;
    let mut ent = [0u8; RCIC_DIR32_SIZE];
    encode_dir_entry(
        key_fn(rows[0]),
        is_rec32,
        *data_cursor,
        blen,
        crc,
        rows.len() as u16,
        &mut ent[..entry_size],
    );
    dir_chunk.extend_from_slice(&ent[..entry_size]);
    *data_cursor += blen as u64;
    *blk_idx += 1;
    if dir_chunk.len() >= 64 * entry_size {
        flush_dir_chunk(
            f,
            desc.dir_off,
            entry_size,
            *dir_chunk_start,
            dir_chunk,
            *data_cursor,
        )?;
        dir_chunk.clear();
        *dir_chunk_start = *blk_idx;
    }
    Ok(())
}

fn write_section<K, I, FEncode, FKey>(
    f: &mut File,
    desc: &mut SectionDesc,
    is_rec32: bool,
    iter: I,
    data_cursor: &mut u64,
    mut encode_fn: FEncode,
    mut key_fn: FKey,
) -> Result<(), StorageError>
where
    K: Copy + Ord + Default,
    I: Iterator<Item = Result<K, StorageError>>,
    FEncode: FnMut(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
    FKey: FnMut(K) -> [u64; 4],
{
    if desc.record_count == 0 {
        return Ok(());
    }
    desc.data_off = *data_cursor;
    let entry_size = desc.kind.entry_size();
    let mut block_rows = [K::default(); COLD_BLOCK_CAP];
    let mut block_len = 0usize;
    let mut blk_idx = 0u64;
    let mut seen_count = 0u64;
    let mut prev_global: Option<K> = None;
    let mut min_k: Option<[u64; 4]> = None;
    let mut max_k = [0u64; 4];
    let mut payload_buf = Vec::with_capacity(2048);
    let mut dir_chunk = Vec::with_capacity(64 * entry_size);
    let mut dir_chunk_start = 0u64;

    f.seek(SeekFrom::Start(*data_cursor))?;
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
        block_rows[block_len] = row;
        block_len += 1;
        if block_len == COLD_BLOCK_CAP {
            flush_encoded_block(
                f,
                desc,
                is_rec32,
                &block_rows[..block_len],
                data_cursor,
                &mut blk_idx,
                &mut dir_chunk,
                &mut dir_chunk_start,
                &mut payload_buf,
                &mut encode_fn,
                &mut key_fn,
            )?;
            block_len = 0;
        }
    }
    if block_len > 0 {
        flush_encoded_block(
            f,
            desc,
            is_rec32,
            &block_rows[..block_len],
            data_cursor,
            &mut blk_idx,
            &mut dir_chunk,
            &mut dir_chunk_start,
            &mut payload_buf,
            &mut encode_fn,
            &mut key_fn,
        )?;
    }
    if seen_count != desc.record_count || blk_idx != desc.block_count {
        return Err(StorageError::Corruption(
            "rcic actual section count mismatch".into(),
        ));
    }
    flush_dir_chunk(
        f,
        desc.dir_off,
        entry_size,
        dir_chunk_start,
        &dir_chunk,
        *data_cursor,
    )?;
    desc.data_end = *data_cursor;
    desc.min_key = min_k.unwrap_or([0; 4]);
    desc.max_key = max_k;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn write_rcic_to_tmp<I0, I1, I2, I3, I4, I5>(
    tmp_path: &Path,
    params: &RcicWriteParams,
    default_count: u64,
    named_count: u64,
    graph_summaries: &[(u64, u64)],
    spo: I0,
    pos: I1,
    osp: I2,
    gspo: I3,
    gosp: I4,
    gpos: I5,
) -> Result<u64, StorageError>
where
    I0: Iterator<Item = Result<Rec24, StorageError>>,
    I1: Iterator<Item = Result<Rec24, StorageError>>,
    I2: Iterator<Item = Result<Rec24, StorageError>>,
    I3: Iterator<Item = Result<Rec32, StorageError>>,
    I4: Iterator<Item = Result<Rec32, StorageError>>,
    I5: Iterator<Item = Result<Rec32, StorageError>>,
{
    let res = write_rcic_inner(
        tmp_path,
        params,
        default_count,
        named_count,
        graph_summaries,
        spo,
        pos,
        osp,
        gspo,
        gosp,
        gpos,
    );
    if res.is_err() {
        let _ = std::fs::remove_file(tmp_path);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub fn write_rcic_from_sorted<I0, I1, I2, I3, I4, I5>(
    tmp_path: &Path,
    final_path: &Path,
    params: &RcicWriteParams,
    default_count: u64,
    named_count: u64,
    graph_summaries: &[(u64, u64)],
    spo: I0,
    pos: I1,
    osp: I2,
    gspo: I3,
    gosp: I4,
    gpos: I5,
) -> Result<u64, StorageError>
where
    I0: Iterator<Item = Result<Rec24, StorageError>>,
    I1: Iterator<Item = Result<Rec24, StorageError>>,
    I2: Iterator<Item = Result<Rec24, StorageError>>,
    I3: Iterator<Item = Result<Rec32, StorageError>>,
    I4: Iterator<Item = Result<Rec32, StorageError>>,
    I5: Iterator<Item = Result<Rec32, StorageError>>,
{
    let bytes = write_rcic_to_tmp(
        tmp_path,
        params,
        default_count,
        named_count,
        graph_summaries,
        spo,
        pos,
        osp,
        gspo,
        gosp,
        gpos,
    )?;
    if let Err(e) = std::fs::rename(tmp_path, final_path) {
        let _ = std::fs::remove_file(tmp_path);
        return Err(StorageError::Io(e));
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
fn write_rcic_inner<I0, I1, I2, I3, I4, I5>(
    tmp_path: &Path,
    params: &RcicWriteParams,
    default_count: u64,
    named_count: u64,
    graph_summaries: &[(u64, u64)],
    spo: I0,
    pos: I1,
    osp: I2,
    gspo: I3,
    gosp: I4,
    gpos: I5,
) -> Result<u64, StorageError>
where
    I0: Iterator<Item = Result<Rec24, StorageError>>,
    I1: Iterator<Item = Result<Rec24, StorageError>>,
    I2: Iterator<Item = Result<Rec24, StorageError>>,
    I3: Iterator<Item = Result<Rec32, StorageError>>,
    I4: Iterator<Item = Result<Rec32, StorageError>>,
    I5: Iterator<Item = Result<Rec32, StorageError>>,
{
    if (params.flags & !(FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE)) != 0 {
        return Err(StorageError::Corruption("rcic write unknown flags".into()));
    }
    let mut sum_named = 0u64;
    for (idx, &(gid, cnt)) in graph_summaries.iter().enumerate() {
        if cnt == 0 || (idx > 0 && graph_summaries[idx - 1].0 >= gid) {
            return Err(StorageError::Corruption(
                "rcic graph summaries must be strictly ascending & non-zero".into(),
            ));
        }
        sum_named = sum_named
            .checked_add(cnt)
            .ok_or_else(|| StorageError::Corruption("named count overflow".into()))?;
    }
    if sum_named != named_count {
        return Err(StorageError::Corruption(
            "rcic graph summary sum mismatch".into(),
        ));
    }

    let g_cnt = graph_summaries.len() as u64;
    let dir_start_off = RCIC_GRAPH_SUMMARY_OFF + g_cnt * RCIC_GRAPH_SUMMARY_ENTRY_SIZE as u64;
    let kinds = [
        SectionKind::Spo,
        SectionKind::Pos,
        SectionKind::Osp,
        SectionKind::Gspo,
        SectionKind::Gosp,
        SectionKind::Gpos,
    ];
    let counts = [
        default_count,
        default_count,
        default_count,
        named_count,
        named_count,
        named_count,
    ];
    let empty_desc = SectionDesc {
        kind: SectionKind::Spo,
        record_count: 0,
        block_count: 0,
        dir_off: 0,
        dir_len: 0,
        data_off: 0,
        data_end: 0,
        min_key: [0; 4],
        max_key: [0; 4],
    };
    let mut sections = [empty_desc; RCIC_SECTION_COUNT];
    let mut cur_dir = dir_start_off;
    for i in 0..RCIC_SECTION_COUNT {
        let rc = counts[i];
        let bc = rc.div_ceil(COLD_BLOCK_CAP as u64);
        let dl = bc * kinds[i].entry_size() as u64;
        sections[i] = SectionDesc {
            kind: kinds[i],
            record_count: rc,
            block_count: bc,
            dir_off: if rc == 0 { 0 } else { cur_dir },
            dir_len: dl,
            ..empty_desc
        };
        cur_dir += dl;
    }
    let dir_total_len = cur_dir - dir_start_off;
    let data_start_off = cur_dir;

    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(tmp_path)?;
        let zeros = [0u8; 4096];
        let mut rem = data_start_off;
        while rem > 0 {
            let chunk = rem.min(4096) as usize;
            f.write_all(&zeros[..chunk])?;
            rem -= chunk as u64;
        }
        f.seek(SeekFrom::Start(RCIC_GRAPH_SUMMARY_OFF))?;
        for &(gid, cnt) in graph_summaries {
            f.write_all(&gid.to_le_bytes())?;
            f.write_all(&cnt.to_le_bytes())?;
        }

        let mut data_cursor = data_start_off;
        let r24_key = |r: Rec24| [0, r.a, r.b, r.c];
        let r32_key = |r: Rec32| [r.g, r.a, r.b, r.c];
        write_section(
            &mut f,
            &mut sections[0],
            false,
            spo,
            &mut data_cursor,
            encode_block_24,
            r24_key,
        )?;
        write_section(
            &mut f,
            &mut sections[1],
            false,
            pos,
            &mut data_cursor,
            encode_block_24,
            r24_key,
        )?;
        write_section(
            &mut f,
            &mut sections[2],
            false,
            osp,
            &mut data_cursor,
            encode_block_24,
            r24_key,
        )?;
        write_section(
            &mut f,
            &mut sections[3],
            true,
            gspo,
            &mut data_cursor,
            encode_block_32,
            r32_key,
        )?;
        write_section(
            &mut f,
            &mut sections[4],
            true,
            gosp,
            &mut data_cursor,
            encode_block_32,
            r32_key,
        )?;
        write_section(
            &mut f,
            &mut sections[5],
            true,
            gpos,
            &mut data_cursor,
            encode_block_32,
            r32_key,
        )?;

        f.seek(SeekFrom::Start(RCIC_SECTION_TABLE_OFF))?;
        let mut desc_buf = [0u8; RCIC_SECTION_DESC_SIZE];
        for s in &sections {
            encode_section_desc(s, &mut desc_buf);
            f.write_all(&desc_buf)?;
        }
        f.flush()?;

        f.seek(SeekFrom::Start(RCIC_SECTION_TABLE_OFF))?;
        let mut hasher = crc32fast::Hasher::new();
        let mut stream = [0u8; 4096];
        let mut to_hash = data_start_off - RCIC_SECTION_TABLE_OFF;
        while to_hash > 0 {
            let n = to_hash.min(4096) as usize;
            f.read_exact(&mut stream[..n])?;
            hasher.update(&stream[..n]);
            to_hash -= n as u64;
        }
        let dir_crc32 = hasher.finalize();

        let mut hdr = [0u8; RCIC_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&RCIC_MAGIC);
        hdr[4..8].copy_from_slice(&RCIC_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&params.flags.to_le_bytes());
        hdr[12..16].copy_from_slice(&params.tenant.to_le_bytes());
        hdr[16..24].copy_from_slice(&params.super_gen.to_le_bytes());
        hdr[24..32].copy_from_slice(&params.last_ckpt_txid.to_le_bytes());
        hdr[32..36].copy_from_slice(&params.spo_pages.to_le_bytes());
        hdr[36..40].copy_from_slice(&params.gspo_pages.to_le_bytes());
        hdr[40..48].copy_from_slice(&params.spo_digest.to_le_bytes());
        hdr[48..56].copy_from_slice(&params.gspo_digest.to_le_bytes());
        hdr[56..64].copy_from_slice(&default_count.to_le_bytes());
        hdr[64..72].copy_from_slice(&named_count.to_le_bytes());
        hdr[72..80].copy_from_slice(&g_cnt.to_le_bytes());
        hdr[80..88].copy_from_slice(&RCIC_SECTION_TABLE_OFF.to_le_bytes());
        hdr[88..96].copy_from_slice(&dir_start_off.to_le_bytes());
        hdr[96..104].copy_from_slice(&dir_total_len.to_le_bytes());
        hdr[104..112].copy_from_slice(&data_start_off.to_le_bytes());
        hdr[112..116].copy_from_slice(&dir_crc32.to_le_bytes());
        let header_crc32 = crc32fast::hash(&hdr[0..124]);
        hdr[124..128].copy_from_slice(&header_crc32.to_le_bytes());
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&hdr)?;

        let total_file_len = data_cursor + RCIC_FOOTER_SIZE as u64;
        let mut ftr = [0u8; RCIC_FOOTER_SIZE];
        ftr[0..4].copy_from_slice(&RCIE_MAGIC);
        ftr[4..8].copy_from_slice(&dir_crc32.to_le_bytes());
        ftr[8..16].copy_from_slice(&total_file_len.to_le_bytes());
        ftr[16..20].copy_from_slice(&header_crc32.to_le_bytes());
        let footer_crc32 = crc32fast::hash(&ftr[0..20]);
        ftr[20..24].copy_from_slice(&footer_crc32.to_le_bytes());
        f.seek(SeekFrom::Start(data_cursor))?;
        f.write_all(&ftr)?;
        f.sync_all()?;
        crate::cold::page_hint::advise_file_dontneed_if_large(
            &f,
            crate::cold::page_hint::LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES,
        );
    }
    Ok(std::fs::metadata(tmp_path)?.len())
}
