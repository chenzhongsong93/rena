//! `#194` `RDIC v2` 压缩冷词典流式构建器（复用 K 路归并流，写盘后按 <= 8 MiB 条带构建 Bloom）

#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

use crate::error::StorageError;
use crate::node::dict_cold::bloom::{
    bloom_probe_positions, compute_bloom_block_count, hash_fwd_key, hash_str_key,
    insert_into_block, BLOOM_BLOCK_BYTES,
};
use crate::node::dict_cold::builder::{
    stream_merge_fwd_with, stream_merge_str_with, FwdMergeInput, RdicBuildMeta, StrMergeInput,
};
use crate::node::dict_cold::builder_io::{copy_file_with_crc, IO_BUF_BYTES};
use crate::node::dict_cold::format::{
    block_entry_count, compute_salt_fingerprint, encode_footer, encode_header_versioned,
    encode_section_table, RdicHeader, SectionSlice, SectionTable, FLAG_CHECKPOINT_BOUND,
    FLAG_INLINE_SCALARS, RDIC_DATA_START_OFF, RDIC_FOOTER_SIZE, RDIC_SECTION_TABLE_OFF,
};
use crate::node::dict_cold::format_v2::{
    decode_fwd_block_v2_into, decode_fwd_dir_v2, decode_str_block_v2_into, decode_str_dir_v2,
    encode_fwd_block_v2, encode_fwd_dir_v2, encode_str_block_v2, encode_str_dir_v2,
    FLAG_ALLOW_TOMBSTONES, FLAG_V8_NO_DIGEST, FLAG_V8_OMIT_STR_INDEX, FWD_BLOCK_CAP_V2,
    FWD_DIR_ENTRY_SIZE_V2, RDIC_VERSION_V2, STR_BLOCK_CAP_V2, STR_DIR_ENTRY_SIZE_V2,
};
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAX_BLOOM_STRIP_BLOCKS: u32 = (8 * 1024 * 1024) / (BLOOM_BLOCK_BYTES as u32);

#[derive(Clone, Copy, Debug)]
pub struct RdicV2BuildOpts {
    pub allow_tombstones: bool,
    pub strip_tombstones: bool,
    pub v8_no_digest: bool,
    pub omit_str_index: bool,
}

struct SpoolGuard(Option<PathBuf>);
impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn flush_fwd_block_v2(
    out: &mut BufWriter<File>,
    dir_writer: &mut BufWriter<File>,
    cursor: &mut u64,
    recs: &[([u8; 40], TermId)],
    scratch: &mut Vec<u8>,
) -> Result<(), StorageError> {
    let block_off = *cursor;
    encode_fwd_block_v2(recs, scratch)?;
    let crc = crc32fast::hash(scratch);
    let byte_len = u16::try_from(scratch.len())
        .map_err(|_| StorageError::Corruption("rdic v2 fwd block > u16::MAX".into()))?;
    out.write_all(scratch)?;
    *cursor += scratch.len() as u64;
    let dir_ent = encode_fwd_dir_v2(&recs[0].0, crc, block_off, byte_len)?;
    dir_writer.write_all(&dir_ent)?;
    Ok(())
}

fn flush_str_block_v2(
    out: &mut BufWriter<File>,
    dir_writer: &mut BufWriter<File>,
    cursor: &mut u64,
    recs: &[(u128, StrLoc)],
    scratch: &mut Vec<u8>,
) -> Result<(), StorageError> {
    let block_off = *cursor;
    encode_str_block_v2(recs, scratch)?;
    let crc = crc32fast::hash(scratch);
    let byte_len = u32::try_from(scratch.len())
        .map_err(|_| StorageError::Corruption("rdic v2 str block > u32::MAX".into()))?;
    out.write_all(scratch)?;
    *cursor += scratch.len() as u64;
    let dir_ent = encode_str_dir_v2(&recs[0].0.to_be_bytes(), block_off, byte_len, crc);
    dir_writer.write_all(&dir_ent)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_fwd_bloom_strips_v2(
    out: &mut BufWriter<File>,
    tmp_path: &Path,
    fdir_path: &Path,
    data_off: u64,
    total_count: u64,
    block_count: u32,
    bloom_blocks: u32,
    allow_tombstones: bool,
    dir_crc: &mut crc32fast::Hasher,
    cursor: &mut u64,
) -> Result<u64, StorageError> {
    if bloom_blocks == 0 {
        return Ok(0);
    }
    out.flush()?;
    let start_off = *cursor;
    let mut strip_start = 0u32;
    let mut dir_ent = [0u8; FWD_DIR_ENTRY_SIZE_V2];
    let mut blk_buf = Vec::with_capacity(4096);
    let mut recs = Vec::with_capacity(FWD_BLOCK_CAP_V2);
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let strip_end = strip_start + strip_cnt;
        let mut strip_buf = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        let mut df = BufReader::with_capacity(IO_BUF_BYTES, File::open(fdir_path)?);
        let mut rf = BufReader::with_capacity(IO_BUF_BYTES, File::open(tmp_path)?);
        rf.seek(SeekFrom::Start(data_off))?;
        for b in 0..block_count {
            df.read_exact(&mut dir_ent)?;
            let (first_k, _crc, _off, blen) = decode_fwd_dir_v2(&dir_ent);
            blk_buf.resize(blen, 0);
            rf.read_exact(&mut blk_buf)?;
            let cnt = block_entry_count(total_count, b, FWD_BLOCK_CAP_V2);
            decode_fwd_block_v2_into(&blk_buf, cnt, Some(&first_k), allow_tombstones, &mut recs)?;
            for (k, _) in &recs {
                let (lo, hi) = hash_fwd_key(k);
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
fn write_str_bloom_strips_v2(
    out: &mut BufWriter<File>,
    tmp_path: &Path,
    sdir_path: &Path,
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
    let mut dir_ent = [0u8; STR_DIR_ENTRY_SIZE_V2];
    let mut blk_buf = Vec::with_capacity(4096);
    let mut recs = Vec::with_capacity(STR_BLOCK_CAP_V2);
    while strip_start < bloom_blocks {
        let strip_cnt = (bloom_blocks - strip_start).min(MAX_BLOOM_STRIP_BLOCKS);
        let strip_end = strip_start + strip_cnt;
        let mut strip_buf = vec![0u8; (strip_cnt as usize) * BLOOM_BLOCK_BYTES];
        let mut df = BufReader::with_capacity(IO_BUF_BYTES, File::open(sdir_path)?);
        let mut rf = BufReader::with_capacity(IO_BUF_BYTES, File::open(tmp_path)?);
        rf.seek(SeekFrom::Start(data_off))?;
        for b in 0..block_count {
            df.read_exact(&mut dir_ent)?;
            let (first_h, _off, blen, _crc) = decode_str_dir_v2(&dir_ent);
            blk_buf.resize(blen, 0);
            rf.read_exact(&mut blk_buf)?;
            let cnt = block_entry_count(total_count, b, STR_BLOCK_CAP_V2);
            decode_str_block_v2_into(&blk_buf, cnt, Some(&first_h), &mut recs)?;
            for (h, _) in &recs {
                let (lo, hi) = hash_str_key(*h);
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

pub(crate) fn build_rdic_v2_to_tmp_with_bloom_hint<'a>(
    tmp_path: &Path,
    meta: &RdicBuildMeta,
    opts: RdicV2BuildOpts,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
    known_fwd_count: Option<u64>,
    bloom_mem_cap_bytes: usize,
) -> Result<(RdicHeader, u64), StorageError> {
    let fdir_path = PathBuf::from(format!("{}.fdir.tmp", tmp_path.display()));
    let sdir_path = PathBuf::from(format!("{}.sdir.tmp", tmp_path.display()));
    let _fdir_guard = SpoolGuard(Some(fdir_path.clone()));
    let _sdir_guard = SpoolGuard(Some(sdir_path.clone()));
    let mut tmp_guard = SpoolGuard(Some(tmp_path.to_path_buf()));

    let raw_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp_path)?;
    let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, raw_file);
    writer.write_all(&[0u8; RDIC_DATA_START_OFF as usize])?;
    let mut cursor = RDIC_DATA_START_OFF;
    let mut dir_crc = crc32fast::Hasher::new();

    // 1. FWD_DATA + 2. FWD_DIR + 3. FWD_BLOOM（已知行数且内存上限允许时单趟直建）
    let mut in_mem_bloom: Option<(u32, Vec<u8>)> = None;
    if let Some(n) = known_fwd_count {
        let blocks = compute_bloom_block_count(n)?;
        let bloom_bytes_u64 = (blocks as u64)
            .checked_mul(BLOOM_BLOCK_BYTES as u64)
            .ok_or_else(|| StorageError::Corruption("rdic v2 bloom size overflow".into()))?;
        if bloom_bytes_u64 <= bloom_mem_cap_bytes as u64 {
            in_mem_bloom = Some((blocks, vec![0u8; bloom_bytes_u64 as usize]));
        }
    }
    let mut seen_fwd = 0u64;
    let fwd_data_off = cursor;
    let mut scratch = Vec::with_capacity(4096);
    let (fwd_count, fwd_block_count, fwd_data_len) = stream_merge_fwd_with(
        &mut writer,
        &fdir_path,
        &mut cursor,
        FWD_BLOCK_CAP_V2,
        opts.strip_tombstones,
        fwd_inputs,
        |w, dw, cur, recs| {
            flush_fwd_block_v2(w, dw, cur, recs, &mut scratch)?;
            if let Some((bloom_blocks, ref mut bloom_buf)) = in_mem_bloom {
                let expected = known_fwd_count.unwrap_or(0);
                let next_seen = seen_fwd
                    .checked_add(recs.len() as u64)
                    .ok_or_else(|| StorageError::Corruption("rdic v2 fwd count overflow".into()))?;
                if bloom_blocks == 0 || next_seen > expected {
                    return Err(StorageError::Corruption(format!(
                        "rdic v2 bloom hint mismatch: seen={next_seen} expected={expected}"
                    )));
                }
                for (k, id) in recs {
                    if !opts.allow_tombstones && *id == 0 {
                        return Err(StorageError::Corruption(
                            "rdic v2 fwd zero term id disallowed".into(),
                        ));
                    }
                    let (lo, hi) = hash_fwd_key(k);
                    let (bidx, pos) = bloom_probe_positions(lo, hi, bloom_blocks);
                    let off = bidx * BLOOM_BLOCK_BYTES;
                    insert_into_block(&mut bloom_buf[off..off + BLOOM_BLOCK_BYTES], &pos);
                }
                seen_fwd = next_seen;
            }
            Ok(())
        },
    )?;
    let fwd_dir_off = cursor;
    let fwd_dir_len = copy_file_with_crc(&fdir_path, &mut writer, &mut dir_crc, &mut cursor)?;
    let fwd_bloom_off = cursor;
    let fwd_bloom_blocks = compute_bloom_block_count(fwd_count)?;
    let fwd_bloom_len = if let Some((hint_blocks, bloom_buf)) = in_mem_bloom {
        let expected = known_fwd_count.unwrap_or(0);
        if fwd_count != expected || seen_fwd != fwd_count || hint_blocks != fwd_bloom_blocks {
            return Err(StorageError::Corruption(format!(
                "rdic v2 bloom hint count mismatch: actual={fwd_count} seen={seen_fwd} expected={expected}"
            )));
        }
        if !bloom_buf.is_empty() {
            writer.write_all(&bloom_buf)?;
            dir_crc.update(&bloom_buf);
            cursor += bloom_buf.len() as u64;
        }
        bloom_buf.len() as u64
    } else {
        write_fwd_bloom_strips_v2(
            &mut writer,
            tmp_path,
            &fdir_path,
            fwd_data_off,
            fwd_count,
            fwd_block_count,
            fwd_bloom_blocks,
            opts.allow_tombstones,
            &mut dir_crc,
            &mut cursor,
        )?
    };

    // 4. STR_DATA + 5. STR_DIR + 6. STR_BLOOM
    let str_data_off = cursor;
    let (str_count, str_block_count, str_data_len) = stream_merge_str_with(
        &mut writer,
        &sdir_path,
        &mut cursor,
        STR_BLOCK_CAP_V2,
        str_inputs,
        |w, dw, cur, recs| flush_str_block_v2(w, dw, cur, recs, &mut scratch),
    )?;
    let str_dir_off = cursor;
    let str_dir_len = copy_file_with_crc(&sdir_path, &mut writer, &mut dir_crc, &mut cursor)?;
    let str_bloom_off = cursor;
    let str_bloom_blocks = compute_bloom_block_count(str_count)?;
    let str_bloom_len = write_str_bloom_strips_v2(
        &mut writer,
        tmp_path,
        &sdir_path,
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
    let total_file_bytes = cursor + RDIC_FOOTER_SIZE as u64;
    writer.write_all(&encode_footer(total_file_bytes, &sec_bytes))?;
    writer.flush()?;

    let mut flags = 0u16;
    if meta.checkpoint_bound {
        flags |= FLAG_CHECKPOINT_BOUND;
    }
    if meta.inline_scalars {
        flags |= FLAG_INLINE_SCALARS;
    }
    if opts.v8_no_digest {
        flags |= FLAG_V8_NO_DIGEST;
    }
    if opts.allow_tombstones {
        flags |= FLAG_ALLOW_TOMBSTONES;
    }
    if opts.omit_str_index {
        flags |= FLAG_V8_OMIT_STR_INDEX;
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
    let hdr_bytes = encode_header_versioned(&header, RDIC_VERSION_V2);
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
    tmp_guard.0 = None;
    Ok((header, total_file_bytes))
}

pub(crate) fn build_rdic_v2_file<'a>(
    tmp_path: &Path,
    final_path: &Path,
    meta: &RdicBuildMeta,
    opts: RdicV2BuildOpts,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
) -> Result<(RdicHeader, u64), StorageError> {
    build_rdic_v2_file_with_bloom_hint(
        tmp_path, final_path, meta, opts, fwd_inputs, str_inputs, None, 0,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_rdic_v2_file_with_bloom_hint<'a>(
    tmp_path: &Path,
    final_path: &Path,
    meta: &RdicBuildMeta,
    opts: RdicV2BuildOpts,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
    str_inputs: Vec<(u16, StrMergeInput<'a>)>,
    known_fwd_count: Option<u64>,
    bloom_mem_cap_bytes: usize,
) -> Result<(RdicHeader, u64), StorageError> {
    let res = build_rdic_v2_to_tmp_with_bloom_hint(
        tmp_path,
        meta,
        opts,
        fwd_inputs,
        str_inputs,
        known_fwd_count,
        bloom_mem_cap_bytes,
    )?;
    if let Err(e) = std::fs::rename(tmp_path, final_path) {
        let _ = std::fs::remove_file(tmp_path);
        return Err(StorageError::Io(e));
    }
    Ok(res)
}

#[doc(hidden)]
pub fn build_fwd_rdic_v2_file<'a>(
    tmp_path: &Path,
    final_path: &Path,
    meta: &RdicBuildMeta,
    opts: RdicV2BuildOpts,
    fwd_inputs: Vec<(u16, FwdMergeInput<'a>)>,
) -> Result<(RdicHeader, u64), StorageError> {
    build_rdic_v2_file(tmp_path, final_path, meta, opts, fwd_inputs, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::encoded::tenant_salt;

    fn sample_meta() -> RdicBuildMeta {
        RdicBuildMeta {
            checkpoint_bound: true,
            inline_scalars: true,
            sync_file: false,
            super_gen: 1,
            salt: tenant_salt(1),
            covered_nodes_pages: 2,
            covered_next_ordinal: 101,
            covered_generation: 0,
            covered_str_len: 0,
            nodes_digest: 0,
            str_digest: 0,
        }
    }

    #[test]
    fn single_pass_bloom_matches_strip_bloom_and_rejects_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries: Vec<([u8; 40], TermId)> = (1..=300u64)
            .map(|i| {
                let mut k = [0u8; 40];
                k[8..16].copy_from_slice(&i.to_be_bytes());
                (k, (1u64 << 32) | i)
            })
            .collect();
        entries.sort_unstable_by_key(|a| a.0);
        let opts = RdicV2BuildOpts {
            allow_tombstones: false,
            strip_tombstones: false,
            v8_no_digest: true,
            omit_str_index: true,
        };
        let meta = sample_meta();
        let p_strip = dir.path().join("strip.rdi");
        let p_mem = dir.path().join("mem.rdi");
        let p_fb = dir.path().join("fb.rdi");
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("strip.rdi.tmp"),
            &p_strip,
            &meta,
            opts,
            vec![(0, FwdMergeInput::Slice(&entries))],
            vec![],
            None,
            0,
        )
        .unwrap();
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("mem.rdi.tmp"),
            &p_mem,
            &meta,
            opts,
            vec![(0, FwdMergeInput::Slice(&entries))],
            vec![],
            Some(entries.len() as u64),
            1024 * 1024,
        )
        .unwrap();
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("fb.rdi.tmp"),
            &p_fb,
            &meta,
            opts,
            vec![(0, FwdMergeInput::Slice(&entries))],
            vec![],
            Some(entries.len() as u64),
            0,
        )
        .unwrap();
        let b_strip = std::fs::read(&p_strip).unwrap();
        assert_eq!(std::fs::read(&p_mem).unwrap(), b_strip);
        assert_eq!(std::fs::read(&p_fb).unwrap(), b_strip);

        // Some(0) / len-1 / len+1 失配不得 % 0 panic，必须报 Corruption 且零临时/目标残留
        for bad_n in [0u64, entries.len() as u64 - 1, entries.len() as u64 + 1] {
            let bad_fin = dir.path().join(format!("bad_{bad_n}.rdi"));
            let err = build_rdic_v2_file_with_bloom_hint(
                &dir.path().join(format!("bad_{bad_n}.rdi.tmp")),
                &bad_fin,
                &meta,
                opts,
                vec![(0, FwdMergeInput::Slice(&entries))],
                vec![],
                Some(bad_n),
                1024 * 1024,
            );
            assert!(
                matches!(err, Err(StorageError::Corruption(_))),
                "bad_n={bad_n}"
            );
            assert!(!bad_fin.exists(), "bad_n={bad_n} left target file");
        }
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");
        // 空输入 + Some(0) 与 None 产出逐字节全等
        let p_e0 = dir.path().join("empty0.rdi");
        let p_en = dir.path().join("emptyn.rdi");
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("e0.rdi.tmp"),
            &p_e0,
            &meta,
            opts,
            vec![],
            vec![],
            Some(0),
            1024 * 1024,
        )
        .unwrap();
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("en.rdi.tmp"),
            &p_en,
            &meta,
            opts,
            vec![],
            vec![],
            None,
            0,
        )
        .unwrap();
        assert_eq!(std::fs::read(&p_e0).unwrap(), std::fs::read(&p_en).unwrap());
    }
}
