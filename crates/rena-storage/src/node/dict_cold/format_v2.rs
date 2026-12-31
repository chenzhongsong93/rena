//! `#194` `RDIC v2` 压缩冷词典二进制格式与块级编解码（支持 `mode 0/1/2` 与 `FLAG_ALLOW_TOMBSTONES`）

use crate::error::StorageError;
use crate::node::dict_cold::bloom::{compute_bloom_block_count, BLOOM_BLOCK_BYTES};
use crate::node::dict_cold::format::{
    RdicHeader, SectionTable, FLAG_CHECKPOINT_BOUND, FLAG_INLINE_SCALARS, RDIC_DATA_START_OFF,
    RDIC_FOOTER_SIZE,
};
use crate::node::dict_cold::{rdi_corrupt, DICT_TOMBSTONE_SENTINEL};
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use rena_rdf::encoded::{
    TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE, TAG_TRIPLE_TERM,
};

pub const RDIC_VERSION_V2: u16 = 2;
pub const FLAG_V8_NO_DIGEST: u16 = 0x0004;
pub const FLAG_ALLOW_TOMBSTONES: u16 = 0x0008;
pub const FLAG_V8_OMIT_STR_INDEX: u16 = 0x0010;
pub const RDIC_V2_SUPPORTED_FLAGS: u16 = FLAG_CHECKPOINT_BOUND
    | FLAG_INLINE_SCALARS
    | FLAG_V8_NO_DIGEST
    | FLAG_ALLOW_TOMBSTONES
    | FLAG_V8_OMIT_STR_INDEX;

pub const FWD_BLOCK_CAP_V2: usize = 64;
pub const STR_BLOCK_CAP_V2: usize = 128;
pub const FWD_DIR_ENTRY_SIZE_V2: usize = 52; // first_key(40) + block_crc32(4) + byte_off_u48(6) + byte_len(2)
pub const STR_DIR_ENTRY_SIZE_V2: usize = 32; // first_hash_be(16) + byte_off(8) + byte_len(4) + block_crc32(4)
const MAX_U48: u64 = (1u64 << 48) - 1;

#[inline]
pub(crate) fn push_uleb128_u64(dst: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            dst.push(byte);
            break;
        }
        dst.push(byte | 0x80);
    }
}

#[inline]
pub(crate) fn read_uleb128_u64(src: &[u8], pos: &mut usize) -> Result<u64, StorageError> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for i in 0..10 {
        if *pos >= src.len() {
            return Err(rdi_corrupt("rdic v2 uleb128 truncated"));
        }
        let byte = src[*pos];
        *pos += 1;
        if i == 9 && (byte & !0x01) != 0 {
            return Err(rdi_corrupt("rdic v2 uleb128 overflows u64"));
        }
        val |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            if i > 0 && byte == 0 {
                return Err(rdi_corrupt("rdic v2 non-canonical trailing zero uleb128"));
            }
            return Ok(val);
        }
        shift += 7;
    }
    Err(rdi_corrupt("rdic v2 uleb128 exceeds 10 bytes"))
}

#[inline]
pub(crate) fn encode_fwd_dir_v2(
    first_key: &[u8; 40],
    block_crc32: u32,
    byte_off: u64,
    byte_len: u16,
) -> Result<[u8; FWD_DIR_ENTRY_SIZE_V2], StorageError> {
    if byte_off > MAX_U48 {
        return Err(rdi_corrupt("rdic v2 fwd byte_off exceeds u48"));
    }
    let mut out = [0u8; FWD_DIR_ENTRY_SIZE_V2];
    out[0..40].copy_from_slice(first_key);
    out[40..44].copy_from_slice(&block_crc32.to_le_bytes());
    let ob = byte_off.to_le_bytes();
    out[44..50].copy_from_slice(&ob[..6]);
    out[50..52].copy_from_slice(&byte_len.to_le_bytes());
    Ok(out)
}

#[inline]
pub fn decode_fwd_dir_v2(rec: &[u8]) -> ([u8; 40], u32, u64, usize) {
    let first_key: [u8; 40] = rec[0..40].try_into().unwrap();
    let crc = u32::from_le_bytes(rec[40..44].try_into().unwrap());
    let mut ob = [0u8; 8];
    ob[..6].copy_from_slice(&rec[44..50]);
    let off = u64::from_le_bytes(ob);
    let len = u16::from_le_bytes(rec[50..52].try_into().unwrap()) as usize;
    (first_key, crc, off, len)
}

#[inline]
pub(crate) fn encode_str_dir_v2(
    first_hash_be: &[u8; 16],
    byte_off: u64,
    byte_len: u32,
    block_crc32: u32,
) -> [u8; STR_DIR_ENTRY_SIZE_V2] {
    let mut out = [0u8; STR_DIR_ENTRY_SIZE_V2];
    out[0..16].copy_from_slice(first_hash_be);
    out[16..24].copy_from_slice(&byte_off.to_le_bytes());
    out[24..28].copy_from_slice(&byte_len.to_le_bytes());
    out[28..32].copy_from_slice(&block_crc32.to_le_bytes());
    out
}

#[inline]
pub fn decode_str_dir_v2(rec: &[u8]) -> ([u8; 16], u64, usize, u32) {
    let first_hash_be: [u8; 16] = rec[0..16].try_into().unwrap();
    let off = u64::from_le_bytes(rec[16..24].try_into().unwrap());
    let len = u32::from_le_bytes(rec[24..28].try_into().unwrap()) as usize;
    let crc = u32::from_le_bytes(rec[28..32].try_into().unwrap());
    (first_hash_be, off, len, crc)
}

pub(crate) fn validate_header_and_sections_v2(
    h: &RdicHeader,
    s: &SectionTable,
    file_len: u64,
) -> Result<(), StorageError> {
    if (h.flags & FLAG_CHECKPOINT_BOUND) != 0 {
        if h.covered_nodes_pages <= 1 && h.fwd_count != 0 {
            return Err(rdi_corrupt(
                "checkpoint rdic v2 has fwd_count != 0 for empty nodes",
            ));
        }
        if h.covered_str_len == 0 && h.str_count != 0 {
            return Err(rdi_corrupt(
                "checkpoint rdic v2 has str_count != 0 for empty str_store",
            ));
        }
    }
    let exp_fwd_blocks = if h.fwd_count == 0 {
        0
    } else {
        u32::try_from(h.fwd_count.div_ceil(FWD_BLOCK_CAP_V2 as u64))
            .map_err(|_| rdi_corrupt("rdic v2 fwd_block_count overflow"))?
    };
    let exp_fwd_bloom = compute_bloom_block_count(h.fwd_count)?;
    if h.fwd_block_count != exp_fwd_blocks || h.fwd_bloom_blocks != exp_fwd_bloom {
        return Err(rdi_corrupt("rdic v2 fwd block or bloom count mismatch"));
    }
    let exp_str_blocks = if h.str_count == 0 {
        0
    } else {
        u32::try_from(h.str_count.div_ceil(STR_BLOCK_CAP_V2 as u64))
            .map_err(|_| rdi_corrupt("rdic v2 str_block_count overflow"))?
    };
    let exp_str_bloom = compute_bloom_block_count(h.str_count)?;
    if h.str_block_count != exp_str_blocks || h.str_bloom_blocks != exp_str_bloom {
        return Err(rdi_corrupt("rdic v2 str block or bloom count mismatch"));
    }

    let min_fwd_data = (h.fwd_block_count as u64) * 4;
    let exp_fwd_dir = (h.fwd_block_count as u64) * (FWD_DIR_ENTRY_SIZE_V2 as u64);
    let exp_fwd_bloom_len = (h.fwd_bloom_blocks as u64) * (BLOOM_BLOCK_BYTES as u64);
    let min_str_data = (h.str_block_count as u64) * 2;
    let exp_str_dir = (h.str_block_count as u64) * (STR_DIR_ENTRY_SIZE_V2 as u64);
    let exp_str_bloom_len = (h.str_bloom_blocks as u64) * (BLOOM_BLOCK_BYTES as u64);

    if (h.fwd_count == 0 && s[0].len != 0)
        || (h.fwd_count > 0 && s[0].len < min_fwd_data)
        || s[1].len != exp_fwd_dir
        || s[2].len != exp_fwd_bloom_len
        || (h.str_count == 0 && s[3].len != 0)
        || (h.str_count > 0 && s[3].len < min_str_data)
        || s[4].len != exp_str_dir
        || s[5].len != exp_str_bloom_len
    {
        return Err(rdi_corrupt("rdic v2 section length constraint mismatch"));
    }

    let mut cursor = RDIC_DATA_START_OFF;
    let footer_start = file_len - RDIC_FOOTER_SIZE as u64;
    for (i, sec) in s.iter().enumerate() {
        if sec.len == 0 {
            if sec.offset != 0 && sec.offset != cursor {
                return Err(rdi_corrupt(format!(
                    "rdic v2 empty section {i} invalid offset"
                )));
            }
        } else {
            if sec.offset != cursor {
                return Err(rdi_corrupt(format!(
                    "rdic v2 section {i} offset {} != expected contiguous {cursor}",
                    sec.offset
                )));
            }
            cursor = cursor
                .checked_add(sec.len)
                .ok_or_else(|| rdi_corrupt("rdic v2 section offset overflow"))?;
            if cursor > footer_start {
                return Err(rdi_corrupt("rdic v2 section extends into footer"));
            }
        }
    }
    if cursor != footer_start {
        return Err(rdi_corrupt(format!(
            "rdic v2 section end {cursor} != footer_start {footer_start}"
        )));
    }
    Ok(())
}

#[inline]
fn common_prefix(a: &[u8], b: &[u8], max_cap: usize) -> usize {
    a.iter()
        .zip(b.iter())
        .take(max_cap)
        .take_while(|(x, y)| x == y)
        .count()
}

#[inline]
fn strip_term_tag(id: TermId) -> u64 {
    if id == DICT_TOMBSTONE_SENTINEL {
        DICT_TOMBSTONE_SENTINEL
    } else {
        id & !(0x7u64 << 61)
    }
}

#[inline]
fn id_fits_tagless(id: TermId, expected_tag: u8) -> bool {
    id == DICT_TOMBSTONE_SENTINEL
        || ((id >> 61) == u64::from(expected_tag) && (id & !(0x7u64 << 61)) != 0)
}

pub fn encode_fwd_block_v2(
    recs: &[([u8; 40], TermId)],
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    out.clear();
    if recs.is_empty() || recs.len() > FWD_BLOCK_CAP_V2 {
        return Err(rdi_corrupt("rdic v2 fwd block count out of range"));
    }
    for w in recs.windows(2) {
        if w[0].0 >= w[1].0 {
            return Err(rdi_corrupt("rdic v2 fwd block input not strictly sorted"));
        }
    }
    let first_tag = recs[0].0[0];
    let can_hash_mode0 = matches!(
        first_tag,
        TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH | TAG_TRIPLE_TERM
    ) && recs.iter().all(|(k, id)| {
        k[0] == first_tag
            && k[1..8] == [0u8; 7]
            && k[24..40] == [0u8; 16]
            && id_fits_tagless(*id, first_tag)
    });
    if can_hash_mode0 {
        let last = &recs.last().unwrap().0;
        let pl = common_prefix(&recs[0].0[8..16], &last[8..16], 8);
        out.extend_from_slice(&[recs.len() as u8, 0, first_tag, pl as u8]);
        out.extend_from_slice(&recs[0].0[8..8 + pl]);
        for (k, id) in recs {
            out.extend_from_slice(&k[8 + pl..24]);
            push_uleb128_u64(out, strip_term_tag(*id));
        }
        return Ok(());
    }
    let can_inline_mode1 = first_tag == TAG_LITERAL_INLINE
        && recs.iter().all(|(k, id)| {
            k[0] == TAG_LITERAL_INLINE && k[1..8] == [0u8; 7] && id_fits_tagless(*id, first_tag)
        });
    if can_inline_mode1 {
        out.extend_from_slice(&[recs.len() as u8, 1, TAG_LITERAL_INLINE, 0]);
        let mut prev_trimmed: &[u8] = &[];
        for (k, id) in recs {
            let payload = &k[8..40];
            let trimmed_len = payload.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let trimmed = &payload[..trimmed_len];
            let shared = common_prefix(prev_trimmed, trimmed, 32);
            let unshared = &trimmed[shared..];
            out.push(shared as u8);
            out.push(unshared.len() as u8);
            out.extend_from_slice(unshared);
            push_uleb128_u64(out, strip_term_tag(*id));
            prev_trimmed = trimmed;
        }
        return Ok(());
    }
    out.extend_from_slice(&[recs.len() as u8, 2, 0, 0]);
    for (k, id) in recs {
        out.extend_from_slice(k);
        push_uleb128_u64(out, *id);
    }
    Ok(())
}

pub fn decode_fwd_block_v2_into(
    block: &[u8],
    expected_count: usize,
    expected_first: Option<&[u8; 40]>,
    allow_tombstones: bool,
    out: &mut Vec<([u8; 40], TermId)>,
) -> Result<(), StorageError> {
    out.clear();
    if block.len() < 4 {
        return Err(rdi_corrupt("rdic v2 fwd block < 4B"));
    }
    let count = usize::from(block[0]);
    let (mode, meta0, meta1) = (block[1], block[2], block[3]);
    if count == 0 || count > FWD_BLOCK_CAP_V2 || count != expected_count {
        return Err(rdi_corrupt("rdic v2 fwd block count mismatch"));
    }
    let mut pos = 4usize;
    let mut prev_key: Option<[u8; 40]> = None;
    let mut prev_inline = [0u8; 32];
    let mut prev_trimmed_len = 0usize;
    let prefix_slice = if mode == 0 {
        if !matches!(
            meta0,
            TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH | TAG_TRIPLE_TERM
        ) || usize::from(meta1) > 8
        {
            return Err(rdi_corrupt("rdic v2 fwd mode 0 invalid meta"));
        }
        let pl = usize::from(meta1);
        if pos + pl > block.len() {
            return Err(rdi_corrupt("rdic v2 fwd mode 0 prefix truncated"));
        }
        let sl = &block[pos..pos + pl];
        pos += pl;
        sl
    } else {
        &[]
    };

    for i in 0..count {
        let mut key = [0u8; 40];
        match mode {
            0 => {
                let sfx_len = 16 - prefix_slice.len();
                if pos + sfx_len > block.len() {
                    return Err(rdi_corrupt("rdic v2 fwd mode 0 entry truncated"));
                }
                key[0] = meta0;
                key[8..8 + prefix_slice.len()].copy_from_slice(prefix_slice);
                key[8 + prefix_slice.len()..24].copy_from_slice(&block[pos..pos + sfx_len]);
                pos += sfx_len;
            }
            1 => {
                if meta0 != TAG_LITERAL_INLINE || meta1 != 0 || pos + 2 > block.len() {
                    return Err(rdi_corrupt("rdic v2 fwd mode 1 header or entry truncated"));
                }
                let shared = usize::from(block[pos]);
                let unshared_len = usize::from(block[pos + 1]);
                pos += 2;
                if shared > prev_trimmed_len
                    || shared + unshared_len > 32
                    || pos + unshared_len > block.len()
                {
                    return Err(rdi_corrupt("rdic v2 fwd mode 1 invalid delta bounds"));
                }
                let mut cur = [0u8; 32];
                cur[..shared].copy_from_slice(&prev_inline[..shared]);
                cur[shared..shared + unshared_len].copy_from_slice(&block[pos..pos + unshared_len]);
                pos += unshared_len;
                key[0] = TAG_LITERAL_INLINE;
                key[8..40].copy_from_slice(&cur);
                prev_inline = cur;
                prev_trimmed_len = shared + unshared_len;
            }
            2 => {
                if meta0 != 0 || meta1 != 0 || pos + 40 > block.len() {
                    return Err(rdi_corrupt("rdic v2 fwd mode 2 entry truncated"));
                }
                key.copy_from_slice(&block[pos..pos + 40]);
                pos += 40;
            }
            _ => return Err(rdi_corrupt("rdic v2 unknown fwd block mode")),
        }
        let raw_id = read_uleb128_u64(block, &mut pos)?;
        let id = if mode == 0 || mode == 1 {
            if raw_id == DICT_TOMBSTONE_SENTINEL {
                DICT_TOMBSTONE_SENTINEL
            } else {
                if (raw_id >> 61) != 0 {
                    return Err(rdi_corrupt(
                        "rdic v2 mode 0/1 tagless id has non-zero top 3 bits",
                    ));
                }
                (u64::from(meta0) << 61) | raw_id
            }
        } else {
            raw_id
        };
        if !allow_tombstones && id == DICT_TOMBSTONE_SENTINEL {
            return Err(rdi_corrupt("clean RDIC v2 fwd block contains sentinel 0"));
        }
        if i == 0 {
            if let Some(ef) = expected_first {
                if &key != ef {
                    return Err(rdi_corrupt("rdic v2 fwd first_key != dir entry"));
                }
            }
        }
        if let Some(p) = prev_key {
            if p >= key {
                return Err(rdi_corrupt("rdic v2 fwd keys not strictly sorted"));
            }
        }
        prev_key = Some(key);
        out.push((key, id));
    }
    if pos != block.len() {
        return Err(rdi_corrupt("rdic v2 fwd block trailing garbage"));
    }
    Ok(())
}

pub(crate) fn encode_str_block_v2(
    recs: &[(u128, StrLoc)],
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    out.clear();
    if recs.is_empty() || recs.len() > STR_BLOCK_CAP_V2 {
        return Err(rdi_corrupt("rdic v2 str block count out of range"));
    }
    for w in recs.windows(2) {
        if w[0].0.to_be_bytes() >= w[1].0.to_be_bytes() {
            return Err(rdi_corrupt("rdic v2 str block input not strictly sorted"));
        }
    }
    let first_be = recs[0].0.to_be_bytes();
    let last_be = recs.last().unwrap().0.to_be_bytes();
    let pl = common_prefix(&first_be[..8], &last_be[..8], 8);
    out.push(recs.len() as u8);
    out.push(pl as u8);
    out.extend_from_slice(&first_be[..pl]);
    for (h, loc) in recs {
        out.extend_from_slice(&h.to_be_bytes()[pl..16]);
        push_uleb128_u64(out, loc.offset);
        push_uleb128_u64(out, u64::from(loc.len));
    }
    Ok(())
}

pub(crate) fn decode_str_block_v2_into(
    block: &[u8],
    expected_count: usize,
    expected_first: Option<&[u8; 16]>,
    out: &mut Vec<(u128, StrLoc)>,
) -> Result<(), StorageError> {
    out.clear();
    if block.len() < 2 {
        return Err(rdi_corrupt("rdic v2 str block < 2B"));
    }
    let count = usize::from(block[0]);
    let pl = usize::from(block[1]);
    if count == 0 || count > STR_BLOCK_CAP_V2 || count != expected_count || pl > 8 {
        return Err(rdi_corrupt("rdic v2 str block header invalid"));
    }
    let mut pos = 2 + pl;
    if pos > block.len() {
        return Err(rdi_corrupt("rdic v2 str block prefix truncated"));
    }
    let pfx = &block[2..pos];
    let sfx_len = 16 - pl;
    let mut prev: Option<[u8; 16]> = None;
    for i in 0..count {
        if pos + sfx_len > block.len() {
            return Err(rdi_corrupt("rdic v2 str entry suffix truncated"));
        }
        let mut h_be = [0u8; 16];
        h_be[..pl].copy_from_slice(pfx);
        h_be[pl..16].copy_from_slice(&block[pos..pos + sfx_len]);
        pos += sfx_len;
        let offset = read_uleb128_u64(block, &mut pos)?;
        let len_u64 = read_uleb128_u64(block, &mut pos)?;
        let len =
            u32::try_from(len_u64).map_err(|_| rdi_corrupt("rdic v2 str len overflows u32"))?;
        if i == 0 {
            if let Some(ef) = expected_first {
                if &h_be != ef {
                    return Err(rdi_corrupt("rdic v2 str first_hash != dir entry"));
                }
            }
        }
        if let Some(p) = prev {
            if p >= h_be {
                return Err(rdi_corrupt("rdic v2 str keys not strictly sorted"));
            }
        }
        prev = Some(h_be);
        out.push((u128::from_be_bytes(h_be), StrLoc { offset, len }));
    }
    if pos != block.len() {
        return Err(rdi_corrupt("rdic v2 str block trailing garbage"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_block_v2_roundtrip_and_non_canonical_varint_rejected() {
        let mut recs = Vec::new();
        for i in 0u128..128 {
            let hash = (0xABCD_EF01_2345_6789u128 << 64) | (i * 97 + 1);
            recs.push((
                hash,
                StrLoc {
                    offset: 16 + (i as u64) * 23,
                    len: 17 + (i as u32),
                },
            ));
        }
        recs.sort_unstable_by_key(|a| a.0.to_be_bytes());
        let mut buf = Vec::new();
        encode_str_block_v2(&recs, &mut buf).unwrap();
        assert_eq!(buf[0], 128);
        assert_eq!(buf[1], 8);
        let mut dec = Vec::new();
        decode_str_block_v2_into(&buf, 128, Some(&recs[0].0.to_be_bytes()), &mut dec).unwrap();
        assert_eq!(dec, recs);

        // Trailing garbage rejected
        buf.push(0x00);
        assert!(decode_str_block_v2_into(&buf, 128, None, &mut dec).is_err());
    }
}
