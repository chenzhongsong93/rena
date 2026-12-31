//! `#194` `RST8` 字符串仓前缀表与变长防碰撞帧编解码
//!
//! - 文件头 `16 B`：`magic = b"RST8"`、`version: u32 = 8`、`salt_fp_lo: u64`（保有效记录 `offset >= 16`）；
//! - 全部帧前 `4 B` 为覆盖 `frame[4..frame_end]` 之 `crc32`；
//! - `tag == 0x00..=0x3E` / `0x3F + uleb128(>= 63)` 原文帧（最小 `5 B`）；
//! - `tag == 0x40..=0x7E` / `0x7F + uleb128(>= 63)` 前缀压缩帧（`[prefix_id: u16 LE]`，最小 `7 B`）；
//! - `tag == 0x80` 前缀定义帧 `PREFIX_DEF`（`[prefix_id: u16 LE][len_u8][utf8]`，`8 <= len <= 255`，严格单调不覆写）。

use crate::error::StorageError;
use crate::node::dict_cold::format::compute_salt_fingerprint;
use rena_rdf::encoded::{hash_frame_text, TenantSalt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) const RST8_MAGIC: [u8; 4] = *b"RST8";
pub(crate) const RST8_VERSION: u32 = 8;
pub(crate) const RST8_HEADER_SIZE: u64 = 16;
pub(crate) const MAX_PREFIXES: usize = 4096;
pub(crate) const MIN_PREFIX_LEN: usize = 8;
pub(crate) const MAX_PREFIX_LEN: usize = 255;
pub(crate) const MAX_STR_RECORD_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const RST8_MIN_FRAME_BYTES: usize = 5;
pub(crate) const RST8_MAX_HDR_BYTES: usize = 12; // crc(4) + tag(1) + prefix_id(2) + uleb128(5)

const TAG_PLAIN_INLINE_MAX: u8 = 0x3E;
const TAG_PLAIN_VARINT: u8 = 0x3F;
const TAG_PREFIX_INLINE_MAX: u8 = 0x7E;
const TAG_PREFIX_VARINT: u8 = 0x7F;
pub(crate) const TAG_PREFIX_DEF: u8 = 0x80;

#[inline]
pub(crate) fn salt_fp_lo(salt: &TenantSalt) -> u64 {
    let fp = compute_salt_fingerprint(salt);
    u64::from_le_bytes(fp[..8].try_into().unwrap())
}

pub(crate) fn encode_rst8_header(salt: &TenantSalt) -> [u8; RST8_HEADER_SIZE as usize] {
    let mut hdr = [0u8; RST8_HEADER_SIZE as usize];
    hdr[0..4].copy_from_slice(&RST8_MAGIC);
    hdr[4..8].copy_from_slice(&RST8_VERSION.to_le_bytes());
    hdr[8..16].copy_from_slice(&salt_fp_lo(salt).to_le_bytes());
    hdr
}

pub(crate) fn validate_rst8_header(
    hdr: &[u8; RST8_HEADER_SIZE as usize],
    salt: &TenantSalt,
) -> Result<(), StorageError> {
    if hdr[0..4] != RST8_MAGIC || u32::from_le_bytes(hdr[4..8].try_into().unwrap()) != RST8_VERSION
    {
        return Err(StorageError::Corruption("RST8 头魔数或版本非法".into()));
    }
    let fp = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    if fp != salt_fp_lo(salt) {
        return Err(StorageError::Corruption(
            "RST8 header salt_fp_lo 与当前租户盐不匹配".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct PrefixWriterState {
    index: HashMap<Box<str>, u16>,
    /// 4096 槽 2 次命中筛选器（每槽存候选 64-bit hash，命中两次才晋升永久 PREFIX_DEF）
    seen_filter: Vec<u64>,
    locked_covered_count: usize,
}

/// 无锁读取 + 写互斥受控的 4096 槽公共前缀表（堆分配 `Box<[OnceLock; 4096]>` 防栈溢）
pub(crate) type PrefixMatchOutcome = (Option<(u16, String)>, Option<(u16, usize)>);

pub(crate) struct PrefixTable {
    slots: Box<[OnceLock<Arc<str>>; MAX_PREFIXES]>,
    len: AtomicUsize,
    writer: Mutex<PrefixWriterState>,
}

impl PrefixTable {
    pub(crate) fn new() -> Self {
        let slots: Box<[OnceLock<Arc<str>>; MAX_PREFIXES]> = std::iter::repeat_with(OnceLock::new)
            .take(MAX_PREFIXES)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            slots,
            len: AtomicUsize::new(0),
            writer: Mutex::new(PrefixWriterState {
                index: HashMap::new(),
                seen_filter: vec![0u64; MAX_PREFIXES],
                locked_covered_count: 0,
            }),
        }
    }

    pub(crate) fn from_manifest_snapshot(prefixes: Vec<String>) -> Result<Self, StorageError> {
        if prefixes.len() > MAX_PREFIXES {
            return Err(StorageError::Corruption(format!(
                "Manifest 前缀数超出上限：{} > {MAX_PREFIXES}",
                prefixes.len()
            )));
        }
        let table = Self::new();
        {
            let mut w = table
                .writer
                .lock()
                .map_err(|_| StorageError::Corruption("prefix writer poisoned".into()))?;
            for (idx, p) in prefixes.into_iter().enumerate() {
                if p.len() < MIN_PREFIX_LEN || p.len() > MAX_PREFIX_LEN {
                    return Err(StorageError::Corruption(format!(
                        "Manifest 前缀 {idx} 长度非法：{}",
                        p.len()
                    )));
                }
                let arc: Arc<str> = Arc::from(p.as_str());
                let _ = table.slots[idx].set(Arc::clone(&arc));
                w.index.insert(p.into_boxed_str(), idx as u16);
            }
            w.locked_covered_count = w.index.len();
            table.len.store(w.locked_covered_count, Ordering::Release);
        }
        Ok(table)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn count(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn get(&self, prefix_id: u16) -> Option<&str> {
        let idx = usize::from(prefix_id);
        if idx >= self.len.load(Ordering::Acquire) {
            return None;
        }
        self.slots
            .get(idx)
            .and_then(|s| s.get().map(|a| a.as_ref()))
    }

    pub(crate) fn snapshot_prefixes(&self) -> Result<Vec<String>, StorageError> {
        let n = self.len.load(Ordering::Acquire);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let s = self.slots[i]
                .get()
                .ok_or_else(|| StorageError::Corruption(format!("prefix slot {i} 尚未初始化")))?;
            out.push(s.to_string());
        }
        Ok(out)
    }

    /// 重放 `PREFIX_DEF`（必须在串行开库或持有 `strs` 锁期间调用；严格校验单调序且禁覆写已固化槽）
    pub(crate) fn replay_def(&self, prefix_id: u16, prefix: &str) -> Result<(), StorageError> {
        if prefix.len() < MIN_PREFIX_LEN || prefix.len() > MAX_PREFIX_LEN {
            return Err(StorageError::Corruption(format!(
                "PREFIX_DEF 长度非法：{}",
                prefix.len()
            )));
        }
        let mut w = self
            .writer
            .lock()
            .map_err(|_| StorageError::Corruption("prefix writer poisoned".into()))?;
        let cur = self.len.load(Ordering::Acquire);
        if usize::from(prefix_id) < w.locked_covered_count {
            return Err(StorageError::Corruption(format!(
                "PREFIX_DEF 企图覆写 Manifest 已固化前缀 {prefix_id}"
            )));
        }
        if usize::from(prefix_id) != cur || cur >= MAX_PREFIXES {
            return Err(StorageError::Corruption(format!(
                "PREFIX_DEF prefix_id 非严格递增或越界：got={prefix_id}, expected={cur}"
            )));
        }
        let arc: Arc<str> = Arc::from(prefix);
        if self.slots[cur].set(arc).is_err() {
            return Err(StorageError::Corruption(format!(
                "PREFIX_DEF 槽 {cur} 已被占写"
            )));
        }
        w.index.insert(prefix.into(), prefix_id);
        self.len.store(cur + 1, Ordering::Release);
        Ok(())
    }

    /// 持 `strs` 锁追加字符串前查找/晋升公共前缀：
    /// 返回 `(Option<(new_prefix_id, prefix_str)>, Option<(used_prefix_id, prefix_len)>)`
    pub(crate) fn match_or_promote(&self, text: &str) -> Result<PrefixMatchOutcome, StorageError> {
        let Some(cand) = extract_candidate_prefix(text) else {
            return Ok((None, None));
        };
        let mut w = self
            .writer
            .lock()
            .map_err(|_| StorageError::Corruption("prefix writer poisoned".into()))?;
        if let Some(&pid) = w.index.get(cand) {
            return Ok((None, Some((pid, cand.len()))));
        }
        let cur = self.len.load(Ordering::Acquire);
        if cur >= MAX_PREFIXES {
            return Ok((None, None));
        }
        let h64 = fnv1a_64(cand.as_bytes()).max(1);
        let slot = (h64 as usize) & (MAX_PREFIXES - 1);
        if w.seen_filter[slot] != h64 {
            w.seen_filter[slot] = h64;
            return Ok((None, None));
        }
        let pid = u16::try_from(cur)
            .map_err(|_| StorageError::Corruption("prefix_id 溢出 u16".into()))?;
        let arc: Arc<str> = Arc::from(cand);
        if self.slots[cur].set(arc).is_err() {
            return Err(StorageError::Corruption("prefix OnceLock 并发重入".into()));
        }
        w.index.insert(cand.into(), pid);
        self.len.store(cur + 1, Ordering::Release);
        Ok((Some((pid, cand.to_owned())), Some((pid, cand.len()))))
    }
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 提取至末尾 `/`、`#`、`:`、`|` 且长度在 `8..=255` 内的公共命名空间/类型前缀
pub(crate) fn extract_candidate_prefix(text: &str) -> Option<&str> {
    let b = text.as_bytes();
    if b.len() <= MIN_PREFIX_LEN {
        return None;
    }
    let limit = b.len().min(MAX_PREFIX_LEN);
    let mut idx = limit;
    while idx > MIN_PREFIX_LEN {
        idx -= 1;
        let ch = b[idx];
        if (ch == b'/' || ch == b'#' || ch == b':' || ch == b'|') && text.is_char_boundary(idx + 1)
        {
            return Some(&text[..idx + 1]);
        }
    }
    None
}

#[inline]
pub(crate) fn push_uleb128_u32(dst: &mut Vec<u8>, mut v: u32) {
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
pub(crate) fn decode_canonical_uleb128_u32(
    buf: &[u8],
) -> Result<Option<(u32, usize)>, StorageError> {
    let mut val = 0u32;
    let mut shift = 0u32;
    for (i, &byte) in buf.iter().take(5).enumerate() {
        let low = u32::from(byte & 0x7f);
        if i == 4 && (byte & !0x0f) != 0 {
            return Err(StorageError::Corruption("RST8 uleb128 溢出 u32".into()));
        }
        val |= low << shift;
        if (byte & 0x80) == 0 {
            if i > 0 && byte == 0 {
                return Err(StorageError::Corruption(
                    "RST8 非规范冗余前导 uleb128".into(),
                ));
            }
            return Ok(Some((val, i + 1)));
        }
        shift += 7;
    }
    if buf.len() >= 5 {
        return Err(StorageError::Corruption("RST8 uleb128 超过 5 字节".into()));
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum V8HeaderParse {
    /// 可读前缀不足（跨 `BufWriter` 未刷边界或短可读窗），须先 `flush_buf()` 重试或判截尾
    Incomplete,
    Plain {
        total_len: usize,
        data_off: usize,
    },
    Prefixed {
        total_len: usize,
        prefix_id: u16,
        data_off: usize,
    },
    PrefixDef {
        total_len: usize,
        prefix_id: u16,
        data_off: usize,
    },
}

/// 从 `buf`（应至少有可用前导字节 `avail <= 12`）解析 `RST8` 帧头
pub(crate) fn parse_v8_frame_header(buf: &[u8]) -> Result<V8HeaderParse, StorageError> {
    if buf.len() < RST8_MIN_FRAME_BYTES {
        return Ok(V8HeaderParse::Incomplete);
    }
    let tag = buf[4];
    match tag & 0xC0 {
        0x00 => {
            let (len, hdr_len) = if tag <= TAG_PLAIN_INLINE_MAX {
                (usize::from(tag), 5usize)
            } else {
                let Some((v, ul)) = decode_canonical_uleb128_u32(&buf[5..])? else {
                    return Ok(V8HeaderParse::Incomplete);
                };
                if v < 63 {
                    return Err(StorageError::Corruption("RST8 0x3F varint < 63".into()));
                }
                (v as usize, 5 + ul)
            };
            if len > MAX_STR_RECORD_BYTES {
                return Err(StorageError::Corruption("RST8 原文帧超出长度上限".into()));
            }
            Ok(V8HeaderParse::Plain {
                total_len: hdr_len + len,
                data_off: hdr_len,
            })
        }
        0x40 => {
            if buf.len() < 7 {
                return Ok(V8HeaderParse::Incomplete);
            }
            let prefix_id = u16::from_le_bytes(buf[5..7].try_into().unwrap());
            if usize::from(prefix_id) >= MAX_PREFIXES {
                return Err(StorageError::Corruption(format!(
                    "RST8 prefix_id 越界：{prefix_id}"
                )));
            }
            let low = tag & 0x3F;
            let (sfx_len, hdr_len) = if tag <= TAG_PREFIX_INLINE_MAX {
                (usize::from(low), 7usize)
            } else {
                let Some((v, ul)) = decode_canonical_uleb128_u32(&buf[7..])? else {
                    return Ok(V8HeaderParse::Incomplete);
                };
                if v < 63 {
                    return Err(StorageError::Corruption("RST8 0x7F varint < 63".into()));
                }
                (v as usize, 7 + ul)
            };
            if sfx_len > MAX_STR_RECORD_BYTES {
                return Err(StorageError::Corruption("RST8 后缀超出长度上限".into()));
            }
            Ok(V8HeaderParse::Prefixed {
                total_len: hdr_len + sfx_len,
                prefix_id,
                data_off: hdr_len,
            })
        }
        0x80 => {
            if tag != TAG_PREFIX_DEF {
                return Err(StorageError::Corruption(format!(
                    "RST8 非法 PREFIX_DEF tag：{tag:#04x}"
                )));
            }
            if buf.len() < 8 {
                return Ok(V8HeaderParse::Incomplete);
            }
            let prefix_id = u16::from_le_bytes(buf[5..7].try_into().unwrap());
            let plen = usize::from(buf[7]);
            if usize::from(prefix_id) >= MAX_PREFIXES
                || !(MIN_PREFIX_LEN..=MAX_PREFIX_LEN).contains(&plen)
            {
                return Err(StorageError::Corruption("RST8 PREFIX_DEF 参数非法".into()));
            }
            Ok(V8HeaderParse::PrefixDef {
                total_len: 8 + plen,
                prefix_id,
                data_off: 8,
            })
        }
        _ => Err(StorageError::Corruption(format!(
            "RST8 未定义帧类别：{tag:#04x}"
        ))),
    }
}

pub(crate) fn encode_v8_prefix_def_into(dst: &mut Vec<u8>, prefix_id: u16, prefix: &str) {
    let pb = prefix.as_bytes();
    let start = dst.len();
    dst.extend_from_slice(&[0u8; 4]);
    dst.push(TAG_PREFIX_DEF);
    dst.extend_from_slice(&prefix_id.to_le_bytes());
    dst.push(pb.len() as u8);
    dst.extend_from_slice(pb);
    let crc = crc32fast::hash(&dst[start + 4..]);
    dst[start..start + 4].copy_from_slice(&crc.to_le_bytes());
}

pub(crate) fn encode_v8_string_frame_into(
    dst: &mut Vec<u8>,
    prefix_match: Option<(u16, usize)>,
    text: &str,
) -> Result<(), StorageError> {
    let b = text.as_bytes();
    let start = dst.len();
    dst.extend_from_slice(&[0u8; 4]);
    match prefix_match {
        None => {
            if b.len() > MAX_STR_RECORD_BYTES {
                return Err(StorageError::Corruption("RST8 字符串超长".into()));
            }
            if b.len() <= 62 {
                dst.push(b.len() as u8);
            } else {
                dst.push(TAG_PLAIN_VARINT);
                push_uleb128_u32(dst, b.len() as u32);
            }
            dst.extend_from_slice(b);
        }
        Some((pid, plen)) => {
            let sfx = &b[plen..];
            if sfx.len() > MAX_STR_RECORD_BYTES {
                return Err(StorageError::Corruption("RST8 后缀超长".into()));
            }
            if sfx.len() <= 62 {
                dst.push(0x40 | (sfx.len() as u8));
                dst.extend_from_slice(&pid.to_le_bytes());
            } else {
                dst.push(TAG_PREFIX_VARINT);
                dst.extend_from_slice(&pid.to_le_bytes());
                push_uleb128_u32(dst, sfx.len() as u32);
            }
            dst.extend_from_slice(sfx);
        }
    }
    let crc = crc32fast::hash(&dst[start + 4..]);
    dst[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// 解码并双验完整 `RST8` 字符串帧（CRC32 + Prefix 展开 + UTF-8 + ADR-A3 SipHash）
pub(crate) fn decode_verified_v8_frame(
    frame: &[u8],
    hdr: V8HeaderParse,
    prefixes: &PrefixTable,
    salt: &TenantSalt,
    expected_hash: Option<u128>,
    offset: u64,
    label: &str,
) -> Result<(String, u128), StorageError> {
    if frame.len() < RST8_MIN_FRAME_BYTES {
        return Err(StorageError::Corruption(format!(
            "{label} v8 帧截断 at {offset}"
        )));
    }
    let crc = u32::from_le_bytes(frame[..4].try_into().unwrap());
    if crc32fast::hash(&frame[4..]) != crc {
        return Err(StorageError::Corruption(format!(
            "{label} crc mismatch at offset {offset}"
        )));
    }
    let full = match hdr {
        V8HeaderParse::Plain {
            total_len,
            data_off,
        } => {
            if frame.len() != total_len {
                return Err(StorageError::Corruption(format!(
                    "{label} v8 帧长失配 at {offset}"
                )));
            }
            std::str::from_utf8(&frame[data_off..])
                .map_err(|_| {
                    StorageError::Corruption(format!("{label} invalid utf-8 at offset {offset}"))
                })?
                .to_owned()
        }
        V8HeaderParse::Prefixed {
            total_len,
            prefix_id,
            data_off,
        } => {
            if frame.len() != total_len {
                return Err(StorageError::Corruption(format!(
                    "{label} v8 前缀帧长失配 at {offset}"
                )));
            }
            let pfx = prefixes.get(prefix_id).ok_or_else(|| {
                StorageError::Corruption(format!(
                    "{label} 前缀 ID {prefix_id} 未定义 at offset {offset}"
                ))
            })?;
            let sfx = std::str::from_utf8(&frame[data_off..]).map_err(|_| {
                StorageError::Corruption(format!("{label} invalid utf-8 at offset {offset}"))
            })?;
            let mut s = String::with_capacity(pfx.len() + sfx.len());
            s.push_str(pfx);
            s.push_str(sfx);
            s
        }
        _ => {
            return Err(StorageError::Corruption(format!(
                "{label} 目标偏移非字符串载荷 at {offset}"
            )));
        }
    };
    let actual_hash = hash_frame_text(&full, salt);
    if let Some(exp) = expected_hash {
        if actual_hash != exp {
            return Err(StorageError::Corruption(format!(
                "{label} hash mismatch at offset {offset}: computed={actual_hash:#x}, expected={exp:#x}"
            )));
        }
    }
    Ok((full, actual_hash))
}
