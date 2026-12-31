//! `nodes.dat` 双代槽位编解码（`NODE_VERSION = 1` 56B/72 槽 vs `#194` `NODE_VERSION = 2` 27B/151 槽）
//!
//! `v8` 采用 `NODE_VERSION = 2`（27 B/槽，每 4 KiB 页 151 槽，`4077 B` 载荷 + `3 B` 全零页尾）：
//! - `byte 0`: `flags: u8` — `0x00`（空闲，余 `26 B` 必全零）、`0x02`（活跃占用）、`0x03`（已墓碑化）；
//! - `bytes 1..5`: `id_hi32: u32 LE` — 完整保留 `3-bit type` 与全部 `29-bit generation`；
//! - `bytes 5..27`:
//!   - `TAG_LITERAL_INLINE (2)`: 至多 `22 B` UTF-8 零尾填充（墓碑置全零）；
//!   - `tag ∈ {0, 1, 3}`: `[hash: 16B LE][str_off_u48: 6B LE]`（`0` 回退，否则必 `>= 16`；墓碑置 `0`）；
//!   - `TAG_TRIPLE_TERM (4)`: `[tt_hash: 16B LE][0; 6]`（`str_off_u48` 强制为 `0`，非零即 `Corruption`）。

use crate::error::StorageError;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};
use rena_rdf::dict::{is_dict_term_id, term_id_ordinal, term_id_type, TermId};
use rena_rdf::encoded::{
    EncodedTerm, TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE,
    TAG_TRIPLE_TERM,
};

pub const NODE_MAGIC: &[u8; 4] = b"RNOD";
pub const NODE_VERSION: u16 = 1;
pub const NODE_VERSION_V2: u16 = 2;

pub const NODE_RECORD_SIZE: usize = 56;
pub const SLOTS_PER_PAGE: u64 = ((PAGE_SIZE - PAGE_HEADER_SIZE) / NODE_RECORD_SIZE) as u64; // 72

pub const NODE_RECORD_SIZE_V2: usize = 27;
pub const SLOTS_PER_PAGE_V2: u64 = ((PAGE_SIZE - PAGE_HEADER_SIZE) / NODE_RECORD_SIZE_V2) as u64; // 151
pub const V2_PAGE_TRAILER_OFFSET: usize =
    PAGE_HEADER_SIZE + (SLOTS_PER_PAGE_V2 as usize) * NODE_RECORD_SIZE_V2; // 4093 -> 3B trailer

pub(crate) const FLAG_TOMBSTONE: u64 = 1;
pub(crate) const V2_FLAG_TOMBSTONE: u8 = 0x01;
pub(crate) const V2_FLAG_OCCUPIED: u8 = 0x02;
pub(crate) const MIN_VALID_STR_OFF_V8: u64 = 16;
const MAX_U48: u64 = (1u64 << 48) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum NodeSlotVersion {
    V1 = 1,
    V2 = 2,
}

impl NodeSlotVersion {
    #[allow(dead_code)]
    pub(crate) fn from_u16(v: u16) -> Result<Self, StorageError> {
        match v {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => Err(StorageError::Corruption(format!(
                "nodes.dat 格式版本不支持：{v}"
            ))),
        }
    }

    #[inline]
    pub(crate) const fn record_size(self) -> usize {
        match self {
            Self::V1 => NODE_RECORD_SIZE,
            Self::V2 => NODE_RECORD_SIZE_V2,
        }
    }

    #[inline]
    pub(crate) const fn slots_per_page(self) -> u64 {
        match self {
            Self::V1 => SLOTS_PER_PAGE,
            Self::V2 => SLOTS_PER_PAGE_V2,
        }
    }

    #[inline]
    pub(crate) fn slot_location(self, ordinal: u32) -> Result<(u64, u64), StorageError> {
        if ordinal == 0 {
            return Err(StorageError::Corruption(
                "nodes.dat ordinal 不得为 0".into(),
            ));
        }
        let idx = (ordinal - 1) as u64;
        let spp = self.slots_per_page();
        Ok((1 + idx / spp, idx % spp))
    }

    #[inline]
    pub(crate) fn validate_page_trailer(self, page: &[u8]) -> Result<(), StorageError> {
        if matches!(self, Self::V2) && page[V2_PAGE_TRAILER_OFFSET..PAGE_SIZE] != [0u8; 3] {
            return Err(StorageError::Corruption(
                "nodes.dat v2 页尾保留字节非零".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecodedNodeSlot {
    pub id: TermId,
    pub flags: u64,
    pub enc: EncodedTerm,
    pub str_off: u64,
}

#[inline]
fn read_u48_le(b: &[u8]) -> u64 {
    let mut tmp = [0u8; 8];
    tmp[..6].copy_from_slice(&b[..6]);
    u64::from_le_bytes(tmp)
}

#[inline]
fn write_u48_le(dst: &mut [u8], val: u64) -> Result<(), StorageError> {
    if val > MAX_U48 {
        return Err(StorageError::Corruption(format!(
            "str_off_u48 超出 48 位上限：{val:#x}"
        )));
    }
    dst[..6].copy_from_slice(&val.to_le_bytes()[..6]);
    Ok(())
}

pub(crate) fn encode_slot(
    ver: NodeSlotVersion,
    slot_ordinal: u32,
    id: TermId,
    flags: u64,
    enc: &EncodedTerm,
    str_off: u64,
    dst: &mut [u8],
) -> Result<(), StorageError> {
    if slot_ordinal == 0 {
        return Err(StorageError::Corruption("node slot ordinal 0 非法".into()));
    }
    match ver {
        NodeSlotVersion::V1 => {
            if dst.len() != NODE_RECORD_SIZE {
                return Err(StorageError::Corruption("v1 槽长度失配".into()));
            }
            dst[..8].copy_from_slice(&id.to_le_bytes());
            dst[8..16].copy_from_slice(&flags.to_le_bytes());
            dst[16..56].copy_from_slice(&enc.to_bytes());
            Ok(())
        }
        NodeSlotVersion::V2 => {
            if dst.len() != NODE_RECORD_SIZE_V2 {
                return Err(StorageError::Corruption("v2 槽长度失配".into()));
            }
            if id == 0 || !is_dict_term_id(id) || term_id_ordinal(id) != slot_ordinal {
                return Err(StorageError::Corruption(format!(
                    "v2 槽位 TermId 非法或 ordinal 失配：ord={slot_ordinal}, id={id:#018x}"
                )));
            }
            let tag = term_id_type(id);
            if tag > TAG_TRIPLE_TERM || tag != enc.tag() {
                return Err(StorageError::Corruption(format!(
                    "v2 槽位 TermId tag 与 EncodedTerm 不一致：{tag} != {}",
                    enc.tag()
                )));
            }
            let is_tomb = (flags & FLAG_TOMBSTONE) != 0;
            dst[0] = V2_FLAG_OCCUPIED | if is_tomb { V2_FLAG_TOMBSTONE } else { 0 };
            dst[1..5].copy_from_slice(&((id >> 32) as u32).to_le_bytes());
            let eb = enc.to_bytes();
            if eb[1..8] != [0u8; 7] {
                return Err(StorageError::Corruption(
                    "EncodedTerm _reserved 非零，无法写入 v2 槽".into(),
                ));
            }
            match tag {
                TAG_LITERAL_INLINE => {
                    if eb[30..40] != [0u8; 10] {
                        return Err(StorageError::Corruption(
                            "v2 inline payload 超出 22B 上限".into(),
                        ));
                    }
                    if is_tomb {
                        dst[5..27].fill(0);
                    } else {
                        dst[5..27].copy_from_slice(&eb[8..30]);
                    }
                }
                TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH => {
                    if eb[24..40] != [0u8; 16] {
                        return Err(StorageError::Corruption(
                            "v2 hash EncodedTerm 尾字节非零".into(),
                        ));
                    }
                    dst[5..21].copy_from_slice(&eb[8..24]);
                    let eff_off = if is_tomb { 0 } else { str_off };
                    if eff_off != 0 && eff_off < MIN_VALID_STR_OFF_V8 {
                        return Err(StorageError::Corruption(format!(
                            "v2 写入非法低地址 str_off={eff_off} (< 16)"
                        )));
                    }
                    write_u48_le(&mut dst[21..27], eff_off)?;
                }
                TAG_TRIPLE_TERM => {
                    if eb[24..40] != [0u8; 16] {
                        return Err(StorageError::Corruption(
                            "v2 triple_term EncodedTerm 尾字节非零".into(),
                        ));
                    }
                    if !is_tomb && str_off != 0 {
                        return Err(StorageError::Corruption(format!(
                            "v2 TAG_TRIPLE_TERM str_off_u48 必须为 0，实得 {str_off}"
                        )));
                    }
                    dst[5..21].copy_from_slice(&eb[8..24]);
                    dst[21..27].fill(0);
                }
                _ => {
                    return Err(StorageError::Corruption(format!("v2 未知 tag: {tag}")));
                }
            }
            Ok(())
        }
    }
}

pub(crate) fn decode_slot(
    ver: NodeSlotVersion,
    slot_ordinal: u32,
    src: &[u8],
) -> Result<Option<DecodedNodeSlot>, StorageError> {
    if slot_ordinal == 0 {
        return Err(StorageError::Corruption("node slot ordinal 0 非法".into()));
    }
    match ver {
        NodeSlotVersion::V1 => {
            if src.len() != NODE_RECORD_SIZE {
                return Err(StorageError::Corruption("v1 槽长度失配".into()));
            }
            let id = u64::from_le_bytes(src[..8].try_into().unwrap());
            if id == 0 {
                return Ok(None);
            }
            let flags = u64::from_le_bytes(src[8..16].try_into().unwrap());
            let enc = EncodedTerm::from_bytes(src[16..56].try_into().unwrap());
            Ok(Some(DecodedNodeSlot {
                id,
                flags,
                enc,
                str_off: 0,
            }))
        }
        NodeSlotVersion::V2 => {
            if src.len() != NODE_RECORD_SIZE_V2 {
                return Err(StorageError::Corruption("v2 槽长度失配".into()));
            }
            let fbyte = src[0];
            if fbyte == 0 {
                if src[1..27] != [0u8; 26] {
                    return Err(StorageError::Corruption(
                        "nodes.dat v2 空槽(0x00)包含非零脏数据".into(),
                    ));
                }
                return Ok(None);
            }
            if (fbyte & !0x03) != 0 || (fbyte & V2_FLAG_OCCUPIED) == 0 {
                return Err(StorageError::Corruption(format!(
                    "nodes.dat v2 非法槽位标志位：{fbyte:#04x}"
                )));
            }
            let flags = if (fbyte & V2_FLAG_TOMBSTONE) != 0 {
                FLAG_TOMBSTONE
            } else {
                0
            };
            let is_tomb = flags != 0;
            let id_hi32 = u32::from_le_bytes(src[1..5].try_into().unwrap());
            let id = (u64::from(id_hi32) << 32) | u64::from(slot_ordinal);
            if !is_dict_term_id(id) {
                return Err(StorageError::Corruption(format!(
                    "nodes.dat v2 非法字典 TermId：{id:#018x}"
                )));
            }
            let tag = term_id_type(id);
            let mut enc_bytes = [0u8; 40];
            enc_bytes[0] = tag;
            let str_off = match tag {
                TAG_LITERAL_INLINE => {
                    if is_tomb {
                        if src[5..27] != [0u8; 22] {
                            return Err(StorageError::Corruption(
                                "nodes.dat v2 墓碑 inline 槽载荷非零".into(),
                            ));
                        }
                    } else {
                        let inline = &src[5..27];
                        let len = inline.iter().position(|&b| b == 0).unwrap_or(22);
                        if inline[len..].iter().any(|&b| b != 0) {
                            return Err(StorageError::Corruption(
                                "nodes.dat v2 inline 槽尾零后存在非零字节".into(),
                            ));
                        }
                        if std::str::from_utf8(&inline[..len]).is_err() {
                            return Err(StorageError::Corruption(
                                "nodes.dat v2 inline 槽包含非法 UTF-8".into(),
                            ));
                        }
                        enc_bytes[8..30].copy_from_slice(inline);
                    }
                    0
                }
                TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH => {
                    enc_bytes[8..24].copy_from_slice(&src[5..21]);
                    let off = read_u48_le(&src[21..27]);
                    if is_tomb && off != 0 {
                        return Err(StorageError::Corruption(format!(
                            "nodes.dat v2 墓碑槽 str_off_u48 非零：{off}"
                        )));
                    }
                    if off != 0 && off < MIN_VALID_STR_OFF_V8 {
                        return Err(StorageError::Corruption(format!(
                            "nodes.dat v2 非法低地址 str_off_u48={off}"
                        )));
                    }
                    off
                }
                TAG_TRIPLE_TERM => {
                    enc_bytes[8..24].copy_from_slice(&src[5..21]);
                    let off = read_u48_le(&src[21..27]);
                    if off != 0 {
                        return Err(StorageError::Corruption(format!(
                            "nodes.dat v2 TAG_TRIPLE_TERM str_off_u48 必须为 0，实得 {off}"
                        )));
                    }
                    0
                }
                _ => {
                    return Err(StorageError::Corruption(format!(
                        "nodes.dat v2 不支持的 TermId tag：{tag}"
                    )));
                }
            };
            Ok(Some(DecodedNodeSlot {
                id,
                flags,
                enc: EncodedTerm::from_bytes(&enc_bytes),
                str_off,
            }))
        }
    }
}
