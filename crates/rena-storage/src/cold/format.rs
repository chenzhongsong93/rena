//! `#154` `RCIC v1` 不可变侧车二进制格式定义与只读防篡改校验

use crate::cold::region::ColdRegion;
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;

pub const RCIC_MAGIC: [u8; 4] = *b"RCIC";
pub const RCIE_MAGIC: [u8; 4] = *b"RCIE";
pub const RCIC_VERSION: u32 = 1;
pub const FLAG_CHECKPOINT_BOUND: u32 = 1;
/// `#194` v8 权威冷层 SST 标记：不再要求 `spo/pos/osp/...` legacy 文件覆盖
pub const FLAG_V8_AUTHORITATIVE: u32 = 0x0002;
pub const RCIC_HEADER_SIZE: usize = 128;
pub const RCIC_SECTION_DESC_SIZE: usize = 112;
pub const RCIC_SECTION_COUNT: usize = 6;
pub const RCIC_SECTION_TABLE_OFF: u64 = 128;
pub const RCIC_GRAPH_SUMMARY_OFF: u64 = 800;
pub const RCIC_GRAPH_SUMMARY_ENTRY_SIZE: usize = 16;
pub const RCIC_DIR24_SIZE: usize = 48;
pub const RCIC_DIR32_SIZE: usize = 56;
pub const RCIC_FOOTER_SIZE: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SectionKind {
    Spo = 0,
    Pos = 1,
    Osp = 2,
    Gspo = 3,
    Gosp = 4,
    Gpos = 5,
}

impl SectionKind {
    fn from_u64(v: u64) -> Result<Self, StorageError> {
        match v {
            0 => Ok(Self::Spo),
            1 => Ok(Self::Pos),
            2 => Ok(Self::Osp),
            3 => Ok(Self::Gspo),
            4 => Ok(Self::Gosp),
            5 => Ok(Self::Gpos),
            _ => Err(StorageError::Corruption(format!(
                "invalid rcic section kind/flags: {v:#x}"
            ))),
        }
    }
    pub fn entry_size(self) -> usize {
        if (self as u8) < 3 {
            RCIC_DIR24_SIZE
        } else {
            RCIC_DIR32_SIZE
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionDesc {
    pub kind: SectionKind,
    pub record_count: u64,
    pub block_count: u64,
    pub dir_off: u64,
    pub dir_len: u64,
    pub data_off: u64,
    pub data_end: u64,
    pub min_key: [u64; 4],
    pub max_key: [u64; 4],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcicMeta {
    pub flags: u32,
    pub tenant: u32,
    pub super_gen: u64,
    pub last_ckpt_txid: u64,
    pub spo_pages: u32,
    pub gspo_pages: u32,
    pub spo_digest: u64,
    pub gspo_digest: u64,
    pub default_count: u64,
    pub named_count: u64,
    pub graph_summary_count: u64,
    pub dir_start_off: u64,
    pub data_start_off: u64,
    pub sections: [SectionDesc; RCIC_SECTION_COUNT],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcicWriteParams {
    pub flags: u32,
    pub tenant: u32,
    pub super_gen: u64,
    pub last_ckpt_txid: u64,
    pub spo_pages: u32,
    pub gspo_pages: u32,
    pub spo_digest: u64,
    pub gspo_digest: u64,
}

pub fn read_and_validate_rcic_meta(region: &ColdRegion) -> Result<RcicMeta, StorageError> {
    let file_len = region.len();
    let min_len = (RCIC_GRAPH_SUMMARY_OFF as usize + RCIC_FOOTER_SIZE) as u64;
    if file_len < min_len {
        return Err(StorageError::Corruption(
            "rcic file shorter than minimum frame".into(),
        ));
    }
    let mut hdr = [0u8; RCIC_HEADER_SIZE];
    region.read_into(0, &mut hdr)?;
    if hdr[0..4] != RCIC_MAGIC || u32::from_le_bytes(hdr[4..8].try_into().unwrap()) != RCIC_VERSION
    {
        return Err(StorageError::Corruption(
            "rcic invalid magic or version".into(),
        ));
    }
    if hdr[116..124] != [0u8; 8] {
        return Err(StorageError::Corruption(
            "rcic non-zero header reserved bytes".into(),
        ));
    }
    let header_crc32 = u32::from_le_bytes(hdr[124..128].try_into().unwrap());
    if crc32fast::hash(&hdr[0..124]) != header_crc32 {
        return Err(StorageError::Corruption("rcic header crc mismatch".into()));
    }
    let flags = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    if (flags & !(FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE)) != 0 {
        return Err(StorageError::Corruption("rcic unsupported flags".into()));
    }

    let mut ftr = [0u8; RCIC_FOOTER_SIZE];
    let data_end = file_len - RCIC_FOOTER_SIZE as u64;
    region.read_into(data_end, &mut ftr)?;
    let footer_crc = u32::from_le_bytes(ftr[20..24].try_into().unwrap());
    if ftr[0..4] != RCIE_MAGIC || crc32fast::hash(&ftr[0..20]) != footer_crc {
        return Err(StorageError::Corruption(
            "rcic footer magic or crc invalid".into(),
        ));
    }
    let dir_crc32 = u32::from_le_bytes(hdr[112..116].try_into().unwrap());
    let ftr_dir_crc = u32::from_le_bytes(ftr[4..8].try_into().unwrap());
    let ftr_total_len = u64::from_le_bytes(ftr[8..16].try_into().unwrap());
    let ftr_hdr_crc = u32::from_le_bytes(ftr[16..20].try_into().unwrap());
    if ftr_dir_crc != dir_crc32 || ftr_total_len != file_len || ftr_hdr_crc != header_crc32 {
        return Err(StorageError::Corruption(
            "rcic header/footer cross-check failed".into(),
        ));
    }

    let default_count = u64::from_le_bytes(hdr[56..64].try_into().unwrap());
    let named_count = u64::from_le_bytes(hdr[64..72].try_into().unwrap());
    let g_cnt = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
    let sec_table_off = u64::from_le_bytes(hdr[80..88].try_into().unwrap());
    let dir_start_off = u64::from_le_bytes(hdr[88..96].try_into().unwrap());
    let dir_total_len = u64::from_le_bytes(hdr[96..104].try_into().unwrap());
    let data_start_off = u64::from_le_bytes(hdr[104..112].try_into().unwrap());
    let expected_dir_start = g_cnt
        .checked_mul(RCIC_GRAPH_SUMMARY_ENTRY_SIZE as u64)
        .and_then(|v| RCIC_GRAPH_SUMMARY_OFF.checked_add(v))
        .ok_or_else(|| StorageError::Corruption("rcic graph summary offset overflow".into()))?;
    if sec_table_off != RCIC_SECTION_TABLE_OFF
        || dir_start_off != expected_dir_start
        || data_start_off.checked_sub(dir_start_off) != Some(dir_total_len)
        || data_start_off > data_end
    {
        return Err(StorageError::Corruption(
            "rcic offset layout mismatch".into(),
        ));
    }

    let mut hasher = crc32fast::Hasher::new();
    let mut chunk = [0u8; 4096];
    let mut off = RCIC_SECTION_TABLE_OFF;
    while off < data_start_off {
        let take = ((data_start_off - off) as usize).min(4096);
        region.read_into(off, &mut chunk[..take])?;
        hasher.update(&chunk[..take]);
        off += take as u64;
    }
    if hasher.finalize() != dir_crc32 {
        return Err(StorageError::Corruption(
            "rcic directory crc32 mismatch".into(),
        ));
    }

    let mut table_buf = [0u8; RCIC_SECTION_COUNT * RCIC_SECTION_DESC_SIZE];
    region.read_into(RCIC_SECTION_TABLE_OFF, &mut table_buf)?;
    let mut sections = [SectionDesc {
        kind: SectionKind::Spo,
        record_count: 0,
        block_count: 0,
        dir_off: 0,
        dir_len: 0,
        data_off: 0,
        data_end: 0,
        min_key: [0; 4],
        max_key: [0; 4],
    }; RCIC_SECTION_COUNT];
    let expected_counts = [
        default_count,
        default_count,
        default_count,
        named_count,
        named_count,
        named_count,
    ];
    let mut expected_cur_dir = dir_start_off;
    for i in 0..RCIC_SECTION_COUNT {
        let s = &table_buf[i * RCIC_SECTION_DESC_SIZE..(i + 1) * RCIC_SECTION_DESC_SIZE];
        let kind = SectionKind::from_u64(u64::from_le_bytes(s[0..8].try_into().unwrap()))?;
        if kind as usize != i {
            return Err(StorageError::Corruption(
                "rcic section kind order mismatch".into(),
            ));
        }
        let rc = u64::from_le_bytes(s[8..16].try_into().unwrap());
        let bc = u64::from_le_bytes(s[16..24].try_into().unwrap());
        let dir_off = u64::from_le_bytes(s[24..32].try_into().unwrap());
        let dir_len = u64::from_le_bytes(s[32..40].try_into().unwrap());
        let data_off = u64::from_le_bytes(s[40..48].try_into().unwrap());
        let mut min_k = [0u64; 4];
        let mut max_k = [0u64; 4];
        for k in 0..4 {
            min_k[k] = u64::from_le_bytes(s[48 + k * 8..56 + k * 8].try_into().unwrap());
            max_k[k] = u64::from_le_bytes(s[80 + k * 8..88 + k * 8].try_into().unwrap());
        }
        if rc != expected_counts[i] {
            return Err(StorageError::Corruption(
                "rcic section record count mismatch".into(),
            ));
        }
        if rc == 0 {
            if bc != 0
                || dir_off != 0
                || dir_len != 0
                || data_off != 0
                || min_k != [0; 4]
                || max_k != [0; 4]
            {
                return Err(StorageError::Corruption(
                    "rcic non-zero empty section invariant violated".into(),
                ));
            }
        } else {
            let exp_bc = rc.div_ceil(COLD_BLOCK_CAP as u64);
            let exp_dl = exp_bc
                .checked_mul(kind.entry_size() as u64)
                .ok_or_else(|| StorageError::Corruption("dir_len overflow".into()))?;
            if bc != exp_bc
                || dir_len != exp_dl
                || dir_off != expected_cur_dir
                || dir_off + dir_len > data_start_off
                || data_off < data_start_off
                || data_off >= data_end
                || min_k > max_k
            {
                return Err(StorageError::Corruption(
                    "rcic non-empty section bounds violated".into(),
                ));
            }
            expected_cur_dir += dir_len;
        }
        sections[i] = SectionDesc {
            kind,
            record_count: rc,
            block_count: bc,
            dir_off,
            dir_len,
            data_off,
            data_end,
            min_key: min_k,
            max_key: max_k,
        };
    }
    if expected_cur_dir != data_start_off {
        return Err(StorageError::Corruption(
            "rcic section dir total mismatch".into(),
        ));
    }
    let mut next_data_end = data_end;
    for i in (0..RCIC_SECTION_COUNT).rev() {
        if sections[i].record_count > 0 {
            sections[i].data_end = next_data_end;
            next_data_end = sections[i].data_off;
        }
    }

    let mut prev_gid: Option<u64> = None;
    let mut sum_named = 0u64;
    let mut gbuf = [0u8; 16];
    for gi in 0..g_cnt {
        region.read_into(RCIC_GRAPH_SUMMARY_OFF + gi * 16, &mut gbuf)?;
        let gid = u64::from_le_bytes(gbuf[0..8].try_into().unwrap());
        let cnt = u64::from_le_bytes(gbuf[8..16].try_into().unwrap());
        if cnt == 0 || prev_gid.is_some_and(|p| p >= gid) {
            return Err(StorageError::Corruption(
                "rcic invalid graph summary order or count".into(),
            ));
        }
        prev_gid = Some(gid);
        sum_named = sum_named
            .checked_add(cnt)
            .ok_or_else(|| StorageError::Corruption("rcic graph summary sum overflow".into()))?;
    }
    if sum_named != named_count {
        return Err(StorageError::Corruption(
            "rcic graph summary total != named_count".into(),
        ));
    }

    Ok(RcicMeta {
        flags,
        tenant: u32::from_le_bytes(hdr[12..16].try_into().unwrap()),
        super_gen: u64::from_le_bytes(hdr[16..24].try_into().unwrap()),
        last_ckpt_txid: u64::from_le_bytes(hdr[24..32].try_into().unwrap()),
        spo_pages: u32::from_le_bytes(hdr[32..36].try_into().unwrap()),
        gspo_pages: u32::from_le_bytes(hdr[36..40].try_into().unwrap()),
        spo_digest: u64::from_le_bytes(hdr[40..48].try_into().unwrap()),
        gspo_digest: u64::from_le_bytes(hdr[48..56].try_into().unwrap()),
        default_count,
        named_count,
        graph_summary_count: g_cnt,
        dir_start_off,
        data_start_off,
        sections,
    })
}

pub fn read_graph_summary_entries(
    region: &ColdRegion,
    count: u64,
) -> Result<im::OrdMap<u64, usize>, StorageError> {
    let mut map = im::OrdMap::new();
    let mut gbuf = [0u8; 16];
    for gi in 0..count {
        region.read_into(RCIC_GRAPH_SUMMARY_OFF + gi * 16, &mut gbuf)?;
        let gid = u64::from_le_bytes(gbuf[0..8].try_into().unwrap());
        let cnt = usize::try_from(u64::from_le_bytes(gbuf[8..16].try_into().unwrap()))
            .map_err(|_| StorageError::Corruption("rcic graph count exceeds usize".into()))?;
        map.insert(gid, cnt);
    }
    Ok(map)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::cold::writer::write_rcic_from_sorted;
    use crate::cold::ColdReadMode;
    use crate::index::{Rec24, Rec32};
    use tempfile::tempdir;

    #[test]
    fn rcic_roundtrip_empty_and_tamper_rejected() {
        let dir = tempdir().unwrap();
        let tmp = dir.path().join("c1_1.rci.tmp");
        let dst = dir.path().join("c1_1.rci");
        let params = RcicWriteParams {
            flags: FLAG_CHECKPOINT_BOUND,
            tenant: 7,
            super_gen: 1,
            last_ckpt_txid: 42,
            spo_pages: 1,
            gspo_pages: 1,
            spo_digest: 0x1122_3344_5566_7788,
            gspo_digest: 0x99aa_bbcc_ddee_ff00,
        };
        let spo = vec![Rec24::new(1, 2, 3), Rec24::new(4, 5, 6)];
        let mut pos = vec![Rec24::new(2, 3, 1), Rec24::new(5, 6, 4)];
        pos.sort_unstable();
        let mut osp = vec![Rec24::new(3, 1, 2), Rec24::new(6, 4, 5)];
        osp.sort_unstable();
        let gspo = vec![Rec32::new(10, 1, 2, 3)];
        let gosp = vec![Rec32::new(10, 3, 1, 2)];
        let gpos = vec![Rec32::new(10, 2, 3, 1)];

        let len = write_rcic_from_sorted(
            &tmp,
            &dst,
            &params,
            2,
            1,
            &[(10, 1)],
            spo.into_iter().map(Ok),
            pos.into_iter().map(Ok),
            osp.into_iter().map(Ok),
            gspo.into_iter().map(Ok),
            gosp.into_iter().map(Ok),
            gpos.into_iter().map(Ok),
        )
        .unwrap();
        assert!(len > (RCIC_GRAPH_SUMMARY_OFF + RCIC_FOOTER_SIZE as u64));
        assert!(!tmp.exists() && dst.exists());

        let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        assert_eq!(meta.default_count, 2);
        assert_eq!(meta.named_count, 1);
        assert_eq!(meta.graph_summary_count, 1);
        assert_eq!(meta.sections[0].record_count, 2);
        assert_eq!(meta.sections[0].min_key, [0, 1, 2, 3]);
        assert_eq!(meta.sections[0].max_key, [0, 4, 5, 6]);
        let gmap = read_graph_summary_entries(&reg, meta.graph_summary_count).unwrap();
        assert_eq!(gmap.get(&10), Some(&1));

        let mut raw = std::fs::read(&dst).unwrap();
        raw[116] = 1;
        std::fs::write(&dst, &raw).unwrap();
        let reg_bad = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
        assert!(matches!(
            read_and_validate_rcic_meta(&reg_bad),
            Err(StorageError::Corruption(_))
        ));
    }
}
