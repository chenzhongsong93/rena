//! `#194` `RST8` 字符串仓 $O(1)$ 堆内存流式全帧完整性校验

#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

use super::str_prefix::{
    decode_verified_v8_frame, parse_v8_frame_header, validate_rst8_header, PrefixTable,
    V8HeaderParse, RST8_HEADER_SIZE, RST8_MAX_HDR_BYTES, RST8_MIN_FRAME_BYTES,
};
use crate::error::StorageError;
use rena_rdf::encoded::TenantSalt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

fn err_at(msg: &str, pos: u64) -> StorageError {
    StorageError::Corruption(format!("str_store v8 {msg} at offset {pos}"))
}

fn read_uleb_hdr(
    rdr: &mut BufReader<File>,
    hdr_buf: &mut [u8; RST8_MAX_HDR_BYTES],
    hdr_len: &mut usize,
    avail: u64,
    pos: u64,
) -> Result<(), StorageError> {
    for _ in 0..5 {
        if (*hdr_len as u64) >= avail || *hdr_len >= RST8_MAX_HDR_BYTES {
            return Err(err_at("truncated varint header", pos));
        }
        rdr.read_exact(&mut hdr_buf[*hdr_len..*hdr_len + 1])?;
        let b = hdr_buf[*hdr_len];
        *hdr_len += 1;
        if (b & 0x80) == 0 {
            return Ok(());
        }
    }
    Err(err_at("varint header exceeds 5 bytes", pos))
}

fn read_v8_frame_into(
    rdr: &mut BufReader<File>,
    avail: u64,
    pos: u64,
    frame_buf: &mut Vec<u8>,
) -> Result<V8HeaderParse, StorageError> {
    if avail < RST8_MIN_FRAME_BYTES as u64 {
        return Err(err_at("truncated frame tail", pos));
    }
    let mut hdr_buf = [0u8; RST8_MAX_HDR_BYTES];
    rdr.read_exact(&mut hdr_buf[..RST8_MIN_FRAME_BYTES])?;
    let mut hdr_len = RST8_MIN_FRAME_BYTES;
    let tag = hdr_buf[4];
    match tag & 0xC0 {
        0x00 => {
            if tag == 0x3F {
                read_uleb_hdr(rdr, &mut hdr_buf, &mut hdr_len, avail, pos)?;
            }
        }
        0x40 => {
            if avail < 7 {
                return Err(err_at("truncated prefixed header", pos));
            }
            rdr.read_exact(&mut hdr_buf[5..7])?;
            hdr_len = 7;
            if tag == 0x7F {
                read_uleb_hdr(rdr, &mut hdr_buf, &mut hdr_len, avail, pos)?;
            }
        }
        0x80 => {
            if avail < 8 {
                return Err(err_at("truncated PREFIX_DEF", pos));
            }
            rdr.read_exact(&mut hdr_buf[5..8])?;
            hdr_len = 8;
        }
        _ => return Err(err_at("unknown frame tag", pos)),
    }
    let hdr = parse_v8_frame_header(&hdr_buf[..hdr_len])?;
    let total_len = match hdr {
        V8HeaderParse::Incomplete => return Err(err_at("incomplete frame header", pos)),
        V8HeaderParse::Plain { total_len, .. }
        | V8HeaderParse::Prefixed { total_len, .. }
        | V8HeaderParse::PrefixDef { total_len, .. } => total_len,
    };
    if total_len < hdr_len || (total_len as u64) > avail {
        return Err(err_at("truncated payload", pos));
    }
    frame_buf.resize(total_len, 0);
    frame_buf[..hdr_len].copy_from_slice(&hdr_buf[..hdr_len]);
    if total_len > hdr_len {
        rdr.read_exact(&mut frame_buf[hdr_len..])?;
    }
    Ok(hdr)
}

/// `#194` $O(1)$ 堆内存流式校验 `str_store.dat` (`RST8`) 全部帧 CRC32、UTF-8、前缀表与 SipHash
pub(crate) fn verify_v8_str_store_streaming(
    path: &Path,
    salt: &TenantSalt,
    covered_str_len: u64,
) -> Result<(), StorageError> {
    if !path.exists() {
        if covered_str_len > 0 {
            return Err(StorageError::Corruption(format!(
                "str_store.dat missing while covered_str_len={covered_str_len}"
            )));
        }
        return Ok(());
    }
    let f = File::open(path)?;
    let len_total = f.metadata()?.len();
    if len_total == 0 {
        if covered_str_len > 0 {
            return Err(StorageError::Corruption(format!(
                "str_store.dat empty while covered_str_len={covered_str_len}"
            )));
        }
        return Ok(());
    }
    if len_total < RST8_HEADER_SIZE || len_total < covered_str_len {
        return Err(StorageError::Corruption(format!(
            "str_store v8 len {len_total} < required min ({RST8_HEADER_SIZE} / {covered_str_len})"
        )));
    }
    let mut rdr = BufReader::with_capacity(64 * 1024, f);
    let mut file_hdr = [0u8; RST8_HEADER_SIZE as usize];
    rdr.read_exact(&mut file_hdr)?;
    validate_rst8_header(&file_hdr, salt)?;

    let prefixes = PrefixTable::new();
    let mut frame_buf = Vec::with_capacity(4096);
    let mut pos = RST8_HEADER_SIZE;
    while pos < len_total {
        let avail = len_total - pos;
        let hdr = read_v8_frame_into(&mut rdr, avail, pos, &mut frame_buf)?;
        let total_len = frame_buf.len();
        match hdr {
            V8HeaderParse::PrefixDef {
                prefix_id,
                data_off,
                ..
            } => {
                let crc = u32::from_le_bytes(frame_buf[..4].try_into().unwrap());
                if crc32fast::hash(&frame_buf[4..]) != crc {
                    return Err(err_at("PREFIX_DEF crc mismatch", pos));
                }
                let pfx = std::str::from_utf8(&frame_buf[data_off..])
                    .map_err(|_| err_at("PREFIX_DEF utf-8 invalid", pos))?;
                prefixes.replay_def(prefix_id, pfx)?;
            }
            _ => {
                let _ = decode_verified_v8_frame(
                    &frame_buf,
                    hdr,
                    &prefixes,
                    salt,
                    None,
                    pos,
                    "str_store",
                )?;
            }
        }
        pos += total_len as u64;
    }
    Ok(())
}
