#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` RDF 1.2 伴生冷层格式定义（`RTT v1` + `RRX v1`）与 64 KiB 首尾双摘要校验

use crate::cold::region::ColdRegion;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{compute_bloom_block_count, BLOOM_BLOCK_BYTES};
use crate::node::rdf12_cold::rdf12_corrupt;
use crate::node::tt_store::TtRecord;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const RTT_MAGIC: [u8; 4] = *b"RTT1";
pub const RTT_END_MAGIC: [u8; 8] = *b"RTT1END!";
pub const RRX_MAGIC: [u8; 4] = *b"RRX1";
pub const RRX_END_MAGIC: [u8; 8] = *b"RRX1END!";
pub const RDF12_COLD_VERSION: u16 = 1;
pub const FLAG_CHECKPOINT_BOUND: u16 = 0x0001;

pub const HDR_SIZE: usize = 128;
pub const FOOTER_SIZE: usize = 24;
pub const BLK_HDR_SIZE: usize = 16;

pub const RTT_REC_SIZE: usize = 72; // tt_hash(16)+s(16)+p(16)+o(16)+flags(8)
pub const RTT_BLOCK_CAP: usize = 48; // 16 + 48*72 = 3472B
pub const RTT_DIR_SIZE: usize = 40; // first(16)+last(16)+off(8)

pub const RRX_REC_SIZE: usize = 32; // tt_hash(16)+reifier_id(8)+graph_id(8)
pub const RRX_BLOCK_CAP: usize = 120; // 16 + 120*32 = 3856B
pub const RRX_DIR_SIZE: usize = 72; // first_key(32)+last_key(32)+off(8)

const DIGEST_WINDOW: usize = 64 * 1024;
const IO_SCRATCH: usize = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Rdf12Header {
    pub flags: u16,
    pub super_gen: u64,
    pub salt_fingerprint: [u8; 16],
    pub covered_len: u64,
    pub head64k_crc: u32,
    pub tail64k_crc: u32,
    pub entry_count: u64,
    pub block_count: u32,
    pub bloom_blocks: u32,
    pub data_off: u64,
    pub bloom_off: u64,
    pub dir_off: u64,
    pub dir_len: u64,
}

#[derive(Clone, Copy)]
pub struct FormatSpec {
    pub magic: [u8; 4],
    pub end_magic: [u8; 8],
    pub rec_size: usize,
    pub block_cap: usize,
    pub dir_size: usize,
}

pub const RTT_SPEC: FormatSpec = FormatSpec {
    magic: RTT_MAGIC,
    end_magic: RTT_END_MAGIC,
    rec_size: RTT_REC_SIZE,
    block_cap: RTT_BLOCK_CAP,
    dir_size: RTT_DIR_SIZE,
};

pub const RRX_SPEC: FormatSpec = FormatSpec {
    magic: RRX_MAGIC,
    end_magic: RRX_END_MAGIC,
    rec_size: RRX_REC_SIZE,
    block_cap: RRX_BLOCK_CAP,
    dir_size: RRX_DIR_SIZE,
};

#[inline]
pub(crate) fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
#[inline]
pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline]
pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
#[inline]
pub(crate) fn u128_at(b: &[u8], o: usize) -> u128 {
    u128::from_le_bytes(b[o..o + 16].try_into().unwrap())
}
#[inline]
pub(crate) fn rrx_key_at(b: &[u8], o: usize) -> (u128, u64, u64) {
    (u128_at(b, o), u64_at(b, o + 16), u64_at(b, o + 24))
}

#[inline]
pub fn hash_u128_key(k: u128) -> (u64, u64) {
    let lo = crate::node::dict_cold::bloom::splitmix64(k as u64);
    let hi = crate::node::dict_cold::bloom::splitmix64(((k >> 64) as u64) ^ 0x9e37_79b9_7f4a_7c15);
    (lo, hi)
}

#[inline]
pub fn block_entry_count(total: u64, bidx: u32, cap: usize) -> usize {
    total
        .saturating_sub((bidx as u64).saturating_mul(cap as u64))
        .min(cap as u64) as usize
}

/// 读取文件前 64 KiB 与截止 `covered_len` 处末尾 64 KiB 的 CRC32 双摘要
pub fn compute_head_tail_64k_digests(
    path: &Path,
    covered_len: u64,
) -> Result<(u32, u32), StorageError> {
    if covered_len == 0 {
        return Ok((0, 0));
    }
    let mut f = File::open(path)?;
    let actual_len = f.metadata()?.len();
    if actual_len < covered_len {
        return Err(rdf12_corrupt("backing file shorter than covered_len"));
    }
    let head_len = (covered_len as usize).min(DIGEST_WINDOW);
    let mut buf = vec![0u8; head_len];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    let head_crc = crc32fast::hash(&buf);

    let tail_off = covered_len.saturating_sub(DIGEST_WINDOW as u64);
    let tail_len = (covered_len - tail_off) as usize;
    buf.resize(tail_len, 0);
    f.seek(SeekFrom::Start(tail_off))?;
    f.read_exact(&mut buf)?;
    let tail_crc = crc32fast::hash(&buf);
    Ok((head_crc, tail_crc))
}

pub fn encode_header(
    h: &Rdf12Header,
    spec: &FormatSpec,
    data_len: u64,
    meta_crc32: u32,
) -> [u8; HDR_SIZE] {
    let mut b = [0u8; HDR_SIZE];
    b[0..4].copy_from_slice(&spec.magic);
    b[4..6].copy_from_slice(&RDF12_COLD_VERSION.to_le_bytes());
    b[6..8].copy_from_slice(&h.flags.to_le_bytes());
    b[8..16].copy_from_slice(&h.super_gen.to_le_bytes());
    b[16..32].copy_from_slice(&h.salt_fingerprint);
    b[32..40].copy_from_slice(&h.covered_len.to_le_bytes());
    b[40..44].copy_from_slice(&h.head64k_crc.to_le_bytes());
    b[44..48].copy_from_slice(&h.tail64k_crc.to_le_bytes());
    b[48..56].copy_from_slice(&h.entry_count.to_le_bytes());
    b[56..60].copy_from_slice(&h.block_count.to_le_bytes());
    b[60..64].copy_from_slice(&h.bloom_blocks.to_le_bytes());
    b[64..72].copy_from_slice(&h.data_off.to_le_bytes());
    b[72..80].copy_from_slice(&data_len.to_le_bytes());
    b[80..88].copy_from_slice(&h.bloom_off.to_le_bytes());
    b[88..96].copy_from_slice(&h.dir_off.to_le_bytes());
    b[96..104].copy_from_slice(&h.dir_len.to_le_bytes());
    b[104..108].copy_from_slice(&meta_crc32.to_le_bytes());
    let hcrc = crc32fast::hash(&b[0..124]);
    b[124..128].copy_from_slice(&hcrc.to_le_bytes());
    b
}

pub fn validate_meta(region: &ColdRegion, spec: &FormatSpec) -> Result<Rdf12Header, StorageError> {
    if region.len() < (HDR_SIZE + FOOTER_SIZE) as u64 {
        return Err(rdf12_corrupt("file truncated"));
    }
    let mut scratch = Vec::new();
    let hb = region.read_slice_or(0, HDR_SIZE, &mut scratch)?;
    if hb[0..4] != spec.magic
        || u16_at(hb, 4) != RDF12_COLD_VERSION
        || (u16_at(hb, 6) & !FLAG_CHECKPOINT_BOUND) != 0
        || crc32fast::hash(&hb[0..124]) != u32_at(hb, 124)
    {
        return Err(rdf12_corrupt("invalid header magic/version/crc"));
    }
    let (entry_count, block_count, bloom_blocks) = (u64_at(hb, 48), u32_at(hb, 56), u32_at(hb, 60));
    let (data_off, data_len) = (u64_at(hb, 64), u64_at(hb, 72));
    let (bloom_off, dir_off, dir_len) = (u64_at(hb, 80), u64_at(hb, 88), u64_at(hb, 96));
    let exp_blocks = entry_count.div_ceil(spec.block_cap as u64);
    let exp_bloom_len = (bloom_blocks as u64) * (BLOOM_BLOCK_BYTES as u64);
    if block_count as u64 != exp_blocks
        || bloom_blocks < compute_bloom_block_count(entry_count)?
        || data_off != HDR_SIZE as u64
        || bloom_off != data_off + data_len
        || dir_off != bloom_off + exp_bloom_len
        || dir_len != exp_blocks * (spec.dir_size as u64)
        || dir_off + dir_len + FOOTER_SIZE as u64 != region.len()
    {
        return Err(rdf12_corrupt("section geometry mismatch"));
    }
    let meta_crc = u32_at(hb, 104);
    let salt_fp: [u8; 16] = hb[16..32].try_into().unwrap();
    let hdr = Rdf12Header {
        flags: u16_at(hb, 6),
        super_gen: u64_at(hb, 8),
        salt_fingerprint: salt_fp,
        covered_len: u64_at(hb, 32),
        head64k_crc: u32_at(hb, 40),
        tail64k_crc: u32_at(hb, 44),
        entry_count,
        block_count,
        bloom_blocks,
        data_off,
        bloom_off,
        dir_off,
        dir_len,
    };
    let footer = region.read_slice_or(dir_off + dir_len, FOOTER_SIZE, &mut scratch)?;
    if u64_at(footer, 0) != region.len()
        || u64_at(footer, 8) != entry_count
        || footer[16..24] != spec.end_magic
    {
        return Err(rdf12_corrupt("footer mismatch"));
    }
    let mut crc = crc32fast::Hasher::new();
    let (mut rem, mut off) = (exp_bloom_len, bloom_off);
    while rem > 0 {
        let take = (rem as usize).min(IO_SCRATCH);
        let sl = region.read_slice_or(off, take, &mut scratch)?;
        crc.update(sl);
        rem -= take as u64;
        off += take as u64;
    }
    let (mut drem, mut doff) = (dir_len, dir_off);
    let (mut prev_rtt, mut prev_rrx): (Option<u128>, Option<(u128, u64, u64)>) = (None, None);
    let dir_chunk = (IO_SCRATCH - (IO_SCRATCH % spec.dir_size)).max(spec.dir_size);
    while drem > 0 {
        let take = (drem as usize).min(dir_chunk);
        let sl = region.read_slice_or(doff, take, &mut scratch)?;
        crc.update(sl);
        for d in sl.chunks_exact(spec.dir_size) {
            if spec.magic == RTT_MAGIC {
                let (f, l) = (u128_at(d, 0), u128_at(d, 16));
                if f > l || prev_rtt.is_some_and(|pl| f <= pl) {
                    return Err(rdf12_corrupt("RTT dir bounds order invalid"));
                }
                prev_rtt = Some(l);
            } else {
                let (f, l) = (rrx_key_at(d, 0), rrx_key_at(d, 32));
                if f > l || prev_rrx.is_some_and(|pl| f <= pl) {
                    return Err(rdf12_corrupt("RRX dir bounds order invalid"));
                }
                prev_rrx = Some(l);
            }
        }
        drem -= take as u64;
        doff += take as u64;
    }
    if crc.finalize() != meta_crc {
        return Err(rdf12_corrupt("bloom/dir CRC32 mismatch"));
    }
    Ok(hdr)
}

pub(crate) fn decode_block_header_and_check_crc(
    blk: &[u8],
    want_cnt: usize,
    rec_size: usize,
) -> Result<(), StorageError> {
    if blk.len() != BLK_HDR_SIZE + want_cnt * rec_size
        || u32_at(blk, 0) as usize != want_cnt
        || u64_at(blk, 8) != 0
    {
        return Err(rdf12_corrupt("block header mismatch"));
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&blk[0..4]);
    h.update(&blk[8..16]);
    h.update(&blk[BLK_HDR_SIZE..]);
    if h.finalize() != u32_at(blk, 4) {
        return Err(rdf12_corrupt("block CRC32 mismatch"));
    }
    Ok(())
}

pub(crate) fn decode_rtt_block(
    blk: &[u8],
    want_cnt: usize,
) -> Result<Vec<(u128, TtRecord)>, StorageError> {
    decode_block_header_and_check_crc(blk, want_cnt, RTT_REC_SIZE)?;
    let mut out = Vec::with_capacity(want_cnt);
    let mut prev: Option<u128> = None;
    for c in blk[BLK_HDR_SIZE..].chunks_exact(RTT_REC_SIZE) {
        let th = u128_at(c, 0);
        if prev.is_some_and(|p| th <= p) {
            return Err(rdf12_corrupt("RTT block key order invalid"));
        }
        prev = Some(th);
        let rec = TtRecord::from_bytes(c[16..72].try_into().unwrap());
        if !TtRecord::is_valid_flags(rec.flags) {
            return Err(rdf12_corrupt("RTT record invalid flags"));
        }
        out.push((th, rec));
    }
    Ok(out)
}

pub(crate) fn decode_rrx_block(
    blk: &[u8],
    want_cnt: usize,
) -> Result<Vec<(u128, u64, u64)>, StorageError> {
    decode_block_header_and_check_crc(blk, want_cnt, RRX_REC_SIZE)?;
    let mut out = Vec::with_capacity(want_cnt);
    let mut prev: Option<(u128, u64, u64)> = None;
    for c in blk[BLK_HDR_SIZE..].chunks_exact(RRX_REC_SIZE) {
        let k = rrx_key_at(c, 0);
        if prev.is_some_and(|p| k <= p) {
            return Err(rdf12_corrupt("RRX block key order invalid"));
        }
        prev = Some(k);
        out.push(k);
    }
    Ok(out)
}
