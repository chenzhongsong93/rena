//! `#194` `RCDL v1` 增量 checkpoint 紧凑冷墓碑段（`cold_del_c<gen>_<seq>.rcd`）

#[cfg(not(target_arch = "wasm32"))]
use crate::cold::codec::{decode_block_24, decode_block_32, encode_block_24, encode_block_32};
#[cfg(not(target_arch = "wasm32"))]
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
#[cfg(not(target_arch = "wasm32"))]
use crate::index::recset_insert;
use crate::index::{Rec24, Rec32, RecSet};
#[cfg(not(target_arch = "wasm32"))]
use crate::v8::compute_segment_hdr_ftr_crc32;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{File, OpenOptions};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

pub const RCDL_MAGIC: [u8; 4] = *b"RCDL";
pub const RCDL_END_MAGIC: [u8; 8] = *b"RCDLEND!";
pub const RCDL_VERSION: u32 = 1;
pub const RCDL_HEADER_SIZE: usize = 64;
pub const RCDL_FOOTER_SIZE: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcdlHeader {
    pub tenant: u32,
    pub manifest_gen: u64,
    pub default_del_count: u64,
    pub named_del_count: u64,
    pub spo_data_bytes: u64,
    pub gspo_data_bytes: u64,
}

pub struct ColdDelSets {
    pub del_spo: RecSet<Rec24>,
    pub del_pos: RecSet<Rec24>,
    pub del_osp: RecSet<Rec24>,
    pub del_gspo: RecSet<Rec32>,
    pub del_gosp: RecSet<Rec32>,
    pub del_gpos: RecSet<Rec32>,
    pub default_del_count: u64,
    pub named_del_count: u64,
}

pub fn decode_rcdl_header(hdr: &[u8]) -> Result<RcdlHeader, StorageError> {
    if hdr.len() < RCDL_HEADER_SIZE {
        return Err(StorageError::Corruption("RCDL 头过短".into()));
    }
    if hdr[0..4] != RCDL_MAGIC {
        return Err(StorageError::Corruption("RCDL magic 不匹配".into()));
    }
    if u32::from_le_bytes(hdr[4..8].try_into().unwrap()) != RCDL_VERSION {
        return Err(StorageError::Corruption("RCDL 版本不支持".into()));
    }
    if u32::from_le_bytes(hdr[8..12].try_into().unwrap()) != 0 {
        return Err(StorageError::Corruption("RCDL 非零 flags".into()));
    }
    if u32::from_le_bytes(hdr[56..60].try_into().unwrap()) != 0 {
        return Err(StorageError::Corruption("RCDL reserved0 非零".into()));
    }
    let expected = u32::from_le_bytes(hdr[60..64].try_into().unwrap());
    if crc32fast::hash(&hdr[0..60]) != expected {
        return Err(StorageError::Corruption("RCDL 头 CRC32 校验失败".into()));
    }
    Ok(RcdlHeader {
        tenant: u32::from_le_bytes(hdr[12..16].try_into().unwrap()),
        manifest_gen: u64::from_le_bytes(hdr[16..24].try_into().unwrap()),
        default_del_count: u64::from_le_bytes(hdr[24..32].try_into().unwrap()),
        named_del_count: u64::from_le_bytes(hdr[32..40].try_into().unwrap()),
        spo_data_bytes: u64::from_le_bytes(hdr[40..48].try_into().unwrap()),
        gspo_data_bytes: u64::from_le_bytes(hdr[48..56].try_into().unwrap()),
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn write_chunked_recs<K: Copy + Ord>(
    writer: &mut BufWriter<File>,
    crc: &mut crc32fast::Hasher,
    iter: impl Iterator<Item = K>,
    encode_fn: impl Fn(&[K], &mut Vec<u8>) -> Result<(), StorageError>,
) -> Result<(u64, u64), StorageError> {
    let mut chunk: Vec<K> = Vec::with_capacity(COLD_BLOCK_CAP);
    let mut payload = Vec::with_capacity(4096);
    let (mut total_recs, mut total_bytes) = (0u64, 0u64);
    let mut prev: Option<K> = None;

    let mut flush = |rows: &[K]| -> Result<(), StorageError> {
        payload.clear();
        encode_fn(rows, &mut payload)?;
        let plen = u16::try_from(payload.len())
            .map_err(|_| StorageError::Corruption("RCDL 块字节超 u16::MAX".into()))?;
        let mut hdr = [0u8; 3];
        hdr[0] = rows.len() as u8;
        hdr[1..3].copy_from_slice(&plen.to_le_bytes());
        writer.write_all(&hdr)?;
        writer.write_all(&payload)?;
        crc.update(&hdr);
        crc.update(&payload);
        total_bytes += 3 + payload.len() as u64;
        Ok(())
    };

    for r in iter {
        if prev.is_some_and(|p| p >= r) {
            return Err(StorageError::Corruption("RCDL 墓碑记录流非严格升序".into()));
        }
        prev = Some(r);
        chunk.push(r);
        total_recs += 1;
        if chunk.len() == COLD_BLOCK_CAP {
            flush(&chunk)?;
            chunk.clear();
        }
    }
    if !chunk.is_empty() {
        flush(&chunk)?;
    }
    Ok((total_recs, total_bytes))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_chunked_recs<K: Copy + Ord + Default>(
    reader: &mut BufReader<File>,
    crc: &mut crc32fast::Hasher,
    byte_budget: u64,
    expected_count: u64,
    decode_fn: impl Fn(&[u8], usize, &mut [K; COLD_BLOCK_CAP]) -> Result<(), StorageError>,
    mut on_rec: impl FnMut(K) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut rem = byte_budget;
    let mut seen = 0u64;
    let mut prev: Option<K> = None;
    let mut payload = Vec::new();
    let mut out_buf = [K::default(); COLD_BLOCK_CAP];

    while rem > 0 {
        if rem < 3 {
            return Err(StorageError::Corruption("RCDL 块头截断".into()));
        }
        let mut chdr = [0u8; 3];
        reader.read_exact(&mut chdr)?;
        crc.update(&chdr);
        rem -= 3;
        let cnt = chdr[0] as usize;
        let plen = u16::from_le_bytes(chdr[1..3].try_into().unwrap()) as usize;
        if cnt == 0 || cnt > COLD_BLOCK_CAP || rem < plen as u64 {
            return Err(StorageError::Corruption("RCDL 块头计数或长度非法".into()));
        }
        payload.resize(plen, 0);
        reader.read_exact(&mut payload)?;
        crc.update(&payload);
        rem -= plen as u64;
        decode_fn(&payload, cnt, &mut out_buf)?;
        for &rec in &out_buf[..cnt] {
            if prev.is_some_and(|p| p >= rec) {
                return Err(StorageError::Corruption("RCDL 块间记录非严格升序".into()));
            }
            prev = Some(rec);
            on_rec(rec)?;
            seen += 1;
        }
    }
    if seen != expected_count {
        return Err(StorageError::Corruption(format!(
            "RCDL 墓碑总记录数不匹配：seen={seen} != expected={expected_count}"
        )));
    }
    Ok(())
}

/// 写出并原子重命名 `cold_del_c<manifest_gen>_<seq>.rcd`，返回 `(final_path, file_bytes, hdr_crc32, ftr_crc32)`
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn write_cold_del_file(
    dir: &Path,
    tenant: u32,
    manifest_gen: u64,
    seq: u64,
    hot_del_spo: &RecSet<Rec24>,
    hot_del_gspo: &RecSet<Rec32>,
) -> Result<(PathBuf, u64, u32, u32), StorageError> {
    let name = format!("cold_del_c{manifest_gen}_{seq}.rcd");
    let tmp_path = dir.join(format!("{name}.tmp"));
    let final_path = dir.join(name);

    {
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        let mut w = BufWriter::with_capacity(64 * 1024, f);
        w.write_all(&[0u8; RCDL_HEADER_SIZE])?;
        let mut payload_crc = crc32fast::Hasher::new();
        let (spo_cnt, spo_bytes) = write_chunked_recs(
            &mut w,
            &mut payload_crc,
            hot_del_spo.iter().copied(),
            encode_block_24,
        )?;
        let (gspo_cnt, gspo_bytes) = write_chunked_recs(
            &mut w,
            &mut payload_crc,
            hot_del_gspo.iter().copied(),
            encode_block_32,
        )?;
        let total_len = RCDL_HEADER_SIZE as u64 + spo_bytes + gspo_bytes + RCDL_FOOTER_SIZE as u64;
        let mut ftr = [0u8; RCDL_FOOTER_SIZE];
        ftr[0..8].copy_from_slice(&total_len.to_le_bytes());
        ftr[8..12].copy_from_slice(&payload_crc.finalize().to_le_bytes());
        ftr[16..24].copy_from_slice(&RCDL_END_MAGIC);
        w.write_all(&ftr)?;
        w.flush()?;

        let mut f_inner = w
            .into_inner()
            .map_err(|e| StorageError::Io(e.into_error()))?;
        let mut hdr = [0u8; RCDL_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&RCDL_MAGIC);
        hdr[4..8].copy_from_slice(&RCDL_VERSION.to_le_bytes());
        // [8..12] flags = 0
        hdr[12..16].copy_from_slice(&tenant.to_le_bytes());
        hdr[16..24].copy_from_slice(&manifest_gen.to_le_bytes());
        hdr[24..32].copy_from_slice(&spo_cnt.to_le_bytes());
        hdr[32..40].copy_from_slice(&gspo_cnt.to_le_bytes());
        hdr[40..48].copy_from_slice(&spo_bytes.to_le_bytes());
        hdr[48..56].copy_from_slice(&gspo_bytes.to_le_bytes());
        // [56..60] reserved0 = 0
        let hcrc = crc32fast::hash(&hdr[0..60]);
        hdr[60..64].copy_from_slice(&hcrc.to_le_bytes());
        f_inner.seek(SeekFrom::Start(0))?;
        f_inner.write_all(&hdr)?;
        f_inner.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e));
    }
    let (file_bytes, hdr_crc, ftr_crc) =
        compute_segment_hdr_ftr_crc32(&final_path, RCDL_HEADER_SIZE)?;
    Ok((final_path, file_bytes, hdr_crc, ftr_crc))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_cold_del_with(
    path: &Path,
    expected_tenant: Option<u32>,
    expected_manifest_gen: Option<u64>,
    mut on_spo: impl FnMut(Rec24),
    mut on_gspo: impl FnMut(Rec32),
) -> Result<(u64, u64), StorageError> {
    let f = File::open(path)?;
    let actual_len = f.metadata()?.len();
    if actual_len < (RCDL_HEADER_SIZE + RCDL_FOOTER_SIZE) as u64 {
        return Err(StorageError::Corruption("RCDL 文件过短".into()));
    }
    let mut r = BufReader::with_capacity(64 * 1024, f);
    let mut hdr_buf = [0u8; RCDL_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)?;
    let h = decode_rcdl_header(&hdr_buf)?;
    if let Some(t) = expected_tenant {
        if h.tenant != t {
            return Err(StorageError::Corruption("RCDL tenant 不匹配".into()));
        }
    }
    if let Some(g) = expected_manifest_gen {
        if h.manifest_gen > g {
            return Err(StorageError::Corruption("RCDL manifest_gen 越界".into()));
        }
    }
    let expected_total = (RCDL_HEADER_SIZE as u64)
        .checked_add(h.spo_data_bytes)
        .and_then(|v| v.checked_add(h.gspo_data_bytes))
        .and_then(|v| v.checked_add(RCDL_FOOTER_SIZE as u64))
        .ok_or_else(|| StorageError::Corruption("RCDL 长度溢出".into()))?;
    if expected_total != actual_len {
        return Err(StorageError::Corruption(format!(
            "RCDL 文件大小不匹配：{actual_len} != {expected_total}"
        )));
    }

    let mut crc = crc32fast::Hasher::new();
    read_chunked_recs(
        &mut r,
        &mut crc,
        h.spo_data_bytes,
        h.default_del_count,
        decode_block_24,
        |rec| {
            on_spo(rec);
            Ok(())
        },
    )?;
    read_chunked_recs(
        &mut r,
        &mut crc,
        h.gspo_data_bytes,
        h.named_del_count,
        decode_block_32,
        |rec| {
            on_gspo(rec);
            Ok(())
        },
    )?;
    let mut ftr = [0u8; RCDL_FOOTER_SIZE];
    r.read_exact(&mut ftr)?;
    if u64::from_le_bytes(ftr[0..8].try_into().unwrap()) != actual_len
        || u32::from_le_bytes(ftr[8..12].try_into().unwrap()) != crc.finalize()
        || u32::from_le_bytes(ftr[12..16].try_into().unwrap()) != 0
        || ftr[16..24] != RCDL_END_MAGIC
    {
        return Err(StorageError::Corruption(
            "RCDL 尾校验或负载 CRC32 失败".into(),
        ));
    }
    Ok((h.default_del_count, h.named_del_count))
}

/// 读取 `cold_del_c*.rcd` 并构造完整冷墓碑六视图集合
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn read_cold_del_file(
    path: &Path,
    expected_tenant: u32,
    max_manifest_gen: u64,
) -> Result<ColdDelSets, StorageError> {
    let mut del_spo = RecSet::new();
    let mut del_pos = RecSet::new();
    let mut del_osp = RecSet::new();
    let mut del_gspo = RecSet::new();
    let mut del_gosp = RecSet::new();
    let mut del_gpos = RecSet::new();
    let (default_del_count, named_del_count) = read_cold_del_with(
        path,
        Some(expected_tenant),
        Some(max_manifest_gen),
        |r| {
            recset_insert(&mut del_spo, r);
            recset_insert(&mut del_pos, Rec24::new(r.b, r.c, r.a));
            recset_insert(&mut del_osp, Rec24::new(r.c, r.a, r.b));
        },
        |r| {
            recset_insert(&mut del_gspo, r);
            recset_insert(&mut del_gosp, Rec32::new(r.g, r.c, r.a, r.b));
            recset_insert(&mut del_gpos, Rec32::new(r.g, r.b, r.c, r.a));
        },
    )?;
    Ok(ColdDelSets {
        del_spo,
        del_pos,
        del_osp,
        del_gspo,
        del_gosp,
        del_gpos,
        default_del_count,
        named_del_count,
    })
}

/// 零堆全块校验 `cold_del_c*.rcd`（供 `VerifyOnOpenMode::Full` 与 `verify_integrity` 使用）
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn verify_cold_del_file_full(path: &Path) -> Result<(u64, u64), StorageError> {
    read_cold_del_with(path, None, None, |_| {}, |_| {})
}
