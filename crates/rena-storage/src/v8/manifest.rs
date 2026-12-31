//! `#194` `RMNF v1` Manifest 二进制编解码与单段文件名安全白名单校验

use crate::error::StorageError;
use crate::node::str_prefix::MAX_PREFIXES as MAX_PREFIX_SLOTS;
use crate::v8::MAX_V8_RUNS;

pub const RMNF_MAGIC: [u8; 4] = *b"RMNF";
pub const RMNF_END_MAGIC: [u8; 8] = *b"RMNFEND!";
pub const RMNF_VERSION: u32 = 1;
pub const RMNF_HEADER_SIZE: usize = 128;
pub const RMNF_ENTRY_FIXED_SIZE: usize = 28;
pub const RMNF_FOOTER_SIZE: usize = 12; // file_crc32(4) + magic_end(8)

pub const RMNF_FLAG_INVENTORY_COMPLETE: u32 = 1 << 0;
pub const RMNF_FLAG_ENABLE_IFA: u32 = 1 << 1;
pub const RMNF_FLAG_INLINE_SCALARS: u32 = 1 << 2;
pub const RMNF_FLAG_COLD_TIER_ENABLED: u32 = 1 << 3;
const RMNF_VALID_FLAGS_MASK: u32 = RMNF_FLAG_INVENTORY_COMPLETE
    | RMNF_FLAG_ENABLE_IFA
    | RMNF_FLAG_INLINE_SCALARS
    | RMNF_FLAG_COLD_TIER_ENABLED;

pub const COLD_IX_FLAG_DEFAULT: u8 = 0x01;
pub const COLD_IX_FLAG_NAMED: u8 = 0x02;
pub const COLD_IX_FLAG_SHARED: u8 = 0x03;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SegmentKind {
    ColdIx = 0,
    ColdDel = 1,
    ColdDict = 2,
    ColdTt = 3,
    ColdRix = 4,
    ColdDense = 5,
}

impl SegmentKind {
    pub fn from_u8(v: u8) -> Result<Self, StorageError> {
        match v {
            0 => Ok(Self::ColdIx),
            1 => Ok(Self::ColdDel),
            2 => Ok(Self::ColdDict),
            3 => Ok(Self::ColdTt),
            4 => Ok(Self::ColdRix),
            5 => Ok(Self::ColdDense),
            _ => Err(StorageError::Corruption(format!(
                "RMNF 未知段类型 kind={v}"
            ))),
        }
    }

    pub fn hdr_crc_len(self) -> usize {
        match self {
            Self::ColdIx | Self::ColdDict => 128,
            Self::ColdDel | Self::ColdTt | Self::ColdRix => 64,
            Self::ColdDense => 96,
        }
    }

    fn prefix_and_ext(self) -> (&'static str, &'static str) {
        match self {
            Self::ColdIx => ("cold_ix_c", ".rci"),
            Self::ColdDel => ("cold_del_c", ".rcd"),
            Self::ColdDict => ("cold_dict_c", ".rdi"),
            Self::ColdTt => ("cold_tt_c", ".rtt"),
            Self::ColdRix => ("cold_rix_c", ".rrx"),
            Self::ColdDense => ("cold_dense_c", ".rds"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    pub kind: SegmentKind,
    pub flags: u8,
    pub seq: u64,
    pub file_bytes: u64,
    pub hdr_crc32: u32,
    pub ftr_crc32: u32,
    pub file_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V8Manifest {
    pub flags: u32,
    pub tenant: u32,
    pub manifest_gen: u64,
    pub manifest_seq: u64,
    pub last_ckpt_txid: u64,
    pub salt_fp_lo: u64,
    pub graphs_page_count: u32,
    pub graphs_crc32: u32,
    pub nodes_pages: u32,
    pub nodes_next_ordinal: u32,
    pub nodes_generation: u32,
    pub covered_str_len: u64,
    pub str_head_crc32: u32,
    pub str_tail_crc32: u32,
    pub covered_tt_len: u64,
    pub tt_head_crc32: u32,
    pub tt_tail_crc32: u32,
    pub covered_rix_len: u64,
    pub rix_head_crc32: u32,
    pub rix_tail_crc32: u32,
    pub entries: Vec<ManifestEntry>,
    pub prefixes: Vec<String>,
}

impl V8Manifest {
    pub fn inventory_complete(&self) -> bool {
        (self.flags & RMNF_FLAG_INVENTORY_COMPLETE) != 0
    }
    pub fn enable_ifa(&self) -> bool {
        (self.flags & RMNF_FLAG_ENABLE_IFA) != 0
    }
    pub fn inline_scalars(&self) -> bool {
        (self.flags & RMNF_FLAG_INLINE_SCALARS) != 0
    }
    pub fn cold_tier_enabled(&self) -> bool {
        (self.flags & RMNF_FLAG_COLD_TIER_ENABLED) != 0
    }
}

pub fn manifest_file_name(manifest_gen: u64, manifest_seq: u64) -> String {
    format!("manifest_c{manifest_gen}_{manifest_seq}.rmf")
}

pub fn graphs_cow_file_name(manifest_gen: u64) -> String {
    format!("graphs_c{manifest_gen}.dat")
}

pub fn parse_checkpoint_segment_name(kind: SegmentKind, name: &str) -> Option<(u64, u64)> {
    let (prefix, ext) = kind.prefix_and_ext();
    let stem = name.strip_prefix(prefix)?.strip_suffix(ext)?;
    let (g, s) = stem.split_once('_')?;
    if g.is_empty()
        || s.is_empty()
        || !g.bytes().all(|b| b.is_ascii_digit())
        || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((g.parse().ok()?, s.parse().ok()?))
}

/// 严格单段文件名白名单校验：禁路径分隔符/`..`/NUL，且严格匹配 `cold_*_c<g>_<s>.<ext>`
pub fn validate_segment_entry_name(
    entry: &ManifestEntry,
    max_manifest_gen: u64,
) -> Result<(), StorageError> {
    let n = &entry.file_name;
    if n.is_empty()
        || !n.is_ascii()
        || n.contains('/')
        || n.contains('\\')
        || n.contains("..")
        || n.contains('\0')
    {
        return Err(StorageError::Corruption(format!(
            "RMNF 非法段文件名（路径遍历/非 ASCII）：{n:?}"
        )));
    }
    let Some((file_gen, file_seq)) = parse_checkpoint_segment_name(entry.kind, n) else {
        return Err(StorageError::Corruption(format!(
            "RMNF 段文件名与类型不匹配（kind={:?}, name={n:?}）",
            entry.kind
        )));
    };
    if file_seq != entry.seq || file_gen > max_manifest_gen {
        return Err(StorageError::Corruption(format!(
            "RMNF 段 {n} 代次或序列越界（gen={file_gen} > {max_manifest_gen}, seq={file_seq} != {}）",
            entry.seq
        )));
    }
    Ok(())
}

impl V8Manifest {
    pub fn validate_entries(&self) -> Result<(), StorageError> {
        let (mut def_ix, mut nam_ix, mut dicts, mut dels, mut tts, mut rixs, mut denses) =
            (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        let mut seen = std::collections::BTreeSet::new();
        for e in &self.entries {
            validate_segment_entry_name(e, self.manifest_gen)?;
            if !seen.insert(e.file_name.as_str()) {
                return Err(StorageError::Corruption(format!(
                    "RMNF 存在重复段名：{}",
                    e.file_name
                )));
            }
            match e.kind {
                SegmentKind::ColdIx => {
                    if e.flags == 0 || (e.flags & !COLD_IX_FLAG_SHARED) != 0 {
                        return Err(StorageError::Corruption(format!(
                            "RMNF ColdIx 非法 flags={:#x}",
                            e.flags
                        )));
                    }
                    if (e.flags & COLD_IX_FLAG_DEFAULT) != 0 {
                        def_ix += 1;
                    }
                    if (e.flags & COLD_IX_FLAG_NAMED) != 0 {
                        nam_ix += 1;
                    }
                }
                SegmentKind::ColdDel => {
                    if e.flags != 0 {
                        return Err(StorageError::Corruption("RMNF ColdDel 非零 flags".into()));
                    }
                    dels += 1;
                }
                SegmentKind::ColdDict => {
                    if e.flags != 0 {
                        return Err(StorageError::Corruption("RMNF ColdDict 非零 flags".into()));
                    }
                    dicts += 1;
                }
                SegmentKind::ColdTt => {
                    if e.flags != 0 {
                        return Err(StorageError::Corruption("RMNF ColdTt 非零 flags".into()));
                    }
                    tts += 1;
                }
                SegmentKind::ColdRix => {
                    if e.flags != 0 {
                        return Err(StorageError::Corruption("RMNF ColdRix 非零 flags".into()));
                    }
                    rixs += 1;
                }
                SegmentKind::ColdDense => {
                    if e.flags != 0 {
                        return Err(StorageError::Corruption("RMNF ColdDense 非零 flags".into()));
                    }
                    denses += 1;
                }
            }
        }
        if def_ix > MAX_V8_RUNS || nam_ix > MAX_V8_RUNS || dicts > MAX_V8_RUNS {
            return Err(StorageError::Corruption(format!(
                "RMNF ColdIx/ColdDict 段数超上限 {MAX_V8_RUNS}: def={def_ix}, nam={nam_ix}, dict={dicts}"
            )));
        }
        if dels > 1 || tts > 1 || rixs > 1 || denses > 1 {
            return Err(StorageError::Corruption(format!(
                "RMNF 单例段数超 1: del={dels}, tt={tts}, rix={rixs}, dense={denses}"
            )));
        }
        if self.prefixes.len() > MAX_PREFIX_SLOTS {
            return Err(StorageError::Corruption(
                "RMNF 前缀表超过 4096 槽位上限".into(),
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, StorageError> {
        if (self.flags & !RMNF_VALID_FLAGS_MASK) != 0 {
            return Err(StorageError::Corruption("RMNF 非法标志位".into()));
        }
        self.validate_entries()?;
        let mut out = Vec::with_capacity(RMNF_HEADER_SIZE + self.entries.len() * 64 + 256);
        let mut hdr = [0u8; RMNF_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&RMNF_MAGIC);
        hdr[4..8].copy_from_slice(&RMNF_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&self.flags.to_le_bytes());
        hdr[12..16].copy_from_slice(&self.tenant.to_le_bytes());
        hdr[16..24].copy_from_slice(&self.manifest_gen.to_le_bytes());
        hdr[24..32].copy_from_slice(&self.manifest_seq.to_le_bytes());
        hdr[32..40].copy_from_slice(&self.last_ckpt_txid.to_le_bytes());
        hdr[40..48].copy_from_slice(&self.salt_fp_lo.to_le_bytes());
        let entry_cnt = u32::try_from(self.entries.len())
            .map_err(|_| StorageError::Corruption("RMNF entry_count overflow".into()))?;
        hdr[48..52].copy_from_slice(&entry_cnt.to_le_bytes());
        hdr[52..56].copy_from_slice(&self.graphs_page_count.to_le_bytes());
        hdr[56..60].copy_from_slice(&self.graphs_crc32.to_le_bytes());
        hdr[60..64].copy_from_slice(&self.nodes_pages.to_le_bytes());
        hdr[64..68].copy_from_slice(&self.nodes_next_ordinal.to_le_bytes());
        hdr[68..72].copy_from_slice(&self.nodes_generation.to_le_bytes());
        hdr[72..80].copy_from_slice(&self.covered_str_len.to_le_bytes());
        hdr[80..84].copy_from_slice(&self.str_head_crc32.to_le_bytes());
        hdr[84..88].copy_from_slice(&self.str_tail_crc32.to_le_bytes());
        hdr[88..96].copy_from_slice(&self.covered_tt_len.to_le_bytes());
        hdr[96..100].copy_from_slice(&self.tt_head_crc32.to_le_bytes());
        hdr[100..104].copy_from_slice(&self.tt_tail_crc32.to_le_bytes());
        hdr[104..112].copy_from_slice(&self.covered_rix_len.to_le_bytes());
        hdr[112..116].copy_from_slice(&self.rix_head_crc32.to_le_bytes());
        hdr[116..120].copy_from_slice(&self.rix_tail_crc32.to_le_bytes());
        let hdr_crc = crc32fast::hash(&hdr[0..124]);
        hdr[124..128].copy_from_slice(&hdr_crc.to_le_bytes());
        out.extend_from_slice(&hdr);

        for e in &self.entries {
            let nb = e.file_name.as_bytes();
            let nlen = u16::try_from(nb.len())
                .map_err(|_| StorageError::Corruption("RMNF 段名超过 u16".into()))?;
            let mut rec = [0u8; RMNF_ENTRY_FIXED_SIZE];
            rec[0] = e.kind as u8;
            rec[1] = e.flags;
            rec[4..12].copy_from_slice(&e.seq.to_le_bytes());
            rec[12..20].copy_from_slice(&e.file_bytes.to_le_bytes());
            rec[20..24].copy_from_slice(&e.hdr_crc32.to_le_bytes());
            rec[24..28].copy_from_slice(&e.ftr_crc32.to_le_bytes());
            out.extend_from_slice(&rec);
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(nb);
        }

        let pcnt = u32::try_from(self.prefixes.len())
            .map_err(|_| StorageError::Corruption("RMNF 前缀数溢出".into()))?;
        out.extend_from_slice(&pcnt.to_le_bytes());
        for p in &self.prefixes {
            let pb = p.as_bytes();
            let plen = u16::try_from(pb.len())
                .map_err(|_| StorageError::Corruption("RMNF 前缀长度超过 u16".into()))?;
            out.extend_from_slice(&plen.to_le_bytes());
            out.extend_from_slice(pb);
        }
        let file_crc32 = crc32fast::hash(&out);
        out.extend_from_slice(&file_crc32.to_le_bytes());
        out.extend_from_slice(&RMNF_END_MAGIC);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() < RMNF_HEADER_SIZE + 4 + RMNF_FOOTER_SIZE {
            return Err(StorageError::Corruption("RMNF 文件过短".into()));
        }
        let body_end = bytes.len() - RMNF_FOOTER_SIZE;
        let ftr = &bytes[body_end..];
        let stored_file_crc = u32::from_le_bytes(ftr[0..4].try_into().unwrap());
        if ftr[4..12] != RMNF_END_MAGIC {
            return Err(StorageError::Corruption("RMNF 尾魔法不匹配".into()));
        }
        if crc32fast::hash(&bytes[..body_end]) != stored_file_crc {
            return Err(StorageError::Corruption(
                "RMNF 全文件 CRC32 校验失败".into(),
            ));
        }
        let hdr = &bytes[..RMNF_HEADER_SIZE];
        if hdr[0..4] != RMNF_MAGIC
            || u32::from_le_bytes(hdr[4..8].try_into().unwrap()) != RMNF_VERSION
        {
            return Err(StorageError::Corruption("RMNF 头魔法或版本不支持".into()));
        }
        if crc32fast::hash(&hdr[0..124]) != u32::from_le_bytes(hdr[124..128].try_into().unwrap()) {
            return Err(StorageError::Corruption("RMNF 头 CRC32 校验失败".into()));
        }
        if u32::from_le_bytes(hdr[120..124].try_into().unwrap()) != 0 {
            return Err(StorageError::Corruption("RMNF reserved0 非零".into()));
        }
        let flags = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        if (flags & !RMNF_VALID_FLAGS_MASK) != 0 {
            return Err(StorageError::Corruption(format!(
                "RMNF 非法标志位 {flags:#x}"
            )));
        }

        let u32_at = |o: usize| u32::from_le_bytes(hdr[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(hdr[o..o + 8].try_into().unwrap());
        let entry_count = u32_at(48) as usize;
        let mut cur = RMNF_HEADER_SIZE;
        let mut entries = Vec::with_capacity(entry_count.min(64));
        for _ in 0..entry_count {
            if cur + RMNF_ENTRY_FIXED_SIZE + 2 > body_end {
                return Err(StorageError::Corruption("RMNF 段清单越界".into()));
            }
            let rec = &bytes[cur..cur + RMNF_ENTRY_FIXED_SIZE];
            cur += RMNF_ENTRY_FIXED_SIZE;
            if rec[2] != 0 || rec[3] != 0 {
                return Err(StorageError::Corruption("RMNF 段项 reserved 非零".into()));
            }
            let nlen = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap()) as usize;
            cur += 2;
            if cur + nlen > body_end {
                return Err(StorageError::Corruption("RMNF 段名越界".into()));
            }
            let file_name = std::str::from_utf8(&bytes[cur..cur + nlen])
                .map_err(|_| StorageError::Corruption("RMNF 段名非 UTF-8".into()))?
                .to_string();
            cur += nlen;
            entries.push(ManifestEntry {
                kind: SegmentKind::from_u8(rec[0])?,
                flags: rec[1],
                seq: u64::from_le_bytes(rec[4..12].try_into().unwrap()),
                file_bytes: u64::from_le_bytes(rec[12..20].try_into().unwrap()),
                hdr_crc32: u32::from_le_bytes(rec[20..24].try_into().unwrap()),
                ftr_crc32: u32::from_le_bytes(rec[24..28].try_into().unwrap()),
                file_name,
            });
        }
        if cur + 4 > body_end {
            return Err(StorageError::Corruption("RMNF 缺少前缀计数".into()));
        }
        let pcnt = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4;
        if pcnt > MAX_PREFIX_SLOTS {
            return Err(StorageError::Corruption("RMNF 前缀数超过 4096".into()));
        }
        let mut prefixes = Vec::with_capacity(pcnt);
        for _ in 0..pcnt {
            if cur + 2 > body_end {
                return Err(StorageError::Corruption("RMNF 前缀长度越界".into()));
            }
            let plen = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap()) as usize;
            cur += 2;
            if cur + plen > body_end {
                return Err(StorageError::Corruption("RMNF 前缀内容越界".into()));
            }
            let p = std::str::from_utf8(&bytes[cur..cur + plen])
                .map_err(|_| StorageError::Corruption("RMNF 前缀非 UTF-8".into()))?
                .to_string();
            cur += plen;
            prefixes.push(p);
        }
        if cur != body_end {
            return Err(StorageError::Corruption("RMNF 尾部存在多余字节".into()));
        }
        let m = Self {
            flags,
            tenant: u32_at(12),
            manifest_gen: u64_at(16),
            manifest_seq: u64_at(24),
            last_ckpt_txid: u64_at(32),
            salt_fp_lo: u64_at(40),
            graphs_page_count: u32_at(52),
            graphs_crc32: u32_at(56),
            nodes_pages: u32_at(60),
            nodes_next_ordinal: u32_at(64),
            nodes_generation: u32_at(68),
            covered_str_len: u64_at(72),
            str_head_crc32: u32_at(80),
            str_tail_crc32: u32_at(84),
            covered_tt_len: u64_at(88),
            tt_head_crc32: u32_at(96),
            tt_tail_crc32: u32_at(100),
            covered_rix_len: u64_at(104),
            rix_head_crc32: u32_at(112),
            rix_tail_crc32: u32_at(116),
            entries,
            prefixes,
        };
        m.validate_entries()?;
        Ok(m)
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "manifest_io.rs"]
mod io_ext;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use io_ext::{
    cleanup_v8_orphans, read_and_verify_graphs_cow, read_and_verify_manifest, write_graphs_cow,
    write_manifest_atomic,
};
