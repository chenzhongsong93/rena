//! `#223` 紧凑定步长 `25 B` `slot_refs` 编解码与切片边界安全读取器。
//!
//! - 主帧（`25 B`）：`[tidx: u64 LE (8B)][rt: u8 (1B)][payload16: 16B]`
//!   - `rt`: `bit7 (0x80) = IS_CONT`、`bit6 (0x40) = HAS_CONT`、`bits 5..3 = role (0..=3)`、`bits 2..0 = tag (0..=4)`；
//! - 续帧（仅当 `tag == TAG_LITERAL_INLINE (2) && eb[24..30] != [0; 6]` 时紧跟 `25 B`）：
//!   - `[tail6: 6B][0, 0][rt = 0x80][0; 16]`；
//! - 主/续双帧必须原子连续追加到同一 worker 局部缓冲后才刷盘。

#[cfg(test)]
use super::read_exact_or_eof;
use crate::error::StorageError;
use crate::node::str_prefix::MAX_STR_RECORD_BYTES;
use rena_rdf::encoded::{TAG_LITERAL_INLINE, TAG_TRIPLE_TERM};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) const SLOT_REF_REC_SIZE: usize = 25;
pub(crate) const RT_IS_CONT: u8 = 0x80;
pub(crate) const RT_HAS_CONT: u8 = 0x40;
pub(crate) const MAX_SLOT_REF_WIRE_BYTES: usize = SLOT_REF_REC_SIZE * 2;

#[inline]
pub(crate) fn encode_slot_ref_into(
    dst: &mut Vec<u8>,
    tidx: u64,
    role: u8,
    eb: &[u8; 40],
) -> Result<(), StorageError> {
    let tag = eb[0];
    if role > 3 || tag > 4 {
        return Err(StorageError::Corruption(format!(
            "bulk-load slot_ref 非法 role={role} 或 tag={tag}"
        )));
    }
    let tail6: &[u8; 6] = eb[24..30].try_into().unwrap();
    let has_cont = if tag == TAG_LITERAL_INLINE {
        *tail6 != [0u8; 6]
    } else {
        if *tail6 != [0u8; 6] {
            return Err(StorageError::Corruption(format!(
                "bulk-load 非内联词项 tag={tag} 尾部字节非零"
            )));
        }
        false
    };
    let mut main = [0u8; SLOT_REF_REC_SIZE];
    main[0..8].copy_from_slice(&tidx.to_le_bytes());
    main[8] = (u8::from(has_cont) * RT_HAS_CONT) | (role << 3) | tag;
    main[9..25].copy_from_slice(&eb[8..24]);
    dst.extend_from_slice(&main);
    if has_cont {
        let mut cont = [0u8; SLOT_REF_REC_SIZE];
        cont[0..6].copy_from_slice(tail6);
        cont[8] = RT_IS_CONT;
        dst.extend_from_slice(&cont);
    }
    Ok(())
}

#[inline]
fn validate_cont_frame(rec: &[u8; SLOT_REF_REC_SIZE]) -> Result<[u8; 6], StorageError> {
    if rec[8] != RT_IS_CONT || rec[6..8] != [0u8; 2] || rec[9..25] != [0u8; 16] {
        return Err(StorageError::Corruption(
            "bulk-load slot_ref 续帧位域或保留字节非法".into(),
        ));
    }
    Ok(rec[0..6].try_into().unwrap())
}

#[inline]
fn validate_main_frame(rec: &[u8; SLOT_REF_REC_SIZE]) -> Result<(u64, u8, u8, bool), StorageError> {
    let rt = rec[8];
    if (rt & RT_IS_CONT) != 0 {
        return Err(StorageError::Corruption(
            "bulk-load slot_ref 出现未预期孤立续帧".into(),
        ));
    }
    let has_cont = (rt & RT_HAS_CONT) != 0;
    let role = (rt >> 3) & 0x07;
    let tag = rt & 0x07;
    if role > 3 || tag > 4 || (has_cont && tag != TAG_LITERAL_INLINE) {
        return Err(StorageError::Corruption(format!(
            "bulk-load slot_ref 主帧位域非法 rt={rt:#04x}"
        )));
    }
    let tidx = u64::from_le_bytes(rec[0..8].try_into().unwrap());
    Ok((tidx, role, tag, has_cont))
}

/// 定步长 `25 B` `slot_refs` 切片读取器（支持并行按记录区间切分并安全跨界配对续帧）。
pub(crate) struct SlotRefSliceReader {
    file: Option<File>,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    cur_rec: u64,
    end_rec: u64,
    total_recs: u64,
}

impl SlotRefSliceReader {
    pub(crate) fn open_all(path: &Path, buf_cap: usize) -> Result<Self, StorageError> {
        let len = std::fs::metadata(path)?.len();
        if len % (SLOT_REF_REC_SIZE as u64) != 0 {
            return Err(StorageError::Corruption(format!(
                "bulk-load slot_refs 字节长 {len} 非 {SLOT_REF_REC_SIZE} 整数倍"
            )));
        }
        let total = len / (SLOT_REF_REC_SIZE as u64);
        Self::open_range(path, 0, total, buf_cap)
    }

    pub(crate) fn open_range(
        path: &Path,
        start_rec: u64,
        end_rec: u64,
        buf_cap: usize,
    ) -> Result<Self, StorageError> {
        let len = std::fs::metadata(path)?.len();
        if len % (SLOT_REF_REC_SIZE as u64) != 0 {
            return Err(StorageError::Corruption(format!(
                "bulk-load slot_refs 字节长 {len} 非 {SLOT_REF_REC_SIZE} 整数倍"
            )));
        }
        let total_recs = len / (SLOT_REF_REC_SIZE as u64);
        if start_rec > end_rec || end_rec > total_recs {
            return Err(StorageError::Corruption(format!(
                "bulk-load slot_refs 切片越界 [{start_rec}, {end_rec}) / {total_recs}"
            )));
        }
        if start_rec == end_rec {
            return Ok(Self {
                file: None,
                buf: Vec::new(),
                pos: 0,
                filled: 0,
                cur_rec: start_rec,
                end_rec,
                total_recs,
            });
        }
        let aligned = (buf_cap.max(SLOT_REF_REC_SIZE * 64) / SLOT_REF_REC_SIZE) * SLOT_REF_REC_SIZE;
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(start_rec * (SLOT_REF_REC_SIZE as u64)))?;
        let mut reader = Self {
            file: Some(file),
            buf: vec![0u8; aligned],
            pos: 0,
            filled: 0,
            cur_rec: start_rec,
            end_rec,
            total_recs,
        };
        // 若切片首记录为续帧，回读前一条 rt 核验确系 HAS_CONT 主帧后方才跳过
        if let Some(first) = reader.peek_raw_first()? {
            if (first[8] & RT_IS_CONT) != 0 {
                if start_rec == 0 {
                    return Err(StorageError::Corruption(
                        "orphan slot_ref continuation at start".into(),
                    ));
                }
                let _ = validate_cont_frame(&first)?;
                let prev_rt = reader.read_prev_rt(start_rec - 1)?;
                if (prev_rt & (RT_IS_CONT | RT_HAS_CONT)) != RT_HAS_CONT {
                    return Err(StorageError::Corruption(
                        "orphan slot_ref continuation after non-continued record".into(),
                    ));
                }
                reader.pos += SLOT_REF_REC_SIZE;
                reader.cur_rec += 1;
            }
        }
        Ok(reader)
    }

    fn read_prev_rt(&mut self, prev_rec: u64) -> Result<u8, StorageError> {
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| StorageError::Corruption("slot_ref reader closed".into()))?;
        let saved = f.stream_position()?;
        f.seek(SeekFrom::Start(prev_rec * (SLOT_REF_REC_SIZE as u64) + 8))?;
        let mut b = [0u8; 1];
        f.read_exact(&mut b)?;
        f.seek(SeekFrom::Start(saved))?;
        Ok(b[0])
    }

    fn refill(&mut self) -> Result<(), StorageError> {
        let rem = self.filled - self.pos;
        if rem > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
        }
        self.pos = 0;
        self.filled = rem;
        let Some(f) = self.file.as_mut() else {
            return Ok(());
        };
        while self.filled < SLOT_REF_REC_SIZE {
            let n = f.read(&mut self.buf[self.filled..])?;
            if n == 0 {
                break;
            }
            self.filled += n;
        }
        Ok(())
    }

    fn peek_raw_first(&mut self) -> Result<Option<[u8; SLOT_REF_REC_SIZE]>, StorageError> {
        if self.filled - self.pos < SLOT_REF_REC_SIZE {
            self.refill()?;
        }
        if self.filled - self.pos < SLOT_REF_REC_SIZE {
            return Err(StorageError::Corruption(
                "bulk-load slot_ref 切片首记录截断".into(),
            ));
        }
        Ok(Some(
            self.buf[self.pos..self.pos + SLOT_REF_REC_SIZE]
                .try_into()
                .unwrap(),
        ))
    }

    fn read_next_raw(&mut self) -> Result<Option<[u8; SLOT_REF_REC_SIZE]>, StorageError> {
        if self.filled - self.pos < SLOT_REF_REC_SIZE {
            self.refill()?;
        }
        let avail = self.filled - self.pos;
        if avail < SLOT_REF_REC_SIZE {
            if avail == 0 {
                return Ok(None);
            }
            return Err(StorageError::Corruption(
                "bulk-load slot_ref 记录尾部截断".into(),
            ));
        }
        let rec: [u8; SLOT_REF_REC_SIZE] = self.buf[self.pos..self.pos + SLOT_REF_REC_SIZE]
            .try_into()
            .unwrap();
        self.pos += SLOT_REF_REC_SIZE;
        self.cur_rec += 1;
        Ok(Some(rec))
    }

    #[inline]
    pub(crate) fn next_slot(&mut self) -> Result<Option<(u64, u8, [u8; 23])>, StorageError> {
        if self.cur_rec >= self.end_rec {
            return Ok(None);
        }
        let main = self.read_next_raw()?.ok_or_else(|| {
            StorageError::Corruption("bulk-load slot_ref 切片意外到达 EOF".into())
        })?;
        let (tidx, role, tag, has_cont) = validate_main_frame(&main)?;
        let mut k23 = [0u8; 23];
        k23[0] = tag;
        k23[1..17].copy_from_slice(&main[9..25]);
        if has_cont {
            if self.cur_rec >= self.total_recs {
                return Err(StorageError::Corruption(
                    "bulk-load slot_ref 缺失续帧（文件末尾）".into(),
                ));
            }
            let cont = self.read_next_raw()?.ok_or_else(|| {
                StorageError::Corruption("bulk-load slot_ref 续帧意外 EOF".into())
            })?;
            let tail6 = validate_cont_frame(&cont)?;
            k23[17..23].copy_from_slice(&tail6);
        }
        Ok(Some((tidx, role, k23)))
    }
}

/// 紧凑 `term_defs` 线格式编码（`44 B -> 21 B / 23 B`）：
/// - `TAG_LITERAL_INLINE (2)`：`[tag: 1B][key22: 22B]`（共 `23 B`，禁带 payload）；
/// - 其余标签 `{0, 1, 3, 4}`：`[tag: 1B][hash16: 16B][len_u32 LE: 4B][payload]`（头部 `21 B`）。
#[inline]
pub(crate) fn encode_term_def_into(
    dst: &mut Vec<u8>,
    eb: &[u8; 40],
    payload: &[u8],
) -> Result<(), StorageError> {
    let tag = eb[0];
    if tag > 4 || eb[1..8] != [0u8; 7] || eb[30..40] != [0u8; 10] {
        return Err(StorageError::Corruption(
            "bulk-load term_def EncodedTerm 格式非法".into(),
        ));
    }
    if tag == TAG_LITERAL_INLINE {
        if !payload.is_empty() {
            return Err(StorageError::Corruption(
                "inline term_def payload len != 0".into(),
            ));
        }
        dst.push(tag);
        dst.extend_from_slice(&eb[8..30]);
        return Ok(());
    }
    if eb[24..30] != [0u8; 6] || (tag == TAG_TRIPLE_TERM && !payload.is_empty()) {
        return Err(StorageError::Corruption(
            "bulk-load term_def 非内联格式或 TT payload 非空".into(),
        ));
    }
    let plen = u32::try_from(payload.len())
        .map_err(|_| StorageError::Corruption("term_def payload > u32".into()))?;
    dst.push(tag);
    dst.extend_from_slice(&eb[8..24]);
    dst.extend_from_slice(&plen.to_le_bytes());
    if !payload.is_empty() {
        dst.extend_from_slice(payload);
    }
    Ok(())
}

/// 读取一条紧凑 `term_defs` 记录，返回 `k23`（`[tag, key22]`）并将原始 UTF-8 写入 `raw`。
#[cfg(test)]
#[inline]
pub(crate) fn read_term_def_record(
    rdr: &mut impl Read,
    raw: &mut Vec<u8>,
) -> Result<Option<[u8; 23]>, StorageError> {
    let mut tb = [0u8; 1];
    if !read_exact_or_eof(rdr, &mut tb)? {
        return Ok(None);
    }
    let tag = tb[0];
    if tag > 4 {
        return Err(StorageError::Corruption(format!(
            "bulk-load term_def 非法 tag={tag}"
        )));
    }
    let mut k23 = [0u8; 23];
    k23[0] = tag;
    if tag == TAG_LITERAL_INLINE {
        rdr.read_exact(&mut k23[1..23])
            .map_err(|_| StorageError::Corruption("bulk-load inline term_def 截断".into()))?;
        raw.clear();
        return Ok(Some(k23));
    }
    let mut tail = [0u8; 20];
    rdr.read_exact(&mut tail)
        .map_err(|_| StorageError::Corruption("bulk-load term_def 头部截断".into()))?;
    k23[1..17].copy_from_slice(&tail[0..16]);
    let len = u32::from_le_bytes(tail[16..20].try_into().unwrap()) as usize;
    if len > MAX_STR_RECORD_BYTES || (tag == TAG_TRIPLE_TERM && len != 0) {
        return Err(StorageError::Corruption(
            "bulk-load term_def payload 长度非法".into(),
        ));
    }
    raw.resize(len, 0);
    if len > 0 {
        rdr.read_exact(raw)
            .map_err(|_| StorageError::Corruption("bulk-load term_def payload 截断".into()))?;
    }
    Ok(Some(k23))
}

pub(crate) type TermDefRecord<'a> = ([u8; 23], &'a [u8]);

/// 零拷贝 `term_defs` 滑窗读取器（`512 KiB` 复用缓冲，常规载荷直接借用 `&[u8]`，零 `resize(len, 0)`）。
pub(crate) struct TermDefSliceReader {
    file: File,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    overflow: Vec<u8>,
    eof: bool,
}

impl TermDefSliceReader {
    pub(crate) fn open(path: &Path, buf_cap: usize) -> Result<Self, StorageError> {
        Ok(Self {
            file: File::open(path)?,
            buf: vec![0u8; buf_cap.max(4096)],
            pos: 0,
            filled: 0,
            overflow: Vec::new(),
            eof: false,
        })
    }

    fn ensure_avail(&mut self, need: usize) -> Result<usize, StorageError> {
        let mut avail = self.filled - self.pos;
        if avail >= need || self.eof {
            return Ok(avail);
        }
        if self.pos > 0 {
            if avail > 0 {
                self.buf.copy_within(self.pos..self.filled, 0);
            }
            self.pos = 0;
            self.filled = avail;
        }
        while avail < need && self.filled < self.buf.len() {
            match self.file.read(&mut self.buf[self.filled..]) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    self.filled += n;
                    avail = self.filled - self.pos;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(avail)
    }

    /// 读取下一条紧凑 `term_defs` 记录，返回 `k23` 与零拷贝载荷切片。
    #[inline]
    pub(crate) fn next_record(&mut self) -> Result<Option<TermDefRecord<'_>>, StorageError> {
        if self.ensure_avail(1)? == 0 {
            return Ok(None);
        }
        let tag = self.buf[self.pos];
        if tag > 4 {
            return Err(StorageError::Corruption(format!(
                "bulk-load term_def 非法 tag={tag}"
            )));
        }
        let mut k23 = [0u8; 23];
        k23[0] = tag;
        if tag == TAG_LITERAL_INLINE {
            if self.ensure_avail(23)? < 23 {
                return Err(StorageError::Corruption(
                    "bulk-load inline term_def 截断".into(),
                ));
            }
            k23[1..23].copy_from_slice(&self.buf[self.pos + 1..self.pos + 23]);
            self.pos += 23;
            return Ok(Some((k23, &[])));
        }
        if self.ensure_avail(21)? < 21 {
            return Err(StorageError::Corruption(
                "bulk-load term_def 头部截断".into(),
            ));
        }
        let s_hdr = self.pos;
        k23[1..17].copy_from_slice(&self.buf[s_hdr + 1..s_hdr + 17]);
        let len = u32::from_le_bytes(self.buf[s_hdr + 17..s_hdr + 21].try_into().unwrap()) as usize;
        if len > MAX_STR_RECORD_BYTES || (tag == TAG_TRIPLE_TERM && len != 0) {
            return Err(StorageError::Corruption(
                "bulk-load term_def payload 长度非法".into(),
            ));
        }
        self.pos += 21;
        if len == 0 {
            return Ok(Some((k23, &[])));
        }
        if len <= self.buf.len() {
            if self.ensure_avail(len)? < len {
                return Err(StorageError::Corruption(
                    "bulk-load term_def payload 截断".into(),
                ));
            }
            let s = self.pos;
            self.pos += len;
            return Ok(Some((k23, &self.buf[s..s + len])));
        }
        // 超窗大载荷回退：按缓冲块流式 append（严禁预 resize(len, 0) 防损坏头 OOM/零填）。
        self.overflow.clear();
        let have = self.filled - self.pos;
        let take = have.min(len);
        self.overflow
            .extend_from_slice(&self.buf[self.pos..self.pos + take]);
        self.pos = 0;
        self.filled = 0;
        let mut rem = len - take;
        while rem > 0 {
            let to_read = rem.min(self.buf.len());
            match self.file.read(&mut self.buf[..to_read]) {
                Ok(0) => {
                    self.eof = true;
                    return Err(StorageError::Corruption(
                        "bulk-load term_def payload 截断".into(),
                    ));
                }
                Ok(n) => {
                    self.overflow.extend_from_slice(&self.buf[..n]);
                    rem -= n;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Some((k23, self.overflow.as_slice())))
    }
}

#[cfg(test)]
#[path = "slot_codec_tests.rs"]
mod tests;
