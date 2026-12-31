//! term↔TermId 字典（实体模型.md TermId 位布局）

use crate::encoded::EncodedTerm;
use std::collections::HashMap;

pub type TermId = u64;

/// 64-bit TermId 高 4 位（nibble）内联保序标量类别标签（`storage_format >= 7` 激活）
pub const INLINE_TAG_BOOLEAN: u8 = 0xA;
pub const INLINE_TAG_INTEGER: u8 = 0xB;
pub const INLINE_TAG_DECIMAL: u8 = 0xC;
pub const INLINE_TAG_DOUBLE: u8 = 0xD;
pub const INLINE_TAG_DATETIME: u8 = 0xE;

/// 60-bit 载荷零点偏置（2^59）与 60-bit 载荷掩码
pub const INLINE_ZERO_BIAS: u64 = 1u64 << 59;
pub const INLINE_PAYLOAD_MASK: u64 = (1u64 << 60) - 1;

/// TermId 位布局：63..61 type / 60..32 generation / 31..0 dict_ordinal
pub fn make_term_id(type_tag: u8, generation: u32, ordinal: u32) -> TermId {
    ((type_tag as u64 & 0x7) << 61) | ((generation as u64 & 0x1FFF_FFFF) << 32) | ordinal as u64
}

/// 生产词典 TermId 分配唯一入口：强制 `type_tag <= 4`（占高 4 位 `0x0..=0x9`）且 `ordinal != 0`
pub fn make_dict_term_id(
    type_tag: u8,
    generation: u32,
    ordinal: u32,
) -> Result<TermId, crate::error::RdfError> {
    if type_tag > 4 {
        return Err(crate::error::RdfError::Encode(format!(
            "dict term_id type_tag {} exceeds max 4",
            type_tag
        )));
    }
    if ordinal == 0 {
        return Err(crate::error::RdfError::Encode(
            "dict term_id ordinal must be non-zero".into(),
        ));
    }
    Ok(make_term_id(type_tag, generation, ordinal))
}

/// 读取 64-bit TermId 高 4 位（0x0..=0xF）
#[inline]
pub fn term_id_top_nibble(id: TermId) -> u8 {
    (id >> 60) as u8
}

/// 判别合法词典 TermId（高 4 位 `0x0..=0x9` 且 `ordinal != 0`，排除了 `0` 与 `0xA..=0xF`）
#[inline]
pub fn is_dict_term_id(id: TermId) -> bool {
    term_id_top_nibble(id) <= 0x9 && term_id_ordinal(id) != 0
}

/// 判别 5 类 64-bit 内联保序标量 TermId（高 4 位 `0xA..=0xE`）
#[inline]
pub fn is_inline_term_id(id: TermId) -> bool {
    (INLINE_TAG_BOOLEAN..=INLINE_TAG_DATETIME).contains(&term_id_top_nibble(id))
}

/// TermId 位分解（系统架构 §5.2：63..61 type / 60..32 generation / 31..0 dict_ordinal）
pub fn term_id_type(id: TermId) -> u8 {
    (id >> 61) as u8 & 0x7
}

/// TermId 位分解：60..32 generation
pub fn term_id_generation(id: TermId) -> u32 {
    ((id >> 32) & 0x1FFF_FFFF) as u32
}

/// TermId 位分解：31..0 dict_ordinal
pub fn term_id_ordinal(id: TermId) -> u32 {
    (id & 0xFFFF_FFFF) as u32
}

#[derive(Default)]
pub struct TermDictionary {
    forward: HashMap<EncodedTerm, TermId>,
    reverse: HashMap<TermId, EncodedTerm>,
    strings: HashMap<u128, String>, // StrLookup：hash → 原文
    next: u32,
}

impl TermDictionary {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn encode(&mut self, term: &EncodedTerm) -> TermId {
        if let Some(&id) = self.forward.get(term) {
            return id;
        }
        self.next += 1;
        let id = make_term_id(0, 0, self.next);
        self.forward.insert(term.clone(), id);
        self.reverse.insert(id, term.clone());
        id
    }

    /// 非变更性前向查询：已注册返回 TermId，未注册返回 None（rena-storage Node 表读路径）
    pub fn get(&self, term: &EncodedTerm) -> Option<TermId> {
        self.forward.get(term).copied()
    }

    pub fn decode(&self, id: TermId) -> Option<&EncodedTerm> {
        self.reverse.get(&id)
    }

    pub fn register_str(&mut self, hash: u128, s: String) {
        self.strings.insert(hash, s);
    }

    pub fn get_str(&self, hash: u128) -> Option<&String> {
        self.strings.get(&hash)
    }
}
