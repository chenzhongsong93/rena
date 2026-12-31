//! `#191` `RDIC v1` 伴生冷词典二进制格式与只读防篡改校验

use crate::cold::region::ColdRegion;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{compute_bloom_block_count, BLOOM_BLOCK_BYTES};
use crate::node::dict_cold::rdi_corrupt;
use rena_rdf::encoded::{hash_frame_text, TenantSalt};

pub const RDIC_MAGIC: [u8; 4] = *b"RDIC";
pub const RDIC_END_MAGIC: [u8; 8] = *b"RDICEND!";
pub const RDIC_VERSION: u16 = 1;
pub const FLAG_CHECKPOINT_BOUND: u16 = 0x0001;
pub const FLAG_INLINE_SCALARS: u16 = 0x0002;
pub const RDIC_SUPPORTED_FLAGS: u16 = FLAG_CHECKPOINT_BOUND | FLAG_INLINE_SCALARS;

pub const RDIC_HEADER_SIZE: usize = 128;
pub const RDIC_SECTION_TABLE_OFF: u64 = 128;
pub const RDIC_SECTION_COUNT: usize = 6;
pub const RDIC_SECTION_DESC_SIZE: usize = 16;
pub const RDIC_SECTION_TABLE_BYTES: usize = 96;
pub const RDIC_FOOTER_SIZE: usize = 24;
pub const RDIC_DATA_START_OFF: u64 = (RDIC_HEADER_SIZE + RDIC_SECTION_TABLE_BYTES) as u64;
pub const RDIC_MIN_FILE_BYTES: u64 = RDIC_DATA_START_OFF + RDIC_FOOTER_SIZE as u64;

pub const BLOCK_HEADER_SIZE: usize = 16;
pub const FWD_BLOCK_CAP: usize = 64;
pub const FWD_REC_SIZE: usize = 48; // [u8; 40] + u64
pub const FWD_DIR_ENTRY_SIZE: usize = 48; // [u8; 40] + u64
pub const FWD_FULL_BLOCK_BYTES: usize = BLOCK_HEADER_SIZE + FWD_BLOCK_CAP * FWD_REC_SIZE; // 3088B

pub const STR_BLOCK_CAP: usize = 128;
pub const STR_REC_SIZE: usize = 28; // [u8; 16] BE + u64 + u32
pub const STR_DIR_ENTRY_SIZE: usize = 24; // [u8; 16] BE + u64
pub const STR_FULL_BLOCK_BYTES: usize = BLOCK_HEADER_SIZE + STR_BLOCK_CAP * STR_REC_SIZE; // 3600B

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum DictSectionKind {
    FwdData = 0,
    FwdDir = 1,
    FwdBloom = 2,
    StrData = 3,
    StrDir = 4,
    StrBloom = 5,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SectionSlice {
    pub offset: u64,
    pub len: u64,
}

pub type SectionTable = [SectionSlice; RDIC_SECTION_COUNT];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdicHeader {
    pub flags: u16,
    pub super_gen: u64,
    pub salt_fingerprint: [u8; 16],
    pub covered_nodes_pages: u32,
    pub covered_next_ordinal: u32,
    pub covered_generation: u32,
    pub covered_str_len: u64,
    pub nodes_digest: u64,
    pub str_digest: u64,
    pub fwd_count: u64,
    pub str_count: u64,
    pub fwd_block_count: u32,
    pub str_block_count: u32,
    pub fwd_bloom_blocks: u32,
    pub str_bloom_blocks: u32,
    pub section_table_off: u64,
    pub dir_crc32: u32,
    pub header_crc32: u32,
}

#[inline]
pub fn compute_salt_fingerprint(salt: &TenantSalt) -> [u8; 16] {
    hash_frame_text("RENA_RDIC_SALT_V1", salt).to_le_bytes()
}

#[inline]
pub fn block_entry_count(total: u64, block_idx: u32, cap: usize) -> usize {
    let start = (block_idx as u64).saturating_mul(cap as u64);
    total.saturating_sub(start).min(cap as u64) as usize
}

#[inline]
pub fn block_byte_size(entry_count: usize, rec_size: usize) -> usize {
    BLOCK_HEADER_SIZE + entry_count * rec_size
}

pub fn expected_data_section_len(
    entry_count: u64,
    cap: usize,
    rec_size: usize,
) -> Result<u64, StorageError> {
    if entry_count == 0 {
        return Ok(0);
    }
    let blocks = entry_count.div_ceil(cap as u64);
    let data_bytes = entry_count
        .checked_mul(rec_size as u64)
        .and_then(|b| b.checked_add(blocks.checked_mul(BLOCK_HEADER_SIZE as u64)?))
        .ok_or_else(|| rdi_corrupt("data section length overflow"))?;
    Ok(data_bytes)
}

#[inline]
pub fn compute_block_crc32(hdr_prefix_4: &[u8], hdr_reserved2_8: &[u8], body: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(hdr_prefix_4);
    h.update(hdr_reserved2_8);
    h.update(body);
    h.finalize()
}

pub fn encode_header(h: &RdicHeader) -> [u8; RDIC_HEADER_SIZE] {
    encode_header_versioned(h, RDIC_VERSION)
}

pub(crate) fn encode_header_versioned(h: &RdicHeader, version: u16) -> [u8; RDIC_HEADER_SIZE] {
    let mut buf = [0u8; RDIC_HEADER_SIZE];
    buf[0..4].copy_from_slice(&RDIC_MAGIC);
    buf[4..6].copy_from_slice(&version.to_le_bytes());
    buf[6..8].copy_from_slice(&h.flags.to_le_bytes());
    buf[8..16].copy_from_slice(&h.super_gen.to_le_bytes());
    buf[16..32].copy_from_slice(&h.salt_fingerprint);
    buf[32..36].copy_from_slice(&h.covered_nodes_pages.to_le_bytes());
    buf[36..40].copy_from_slice(&h.covered_next_ordinal.to_le_bytes());
    buf[40..44].copy_from_slice(&h.covered_generation.to_le_bytes());
    // 44..48 reserved0 = 0
    buf[48..56].copy_from_slice(&h.covered_str_len.to_le_bytes());
    buf[56..64].copy_from_slice(&h.nodes_digest.to_le_bytes());
    buf[64..72].copy_from_slice(&h.str_digest.to_le_bytes());
    buf[72..80].copy_from_slice(&h.fwd_count.to_le_bytes());
    buf[80..88].copy_from_slice(&h.str_count.to_le_bytes());
    buf[88..92].copy_from_slice(&h.fwd_block_count.to_le_bytes());
    buf[92..96].copy_from_slice(&h.str_block_count.to_le_bytes());
    buf[96..100].copy_from_slice(&h.fwd_bloom_blocks.to_le_bytes());
    buf[100..104].copy_from_slice(&h.str_bloom_blocks.to_le_bytes());
    buf[104..112].copy_from_slice(&h.section_table_off.to_le_bytes());
    buf[112..116].copy_from_slice(&h.dir_crc32.to_le_bytes());
    // 116..124 reserved1 = 0
    let crc = crc32fast::hash(&buf[0..124]);
    buf[124..128].copy_from_slice(&crc.to_le_bytes());
    buf
}

pub fn encode_section_table(sections: &SectionTable) -> [u8; RDIC_SECTION_TABLE_BYTES] {
    let mut buf = [0u8; RDIC_SECTION_TABLE_BYTES];
    for (i, sec) in sections.iter().enumerate() {
        let base = i * RDIC_SECTION_DESC_SIZE;
        buf[base..base + 8].copy_from_slice(&sec.offset.to_le_bytes());
        buf[base + 8..base + 16].copy_from_slice(&sec.len.to_le_bytes());
    }
    buf
}

pub fn encode_footer(
    total_file_bytes: u64,
    sec_bytes: &[u8; RDIC_SECTION_TABLE_BYTES],
) -> [u8; RDIC_FOOTER_SIZE] {
    let mut buf = [0u8; RDIC_FOOTER_SIZE];
    buf[0..8].copy_from_slice(&total_file_bytes.to_le_bytes());
    // 12..16 reserved = 0
    buf[16..24].copy_from_slice(&RDIC_END_MAGIC);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(sec_bytes);
    hasher.update(&buf[0..8]);
    hasher.update(&buf[12..24]);
    let crc = hasher.finalize();
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    buf
}

pub fn read_and_validate_rdic_meta(
    region: &ColdRegion,
) -> Result<(RdicHeader, SectionTable), StorageError> {
    let (h, s, ver) = read_and_validate_rdic_meta_versioned(region)?;
    if ver != RDIC_VERSION {
        return Err(rdi_corrupt("rdic expected v1 format"));
    }
    Ok((h, s))
}

/// 解析并校验 `RDIC v1/v2` 头、节表与尾块，返回 `(RdicHeader, SectionTable, version)`
pub(crate) fn read_and_validate_rdic_meta_versioned(
    region: &ColdRegion,
) -> Result<(RdicHeader, SectionTable, u16), StorageError> {
    let file_len = region.len();
    if file_len < RDIC_MIN_FILE_BYTES {
        return Err(rdi_corrupt(format!(
            "rdic file too short: {file_len} < {RDIC_MIN_FILE_BYTES}"
        )));
    }
    let mut hdr = [0u8; RDIC_HEADER_SIZE];
    region.read_into(0, &mut hdr)?;
    let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
    if hdr[0..4] != RDIC_MAGIC
        || (version != RDIC_VERSION
            && version != crate::node::dict_cold::format_v2::RDIC_VERSION_V2)
    {
        return Err(rdi_corrupt("rdic invalid magic or version"));
    }
    let flags = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
    let supported = if version == RDIC_VERSION {
        RDIC_SUPPORTED_FLAGS
    } else {
        crate::node::dict_cold::format_v2::RDIC_V2_SUPPORTED_FLAGS
    };
    if (flags & !supported) != 0 {
        return Err(rdi_corrupt(format!("rdic unsupported flags: {flags:#x}")));
    }
    if hdr[44..48] != [0u8; 4] || hdr[116..124] != [0u8; 8] {
        return Err(rdi_corrupt("rdic non-zero reserved header bytes"));
    }
    let header_crc32 = u32::from_le_bytes(hdr[124..128].try_into().unwrap());
    if crc32fast::hash(&hdr[0..124]) != header_crc32 {
        return Err(rdi_corrupt("rdic header crc32 mismatch"));
    }

    let section_table_off = u64::from_le_bytes(hdr[104..112].try_into().unwrap());
    if section_table_off != RDIC_SECTION_TABLE_OFF {
        return Err(rdi_corrupt(format!(
            "rdic invalid section_table_off: {section_table_off}"
        )));
    }

    let mut sec_buf = [0u8; RDIC_SECTION_TABLE_BYTES];
    region.read_into(RDIC_SECTION_TABLE_OFF, &mut sec_buf)?;
    let mut sections = [SectionSlice::default(); RDIC_SECTION_COUNT];
    for (i, sec) in sections.iter_mut().enumerate() {
        let base = i * RDIC_SECTION_DESC_SIZE;
        sec.offset = u64::from_le_bytes(sec_buf[base..base + 8].try_into().unwrap());
        sec.len = u64::from_le_bytes(sec_buf[base + 8..base + 16].try_into().unwrap());
    }

    let mut ftr = [0u8; RDIC_FOOTER_SIZE];
    region.read_into(file_len - RDIC_FOOTER_SIZE as u64, &mut ftr)?;
    if ftr[16..24] != RDIC_END_MAGIC || ftr[12..16] != [0u8; 4] {
        return Err(rdi_corrupt("rdic invalid footer magic or reserved"));
    }
    let ftr_total = u64::from_le_bytes(ftr[0..8].try_into().unwrap());
    if ftr_total != file_len {
        return Err(rdi_corrupt(format!(
            "rdic footer total_file_bytes {ftr_total} != actual {file_len}"
        )));
    }
    let ftr_crc = u32::from_le_bytes(ftr[8..12].try_into().unwrap());
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&sec_buf);
    hasher.update(&ftr[0..8]);
    hasher.update(&ftr[12..24]);
    if hasher.finalize() != ftr_crc {
        return Err(rdi_corrupt("rdic footer crc32 mismatch"));
    }

    let header = RdicHeader {
        flags,
        super_gen: u64::from_le_bytes(hdr[8..16].try_into().unwrap()),
        salt_fingerprint: hdr[16..32].try_into().unwrap(),
        covered_nodes_pages: u32::from_le_bytes(hdr[32..36].try_into().unwrap()),
        covered_next_ordinal: u32::from_le_bytes(hdr[36..40].try_into().unwrap()),
        covered_generation: u32::from_le_bytes(hdr[40..44].try_into().unwrap()),
        covered_str_len: u64::from_le_bytes(hdr[48..56].try_into().unwrap()),
        nodes_digest: u64::from_le_bytes(hdr[56..64].try_into().unwrap()),
        str_digest: u64::from_le_bytes(hdr[64..72].try_into().unwrap()),
        fwd_count: u64::from_le_bytes(hdr[72..80].try_into().unwrap()),
        str_count: u64::from_le_bytes(hdr[80..88].try_into().unwrap()),
        fwd_block_count: u32::from_le_bytes(hdr[88..92].try_into().unwrap()),
        str_block_count: u32::from_le_bytes(hdr[92..96].try_into().unwrap()),
        fwd_bloom_blocks: u32::from_le_bytes(hdr[96..100].try_into().unwrap()),
        str_bloom_blocks: u32::from_le_bytes(hdr[100..104].try_into().unwrap()),
        section_table_off,
        dir_crc32: u32::from_le_bytes(hdr[112..116].try_into().unwrap()),
        header_crc32,
    };

    if version == RDIC_VERSION {
        validate_header_and_sections(&header, &sections, file_len)?;
    } else {
        crate::node::dict_cold::format_v2::validate_header_and_sections_v2(
            &header, &sections, file_len,
        )?;
    }
    Ok((header, sections, version))
}

fn validate_header_and_sections(
    h: &RdicHeader,
    s: &SectionTable,
    file_len: u64,
) -> Result<(), StorageError> {
    if (h.flags & FLAG_CHECKPOINT_BOUND) != 0 {
        if h.covered_nodes_pages <= 1 && h.fwd_count != 0 {
            return Err(rdi_corrupt(
                "checkpoint rdic has fwd_count != 0 for empty nodes",
            ));
        }
        if h.covered_str_len == 0 && h.str_count != 0 {
            return Err(rdi_corrupt(
                "checkpoint rdic has str_count != 0 for empty str_store",
            ));
        }
    }

    let exp_fwd_blocks = if h.fwd_count == 0 {
        0
    } else {
        u32::try_from(h.fwd_count.div_ceil(FWD_BLOCK_CAP as u64))
            .map_err(|_| rdi_corrupt("fwd_block_count overflow"))?
    };
    let exp_fwd_bloom = compute_bloom_block_count(h.fwd_count)?;
    if h.fwd_block_count != exp_fwd_blocks || h.fwd_bloom_blocks != exp_fwd_bloom {
        return Err(rdi_corrupt("rdic fwd block or bloom count mismatch"));
    }
    let exp_str_blocks = if h.str_count == 0 {
        0
    } else {
        u32::try_from(h.str_count.div_ceil(STR_BLOCK_CAP as u64))
            .map_err(|_| rdi_corrupt("str_block_count overflow"))?
    };
    let exp_str_bloom = compute_bloom_block_count(h.str_count)?;
    if h.str_block_count != exp_str_blocks || h.str_bloom_blocks != exp_str_bloom {
        return Err(rdi_corrupt("rdic str block or bloom count mismatch"));
    }

    let exp_lens = [
        expected_data_section_len(h.fwd_count, FWD_BLOCK_CAP, FWD_REC_SIZE)?,
        (h.fwd_block_count as u64) * (FWD_DIR_ENTRY_SIZE as u64),
        (h.fwd_bloom_blocks as u64) * (BLOOM_BLOCK_BYTES as u64),
        expected_data_section_len(h.str_count, STR_BLOCK_CAP, STR_REC_SIZE)?,
        (h.str_block_count as u64) * (STR_DIR_ENTRY_SIZE as u64),
        (h.str_bloom_blocks as u64) * (BLOOM_BLOCK_BYTES as u64),
    ];

    let mut cursor = RDIC_DATA_START_OFF;
    let footer_start = file_len - RDIC_FOOTER_SIZE as u64;
    for (i, sec) in s.iter().enumerate() {
        if sec.len != exp_lens[i] {
            return Err(rdi_corrupt(format!(
                "rdic section {i} len {} != expected {}",
                sec.len, exp_lens[i]
            )));
        }
        if sec.len == 0 {
            if sec.offset != 0 && sec.offset != cursor {
                return Err(rdi_corrupt(format!(
                    "rdic empty section {i} invalid offset"
                )));
            }
        } else {
            if sec.offset != cursor {
                return Err(rdi_corrupt(format!(
                    "rdic section {i} offset {} != expected contiguous {cursor}",
                    sec.offset
                )));
            }
            cursor = cursor
                .checked_add(sec.len)
                .ok_or_else(|| rdi_corrupt("rdic section offset overflow"))?;
            if cursor > footer_start {
                return Err(rdi_corrupt("rdic section extends into footer"));
            }
        }
    }
    if cursor != footer_start {
        return Err(rdi_corrupt(format!(
            "rdic section end {cursor} != footer_start {footer_start}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::encoded::tenant_salt;
    use std::sync::Arc;

    #[test]
    fn empty_rdic_frame_roundtrip_and_tamper_rejected() {
        let h = RdicHeader {
            flags: FLAG_CHECKPOINT_BOUND | FLAG_INLINE_SCALARS,
            super_gen: 3,
            salt_fingerprint: compute_salt_fingerprint(&tenant_salt(1)),
            covered_nodes_pages: 1,
            covered_next_ordinal: 1,
            covered_generation: 0,
            covered_str_len: 0,
            nodes_digest: 0x1122_3344_5566_7788,
            str_digest: 0,
            fwd_count: 0,
            str_count: 0,
            fwd_block_count: 0,
            str_block_count: 0,
            fwd_bloom_blocks: 0,
            str_bloom_blocks: 0,
            section_table_off: RDIC_SECTION_TABLE_OFF,
            dir_crc32: crc32fast::hash(&[]),
            header_crc32: 0,
        };
        let sec = [SectionSlice {
            offset: RDIC_DATA_START_OFF,
            len: 0,
        }; RDIC_SECTION_COUNT];
        let sec_bytes = encode_section_table(&sec);
        let ftr = encode_footer(RDIC_MIN_FILE_BYTES, &sec_bytes);
        let mut raw = Vec::with_capacity(RDIC_MIN_FILE_BYTES as usize);
        raw.extend_from_slice(&encode_header(&h));
        raw.extend_from_slice(&sec_bytes);
        raw.extend_from_slice(&ftr);

        let reg = ColdRegion::from_bytes(Arc::<[u8]>::from(raw.clone()));
        let (parsed_h, _) = read_and_validate_rdic_meta(&reg).unwrap();
        assert_eq!(parsed_h.super_gen, 3);

        // Non-zero reserved bit rejected
        let mut bad_res = raw.clone();
        bad_res[44] = 1;
        let bad_crc = crc32fast::hash(&bad_res[0..124]).to_le_bytes();
        bad_res[124..128].copy_from_slice(&bad_crc);
        assert!(read_and_validate_rdic_meta(&ColdRegion::from_bytes(bad_res.into())).is_err());

        // Unknown flag rejected
        let mut bad_flag = raw.clone();
        bad_flag[7] = 0x80;
        let bad_crc = crc32fast::hash(&bad_flag[0..124]).to_le_bytes();
        bad_flag[124..128].copy_from_slice(&bad_crc);
        assert!(read_and_validate_rdic_meta(&ColdRegion::from_bytes(bad_flag.into())).is_err());
    }
}
