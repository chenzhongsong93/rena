//! `str_store` v7/v8 顺序启动恢复、单记录探测、中段坏块判定与 ADR-A3 冷撞库检验

use super::str_prefix::{
    decode_verified_v8_frame, encode_rst8_header, parse_v8_frame_header, validate_rst8_header,
    PrefixTable, V8HeaderParse, RST8_HEADER_SIZE, RST8_MAX_HDR_BYTES, RST8_MIN_FRAME_BYTES,
};
use super::str_store::{StrLoc, RECORD_HEADER_SIZE};
use crate::error::StorageError;
use rena_rdf::encoded::TenantSalt;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

pub(crate) fn decode_verified_v7_slice<'a>(
    rec: &'a [u8],
    loc: StrLoc,
    expected_hash: u128,
    label: &str,
) -> Result<&'a str, StorageError> {
    let crc = u32::from_le_bytes(rec[..4].try_into().unwrap());
    let len = u32::from_le_bytes(rec[4..8].try_into().unwrap());
    let hash = u128::from_le_bytes(rec[8..24].try_into().unwrap());
    if len != loc.len {
        return Err(StorageError::Corruption(format!(
            "{label} length mismatch at offset {}: header={len}, expected={}",
            loc.offset, loc.len
        )));
    }
    if hash != expected_hash {
        return Err(StorageError::Corruption(format!(
            "{label} hash mismatch at offset {}: header={hash:#x}, expected={expected_hash:#x}",
            loc.offset
        )));
    }
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&rec[4..]);
    if hasher.finalize() != crc {
        return Err(StorageError::Corruption(format!(
            "{label} crc mismatch at offset {}",
            loc.offset
        )));
    }
    std::str::from_utf8(&rec[RECORD_HEADER_SIZE as usize..]).map_err(|_| {
        StorageError::Corruption(format!("{label} invalid utf-8 at offset {}", loc.offset))
    })
}

enum ProbeV7Rec {
    EofOrTruncated,
    CorruptAt(u64),
    Valid {
        hash: u128,
        rec_end: u64,
        text: String,
    },
}

fn probe_v7_record_at(f: &mut File, pos: u64, len_total: u64) -> Result<ProbeV7Rec, StorageError> {
    let Some(hdr_end) = pos.checked_add(RECORD_HEADER_SIZE) else {
        return Err(StorageError::Corruption(
            "str_store header offset overflow".into(),
        ));
    };
    if hdr_end > len_total {
        return Ok(ProbeV7Rec::EofOrTruncated);
    }
    f.seek(SeekFrom::Start(pos))?;
    let mut hdr = [0u8; 24];
    if f.read_exact(&mut hdr).is_err() {
        return Ok(ProbeV7Rec::EofOrTruncated);
    }
    let crc = u32::from_le_bytes(hdr[..4].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
    let hash = u128::from_le_bytes(hdr[8..24].try_into().unwrap());
    let Some(rec_end) = hdr_end.checked_add(len) else {
        return Ok(ProbeV7Rec::EofOrTruncated);
    };
    if rec_end > len_total {
        return Ok(ProbeV7Rec::EofOrTruncated);
    }
    let mut buf = vec![0u8; len as usize];
    if f.read_exact(&mut buf).is_err() {
        return Ok(ProbeV7Rec::EofOrTruncated);
    }
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr[4..]);
    hasher.update(&buf);
    if hasher.finalize() != crc {
        return Ok(ProbeV7Rec::CorruptAt(rec_end));
    }
    match String::from_utf8(buf) {
        Ok(text) => Ok(ProbeV7Rec::Valid {
            hash,
            rec_end,
            text,
        }),
        Err(_) => Ok(ProbeV7Rec::CorruptAt(rec_end)),
    }
}

fn has_valid_v7_record_after(
    f: &mut File,
    probe_pos: u64,
    len_total: u64,
) -> Result<bool, StorageError> {
    if probe_pos >= len_total {
        return Ok(false);
    }
    Ok(matches!(
        probe_v7_record_at(f, probe_pos, len_total)?,
        ProbeV7Rec::Valid { .. }
    ))
}

fn verify_cold_collision_v7_from_file(
    f: &mut File,
    loc: StrLoc,
    covered_end: u64,
    expected_hash: u128,
    new_text: &str,
) -> Result<(), StorageError> {
    if loc.record_end()? > covered_end {
        return Err(crate::node::dict_cold::rdi_corrupt(
            "cold str_loc exceeds covered_str_len",
        ));
    }
    let rec_len = (RECORD_HEADER_SIZE as usize)
        .checked_add(loc.len as usize)
        .ok_or_else(|| StorageError::Corruption("str_store cold loc size overflow".into()))?;
    f.seek(SeekFrom::Start(loc.offset))?;
    let mut buf = vec![0u8; rec_len];
    f.read_exact(&mut buf)?;
    let existing = decode_verified_v7_slice(&buf, loc, expected_hash, "str_store")?;
    if existing != new_text {
        return Err(StorageError::HashCollision);
    }
    Ok(())
}

pub(crate) type V7StrScanResult = (u64, Vec<(u128, StrLoc)>, HashSet<u128>);

pub(crate) fn scan_v7_from_offset<F>(
    f: &mut File,
    start_offset: u64,
    len_total: u64,
    collect_forbidden_v7_scalars: bool,
    mut cold_lookup: F,
) -> Result<V7StrScanResult, StorageError>
where
    F: FnMut(u128) -> Result<Option<StrLoc>, StorageError>,
{
    let mut out = Vec::new();
    let mut forbidden_v7_scalars = HashSet::new();
    let mut pos = start_offset;
    loop {
        match probe_v7_record_at(f, pos, len_total)? {
            ProbeV7Rec::EofOrTruncated => break,
            ProbeV7Rec::CorruptAt(rec_end) => {
                if has_valid_v7_record_after(f, rec_end, len_total)? {
                    return Err(StorageError::Corruption(format!(
                        "str_store mid-file corruption at offset {pos}"
                    )));
                }
                break;
            }
            ProbeV7Rec::Valid {
                hash,
                rec_end,
                text,
            } => {
                if start_offset > 0 {
                    if let Some(cold_loc) = cold_lookup(hash)? {
                        verify_cold_collision_v7_from_file(f, cold_loc, start_offset, hash, &text)?;
                    }
                }
                if collect_forbidden_v7_scalars
                    && text.starts_with("L|1|http://www.w3.org/2001/XMLSchema#")
                {
                    if let Some(term) = rena_rdf::encoded::parse_frame_text(&text) {
                        if rena_rdf::inline_term::is_canonical_inline_scalar(&term) {
                            forbidden_v7_scalars.insert(hash);
                        }
                    }
                }
                let rec_len = (rec_end - pos - RECORD_HEADER_SIZE) as u32;
                out.push((
                    hash,
                    StrLoc {
                        offset: pos,
                        len: rec_len,
                    },
                ));
                pos = rec_end;
            }
        }
    }
    Ok((pos, out, forbidden_v7_scalars))
}

enum ProbeV8Rec {
    EofOrTruncated,
    CorruptAt(u64),
    PrefixDef {
        prefix_id: u16,
        prefix: String,
        rec_end: u64,
    },
    Valid {
        hash: u128,
        rec_end: u64,
        text: String,
    },
}

fn probe_v8_record_at(
    f: &mut File,
    pos: u64,
    len_total: u64,
    prefixes: &PrefixTable,
    salt: &TenantSalt,
) -> Result<ProbeV8Rec, StorageError> {
    let Some(avail_u64) = len_total.checked_sub(pos) else {
        return Ok(ProbeV8Rec::EofOrTruncated);
    };
    if avail_u64 < RST8_MIN_FRAME_BYTES as u64 {
        return Ok(ProbeV8Rec::EofOrTruncated);
    }
    let hdr_probe = (avail_u64 as usize).min(RST8_MAX_HDR_BYTES);
    f.seek(SeekFrom::Start(pos))?;
    let mut hdr_buf = [0u8; RST8_MAX_HDR_BYTES];
    if f.read_exact(&mut hdr_buf[..hdr_probe]).is_err() {
        return Ok(ProbeV8Rec::EofOrTruncated);
    }
    let hdr = parse_v8_frame_header(&hdr_buf[..hdr_probe])?;
    let total_len = match &hdr {
        V8HeaderParse::Incomplete => return Ok(ProbeV8Rec::EofOrTruncated),
        V8HeaderParse::Plain { total_len, .. }
        | V8HeaderParse::Prefixed { total_len, .. }
        | V8HeaderParse::PrefixDef { total_len, .. } => *total_len,
    };
    let Some(rec_end) = pos.checked_add(total_len as u64) else {
        return Ok(ProbeV8Rec::EofOrTruncated);
    };
    if rec_end > len_total {
        return Ok(ProbeV8Rec::EofOrTruncated);
    }
    let copy_len = total_len.min(hdr_probe);
    let mut buf = vec![0u8; total_len];
    buf[..copy_len].copy_from_slice(&hdr_buf[..copy_len]);
    if total_len > copy_len && f.read_exact(&mut buf[copy_len..]).is_err() {
        return Ok(ProbeV8Rec::EofOrTruncated);
    }
    if let V8HeaderParse::PrefixDef {
        prefix_id,
        data_off,
        ..
    } = hdr
    {
        let crc = u32::from_le_bytes(buf[..4].try_into().unwrap());
        if crc32fast::hash(&buf[4..]) != crc {
            return Ok(ProbeV8Rec::CorruptAt(rec_end));
        }
        return match std::str::from_utf8(&buf[data_off..]) {
            Ok(p) => Ok(ProbeV8Rec::PrefixDef {
                prefix_id,
                prefix: p.to_owned(),
                rec_end,
            }),
            Err(_) => Ok(ProbeV8Rec::CorruptAt(rec_end)),
        };
    }
    match decode_verified_v8_frame(&buf, hdr, prefixes, salt, None, pos, "str_store") {
        Ok((text, hash)) => Ok(ProbeV8Rec::Valid {
            hash,
            rec_end,
            text,
        }),
        Err(_) => Ok(ProbeV8Rec::CorruptAt(rec_end)),
    }
}

fn has_valid_v8_record_after(
    f: &mut File,
    probe_pos: u64,
    len_total: u64,
    prefixes: &PrefixTable,
    salt: &TenantSalt,
) -> Result<bool, StorageError> {
    if probe_pos >= len_total {
        return Ok(false);
    }
    match probe_v8_record_at(f, probe_pos, len_total, prefixes, salt) {
        Ok(ProbeV8Rec::Valid { .. } | ProbeV8Rec::PrefixDef { .. }) => Ok(true),
        _ => Ok(false),
    }
}

fn verify_cold_collision_v8_from_file(
    f: &mut File,
    loc: StrLoc,
    covered_end: u64,
    prefixes: &PrefixTable,
    salt: &TenantSalt,
    expected_hash: u128,
    new_text: &str,
) -> Result<(), StorageError> {
    if loc.len == 0 {
        if loc.offset < RST8_HEADER_SIZE || loc.offset >= covered_end {
            return Err(crate::node::dict_cold::rdi_corrupt(
                "cold v8 str_loc offset exceeds covered_str_len",
            ));
        }
        return match probe_v8_record_at(f, loc.offset, covered_end, prefixes, salt)? {
            ProbeV8Rec::Valid { hash, text, .. } if hash == expected_hash => {
                if text != new_text {
                    return Err(StorageError::HashCollision);
                }
                Ok(())
            }
            ProbeV8Rec::Valid { .. } => Err(crate::node::dict_cold::rdi_corrupt(
                "cold v8 str_loc hash mismatch",
            )),
            _ => Err(StorageError::Corruption(format!(
                "str_store v8 cold collision record corrupt at offset {}",
                loc.offset
            ))),
        };
    }
    if loc.record_end_v8()? > covered_end {
        return Err(crate::node::dict_cold::rdi_corrupt(
            "cold str_loc exceeds covered_str_len",
        ));
    }
    if (loc.len as usize) < RST8_MIN_FRAME_BYTES {
        return Err(crate::node::dict_cold::rdi_corrupt(
            "cold v8 str_loc len < 5",
        ));
    }
    f.seek(SeekFrom::Start(loc.offset))?;
    let mut buf = vec![0u8; loc.len as usize];
    f.read_exact(&mut buf)?;
    let hdr = parse_v8_frame_header(&buf[..buf.len().min(RST8_MAX_HDR_BYTES)])?;
    let (existing, _) = decode_verified_v8_frame(
        &buf,
        hdr,
        prefixes,
        salt,
        Some(expected_hash),
        loc.offset,
        "str_store",
    )?;
    if existing != new_text {
        return Err(StorageError::HashCollision);
    }
    Ok(())
}

pub(crate) type V8StrScanResult = (u64, Vec<(u128, StrLoc)>, bool);

pub(crate) fn open_v8_header_and_scan<F>(
    f: &mut File,
    start_offset: u64,
    salt: &TenantSalt,
    prefixes: &PrefixTable,
    readonly: bool,
    cold_lookup: F,
) -> Result<Option<V8StrScanResult>, StorageError>
where
    F: FnMut(u128) -> Result<Option<StrLoc>, StorageError>,
{
    let mut len_total = f.metadata()?.len();
    let mut header_written_now = false;
    if len_total == 0 {
        if start_offset > 0 {
            return Err(crate::node::dict_cold::rdi_corrupt(
                "str_store v8 empty while start_offset > 0",
            ));
        }
        if readonly {
            return Ok(None);
        }
        f.write_all(&encode_rst8_header(salt))?;
        len_total = RST8_HEADER_SIZE;
        header_written_now = true;
    } else if len_total < RST8_HEADER_SIZE {
        return Err(StorageError::Corruption(format!(
            "str_store v8 truncated header len={len_total} < {RST8_HEADER_SIZE}"
        )));
    } else {
        let mut hdr = [0u8; RST8_HEADER_SIZE as usize];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut hdr)?;
        validate_rst8_header(&hdr, salt)?;
    }
    let scan_start = start_offset.max(RST8_HEADER_SIZE);
    if scan_start > len_total {
        return Err(crate::node::dict_cold::rdi_corrupt(format!(
            "str_store v8 len {len_total} < scan_start {scan_start}"
        )));
    }
    let (pos, out) = scan_v8_from_offset(
        f,
        start_offset,
        scan_start,
        len_total,
        prefixes,
        salt,
        cold_lookup,
    )?;
    if !readonly && pos < len_total {
        f.set_len(pos)?;
    }
    f.seek(SeekFrom::End(0))?;
    Ok(Some((pos, out, header_written_now)))
}

pub(crate) fn scan_v8_from_offset<F>(
    f: &mut File,
    start_offset: u64,
    scan_start: u64,
    len_total: u64,
    prefixes: &PrefixTable,
    salt: &TenantSalt,
    mut cold_lookup: F,
) -> Result<(u64, Vec<(u128, StrLoc)>), StorageError>
where
    F: FnMut(u128) -> Result<Option<StrLoc>, StorageError>,
{
    let mut out = Vec::new();
    let mut pos = scan_start;
    loop {
        match probe_v8_record_at(f, pos, len_total, prefixes, salt)? {
            ProbeV8Rec::EofOrTruncated => break,
            ProbeV8Rec::CorruptAt(rec_end) => {
                if has_valid_v8_record_after(f, rec_end, len_total, prefixes, salt)? {
                    return Err(StorageError::Corruption(format!(
                        "str_store v8 mid-file corruption at offset {pos}"
                    )));
                }
                break;
            }
            ProbeV8Rec::PrefixDef {
                prefix_id,
                prefix,
                rec_end,
            } => {
                prefixes.replay_def(prefix_id, &prefix)?;
                pos = rec_end;
            }
            ProbeV8Rec::Valid {
                hash,
                rec_end,
                text,
            } => {
                if start_offset > RST8_HEADER_SIZE {
                    if let Some(cold_loc) = cold_lookup(hash)? {
                        verify_cold_collision_v8_from_file(
                            f,
                            cold_loc,
                            start_offset,
                            prefixes,
                            salt,
                            hash,
                            &text,
                        )?;
                    }
                }
                let rec_len = u32::try_from(rec_end - pos).map_err(|_| {
                    StorageError::Corruption("str_store v8 record len overflow u32".into())
                })?;
                out.push((
                    hash,
                    StrLoc {
                        offset: pos,
                        len: rec_len,
                    },
                ));
                pos = rec_end;
            }
        }
    }
    Ok((pos, out))
}
